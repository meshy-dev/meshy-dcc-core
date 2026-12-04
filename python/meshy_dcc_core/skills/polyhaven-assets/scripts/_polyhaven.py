"""Bounded HTTPS access to the Poly Haven API and file CDN.

Every request goes to an allow-listed host over HTTPS, and every redirect hop
is checked again. Responses are read in chunks under fixed size limits.
Downloads are written to temporary files beside their targets and moved into
place only after every file of the call has arrived complete, so a failed or
refused call leaves no partial or new files behind.
"""

from __future__ import annotations

import contextlib
import hashlib
import json
import logging
import os
from pathlib import Path
import re
import secrets
import stat
import time
from time import monotonic
from typing import Any
from typing import Dict
from typing import Iterable
from typing import List
from typing import Optional
from typing import Tuple
import urllib.parse
import urllib.request

from meshy_dcc_core._server.inprocess_executor import current_registered_project
from meshy_dcc_core.cancellation import check_cancelled
from meshy_dcc_core.constants import ENV_START_PROJECT

logger = logging.getLogger(__name__)

BASE_URL = "https://api.polyhaven.com"
HEADERS = {"User-Agent": "meshy-dcc-polyhaven/0.1"}

ALLOWED_API_HOSTS = frozenset({"api.polyhaven.com"})
ALLOWED_DOWNLOAD_HOSTS = frozenset({"dl.polyhaven.org", "cdn.polyhaven.org"})
MAX_REDIRECTS = 3

MAX_API_JSON_BYTES = 16 * 1024 * 1024
MAX_FILE_BYTES = 256 * 1024 * 1024
MAX_TOTAL_DOWNLOAD_BYTES = 512 * 1024 * 1024
DOWNLOAD_CHUNK_BYTES = 64 * 1024

API_TIMEOUT_SECS = 30
DOWNLOAD_TIMEOUT_SECS = 120

MAX_RELATIVE_NAME_CHARS = 256
PARTIAL_PREFIX = ".polyhaven-"
PARTIAL_SUFFIX = ".part"
BACKUP_SUFFIX = ".bak"
#: A ``.part`` file untouched this long belongs to a call that was killed; a live
#: download writes at least once per ``DOWNLOAD_TIMEOUT_SECS`` or times out.
STALE_PARTIAL_SECS = 600

#: HDRIs are listed under ``hdri`` with one entry per image format.
HDRI_FILE_TYPES = frozenset({"hdr", "exr"})

_ASSET_ID = re.compile(r"[A-Za-z0-9_-]{1,128}")
_NAME_PART = re.compile(r"[A-Za-z0-9_-][A-Za-z0-9._ -]*")
_UNSAFE_URL_CHARS = re.compile(r"[\x00-\x20\x7f\\]")


class RefusedRequest(ValueError):
    """A request, file name, or response that the safety rules refuse."""


def validate_url(url: Any, allowed_hosts: Iterable[str]) -> str:
    """Return ``url`` if it is HTTPS on one of ``allowed_hosts``; raise otherwise."""
    if not isinstance(url, str) or not url:
        raise RefusedRequest("URL must be a non-empty string")
    if _UNSAFE_URL_CHARS.search(url):
        raise RefusedRequest("URL contains whitespace, control characters, or backslashes")
    parts = urllib.parse.urlsplit(url)
    if parts.scheme.lower() != "https":
        raise RefusedRequest(f"Only HTTPS URLs are allowed, got scheme {parts.scheme!r}")
    if parts.username is not None or parts.password is not None or "@" in parts.netloc:
        raise RefusedRequest("URLs with user information are not allowed")
    try:
        port = parts.port
    except ValueError as exc:
        raise RefusedRequest("URL has an invalid port") from exc
    if port not in (None, 443):
        raise RefusedRequest(f"Only the default HTTPS port is allowed, got {port}")
    host = (parts.hostname or "").lower().rstrip(".")
    if host not in allowed_hosts:
        raise RefusedRequest(f"Host {host or '<none>'!r} is not an allowed Poly Haven host")
    return url


def validate_asset_id(asset_id: Any) -> str:
    """Return ``asset_id`` if it is a plain Poly Haven id; raise otherwise."""
    if not isinstance(asset_id, str) or not _ASSET_ID.fullmatch(asset_id):
        raise RefusedRequest("asset_id must be 1-128 characters of letters, digits, '_' or '-'")
    return asset_id


def split_relative_name(relative_name: Any) -> Tuple[str, ...]:
    """Split a download name such as ``textures/a.jpg`` into checked path parts."""
    if not isinstance(relative_name, str) or not relative_name:
        raise RefusedRequest("File name must be a non-empty string")
    if len(relative_name) > MAX_RELATIVE_NAME_CHARS:
        raise RefusedRequest(f"File name is longer than {MAX_RELATIVE_NAME_CHARS} characters")
    if "\\" in relative_name or ":" in relative_name or relative_name.startswith("/"):
        raise RefusedRequest(f"File name {relative_name!r} must be a relative POSIX path")
    parts = tuple(relative_name.split("/"))
    for part in parts:
        if not _NAME_PART.fullmatch(part) or part.endswith((" ", ".")):
            raise RefusedRequest(f"File name {relative_name!r} has an unsafe path part {part!r}")
    return parts


def url_file_name(url: str) -> str:
    """Return the decoded last path segment of ``url``; it must be one name."""
    name = urllib.parse.unquote(urllib.parse.urlsplit(url).path.rsplit("/", 1)[-1])
    if "/" in name:
        raise RefusedRequest(f"File name {name!r} taken from the URL is not a single name")
    split_relative_name(name)
    return name


class _SafeRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Follow at most ``MAX_REDIRECTS`` redirects, each to an allowed HTTPS host."""

    def __init__(self, allowed_hosts: Iterable[str]) -> None:
        super().__init__()
        self._allowed_hosts = frozenset(allowed_hosts)
        self._followed = 0

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        self._followed += 1
        try:
            if self._followed > MAX_REDIRECTS:
                raise RefusedRequest(f"More than {MAX_REDIRECTS} redirects")
            validate_url(newurl, self._allowed_hosts)
        except RefusedRequest:
            fp.close()
            raise
        return super().redirect_request(req, fp, code, msg, headers, newurl)


def _open(url: str, allowed_hosts: Iterable[str], timeout: float):
    """Open ``url`` with an opener that can only speak HTTPS to ``allowed_hosts``."""
    validate_url(url, allowed_hosts)
    request_url = urllib.parse.urlunsplit(urllib.parse.urlsplit(url)._replace(fragment=""))
    opener = urllib.request.OpenerDirector()
    for handler in (
        urllib.request.ProxyHandler(),
        urllib.request.UnknownHandler(),
        urllib.request.HTTPSHandler(),
        urllib.request.HTTPDefaultErrorHandler(),
        _SafeRedirectHandler(allowed_hosts),
        urllib.request.HTTPErrorProcessor(),
    ):
        opener.add_handler(handler)
    response = opener.open(urllib.request.Request(request_url, headers=HEADERS), timeout=timeout)
    try:
        validate_url(response.geturl(), allowed_hosts)
    except BaseException:
        response.close()
        raise
    return response


def _content_length(response) -> Optional[int]:
    value = response.headers.get("Content-Length")
    if value is None:
        return None
    try:
        length = int(value)
    except (TypeError, ValueError):
        return None
    return length if length >= 0 else None


def _refuse_if_declared_too_large(response, limit: int, what: str) -> Optional[int]:
    expected = _content_length(response)
    if expected is not None and expected > limit:
        raise RefusedRequest(f"{what} is {expected} bytes, over the {limit}-byte limit")
    return expected


def api(path: str, params: Optional[Dict[str, Any]] = None) -> Any:
    """GET a Poly Haven API path and return the decoded JSON."""
    url = BASE_URL + path
    if params:
        url += "?" + urllib.parse.urlencode({key: value for key, value in params.items() if value is not None})
    limit = MAX_API_JSON_BYTES
    with _open(url, ALLOWED_API_HOSTS, API_TIMEOUT_SECS) as response:
        _refuse_if_declared_too_large(response, limit, "Poly Haven API response")
        chunks = []
        received = 0
        while True:
            chunk = response.read(DOWNLOAD_CHUNK_BYTES)
            if not chunk:
                break
            received += len(chunk)
            if received > limit:
                raise RefusedRequest(f"Poly Haven API response exceeds the {limit}-byte limit")
            chunks.append(chunk)
    return json.loads(b"".join(chunks).decode("utf-8"))


def asset_files(asset_id: str) -> Any:
    """Return the ``/files/<asset_id>`` listing for a checked asset id."""
    return api("/files/" + urllib.parse.quote(validate_asset_id(asset_id), safe=""))


def resolution_order(resolution: str) -> Tuple[int, str]:
    """Sort key that puts ``1k`` before ``2k`` before ``16k``."""
    match = re.match(r"\d+", resolution)
    return (int(match.group()) if match else 1 << 30, resolution)


def downloadable_files(data: Any) -> Dict[str, List[str]]:
    """Map each ``file_type`` the download tool accepts to the resolutions offered for it."""
    found: Dict[str, set] = {}
    for key, by_resolution in data.items() if isinstance(data, dict) else ():
        for resolution, formats in by_resolution.items() if isinstance(by_resolution, dict) else ():
            if not isinstance(formats, dict):
                continue
            if key == "hdri":
                names = [name for name in formats if name in HDRI_FILE_TYPES and isinstance(formats[name], dict)]
            else:
                names = [key] if isinstance(formats.get(key), dict) else []
            for name in names:
                found.setdefault(name, set()).add(resolution)
    return {name: sorted(found[name], key=resolution_order) for name in sorted(found)}


def validate_output_dir(output_dir: Any) -> Path:
    """Resolve ``output_dir`` inside the launch or registered instance project."""
    if not isinstance(output_dir, str) or not output_dir.strip():
        raise RefusedRequest("output_dir must be a non-empty path")
    if "\x00" in output_dir:
        raise RefusedRequest("output_dir contains a NUL character")
    path = Path(output_dir)
    if not path.is_absolute():
        raise RefusedRequest("output_dir must be an absolute path")
    if ".." in path.parts:
        raise RefusedRequest("output_dir must not contain '..'")
    project = Path(os.environ.get(ENV_START_PROJECT) or current_registered_project() or "")
    if not project.is_absolute() or not project.is_dir():
        raise RefusedRequest("Download requires an instance bound to an existing project directory")
    if path.is_symlink():
        raise RefusedRequest("output_dir must not be a symbolic link")
    try:
        root = project.resolve(strict=True)
        resolved = path.resolve()
    except (OSError, RuntimeError) as exc:
        raise RefusedRequest("Could not resolve the project and output directories") from exc
    if resolved != root and root not in resolved.parents:
        raise RefusedRequest("output_dir resolves outside the project directory")
    return resolved


def _unlink_quietly(path: Path) -> None:
    with contextlib.suppress(FileNotFoundError):
        path.unlink()


def _remaining_download_time(deadline: float) -> float:
    check_cancelled()
    remaining = deadline - monotonic()
    if remaining <= 0:
        raise TimeoutError("Poly Haven download exceeded its time limit")
    return remaining


class _DownloadDirectory:
    def __init__(self, path: Path, stack: contextlib.ExitStack) -> None:
        self.path = path
        self.identity = self._identity()
        self.fd: Optional[int] = None
        if {os.rename, os.stat, os.unlink} <= os.supports_dir_fd:
            # Keep a cleanup handle in case the verified directory is moved.
            self.fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
            stack.callback(os.close, self.fd)
            opened = os.fstat(self.fd)
            if (opened.st_dev, opened.st_ino) != self.identity:
                raise RefusedRequest("Download directory changed during validation")

    def _identity(self) -> Tuple[int, int]:
        info = self.path.lstat()
        if not stat.S_ISDIR(info.st_mode) or self.path.resolve(strict=True) != self.path:
            raise RefusedRequest("Download directory is no longer a canonical directory")
        return info.st_dev, info.st_ino

    def check(self) -> None:
        try:
            if self._identity() == self.identity:
                return
        except (OSError, RuntimeError) as exc:
            raise RefusedRequest("Download directory changed before writing") from exc
        raise RefusedRequest("Download directory changed before writing")

    def remove(self, path: Path) -> None:
        with contextlib.suppress(FileNotFoundError):
            if self.fd is not None:
                os.unlink(path.name, dir_fd=self.fd)
            else:
                self.check()
                path.unlink()

    def restore(self, backup: Path, target: Path) -> None:
        with contextlib.suppress(FileNotFoundError):
            if self.fd is not None:
                os.rename(backup.name, target.name, src_dir_fd=self.fd, dst_dir_fd=self.fd)
            else:
                self.check()
                backup.replace(target)

    def has_partial(self, part: Path) -> bool:
        try:
            if self.fd is not None:
                os.stat(part.name, dir_fd=self.fd, follow_symlinks=False)
            else:
                self.check()
                part.lstat()
        except FileNotFoundError:
            return False
        return True


class DownloadBatch:
    """Download several files into one directory, all or nothing.

    ``add`` checks a URL and a relative name without touching the network.
    ``run`` creates missing directories, streams every file into a temporary
    ``.part`` file beside its target, and moves the files into place only once
    all of them are complete; a replaced file is kept aside until every file is
    in place. On any failure, including an interrupt, it removes its temporary
    files, puts replaced files back, and removes every directory it created.
    A process killed outright cannot clean up, so ``run`` also removes stale
    ``.part`` files in the directories it writes to.
    """

    def __init__(self, output_dir: str, overwrite: bool = False) -> None:
        self.output_dir = validate_output_dir(output_dir)
        self.overwrite = overwrite
        self._deadline = monotonic() + DOWNLOAD_TIMEOUT_SECS
        self._entries: List[Tuple[str, Tuple[str, ...], Optional[int]]] = []
        self._names = set()

    def add(self, url: str, relative_name: str, declared_size: Any = None) -> None:
        validate_url(url, ALLOWED_DOWNLOAD_HOSTS)
        parts = split_relative_name(relative_name)
        key = "/".join(parts).lower()
        if key in self._names:
            raise RefusedRequest(f"Two downloads would write the same file {relative_name!r}")
        self._names.add(key)
        size = declared_size if isinstance(declared_size, int) and not isinstance(declared_size, bool) else None
        if size is not None and size > MAX_FILE_BYTES:
            raise RefusedRequest(f"{relative_name!r} is {size} bytes, over the {MAX_FILE_BYTES}-byte file limit")
        self._entries.append((url, parts, size))
        declared_total = sum(entry[2] or 0 for entry in self._entries)
        if declared_total > MAX_TOTAL_DOWNLOAD_BYTES:
            raise RefusedRequest(
                f"The files add up to {declared_total} bytes, over the {MAX_TOTAL_DOWNLOAD_BYTES}-byte limit per call"
            )

    def run(self) -> Tuple[List[str], int]:
        """Download every added file; return the final paths and the bytes written."""
        created_dirs: Dict[Path, os.stat_result] = {}
        staged: List[Tuple[Path, Path]] = []
        backups: Dict[Path, Path] = {}
        installing: List[Tuple[Path, Path]] = []
        directories: Dict[Path, _DownloadDirectory] = {}
        handles = contextlib.ExitStack()
        try:
            _remaining_download_time(self._deadline)
            base = self._prepare_output_dir(created_dirs)
            targets = []
            for _url, parts, _size in self._entries:
                target = self._target(base, parts, created_dirs)
                if target.parent not in directories:
                    directories[target.parent] = _DownloadDirectory(target.parent, handles)
                targets.append(target)
            for target in targets:
                directories[target.parent].check()
                _sweep_stale_partials(target)
            total = 0
            for (url, _parts, _size), target in zip(self._entries, targets):
                limit = min(MAX_FILE_BYTES, MAX_TOTAL_DOWNLOAD_BYTES - total)
                part, written = _stream_to_partial(url, target, limit, self._deadline, directories[target.parent])
                staged.append((part, target))
                total += written
            for part, target in staged:
                _remaining_download_time(self._deadline)
                directory = directories[target.parent]
                self._check_target(target)
                if target.exists():
                    backup = target.parent / f"{PARTIAL_PREFIX}{secrets.token_hex(8)}{BACKUP_SUFFIX}"
                    directory.check()
                    backups[target] = backup
                    target.replace(backup)
                _remaining_download_time(self._deadline)
                # A malicious local process with write access can still race this check and rename.
                directory.check()
                installing.append((part, target))
                part.replace(target)
            for directory in directories.values():
                directory.check()
            _remaining_download_time(self._deadline)
        except BaseException:
            for target, backup in backups.items():
                try:
                    directories[target.parent].restore(backup, target)
                except (OSError, RefusedRequest) as exc:
                    logger.warning("Could not restore Poly Haven backup %s (%s)", backup.name, type(exc).__name__)
            for part, target in reversed(installing):
                # A rename can complete before Python delivers an interrupt.
                with contextlib.suppress(OSError, RefusedRequest):
                    directory = directories[target.parent]
                    if target not in backups and not directory.has_partial(part):
                        directory.remove(target)
            for part, _target in staged:
                with contextlib.suppress(OSError, RefusedRequest):
                    directories[part.parent].remove(part)
            for directory in reversed(created_dirs):
                with contextlib.suppress(OSError, RuntimeError):
                    if directory.resolve(strict=True) == directory and os.path.samestat(
                        directory.lstat(), created_dirs[directory]
                    ):
                        directory.rmdir()
            raise
        else:
            for backup in backups.values():
                try:
                    directories[backup.parent].check()
                    _unlink_quietly(backup)
                except (OSError, RefusedRequest) as exc:
                    logger.warning(
                        "Could not remove obsolete Poly Haven backup %s (%s)", backup.name, type(exc).__name__
                    )
            return [str(target) for target in targets], total
        finally:
            handles.close()

    def _prepare_output_dir(self, created_dirs: Dict[Path, os.stat_result]) -> Path:
        path = self.output_dir
        if path.resolve() != path or path.is_symlink():
            raise RefusedRequest("output_dir changed before preparing the download")
        missing = []
        probe = path
        while not probe.exists() and not probe.is_symlink() and probe.parent != probe:
            missing.append(probe)
            probe = probe.parent
        if missing and not probe.is_dir():
            raise RefusedRequest(f"{probe} is not a directory")
        for directory in reversed(missing):
            directory.mkdir()
            created_dirs[directory] = directory.lstat()
        if not path.is_dir():
            raise RefusedRequest("output_dir is not a directory")
        return path

    def _target(self, base: Path, parts: Tuple[str, ...], created_dirs: Dict[Path, os.stat_result]) -> Path:
        directory = base
        for part in parts[:-1]:
            directory = directory / part
            if directory.is_symlink():
                raise RefusedRequest(f"{directory} is a symbolic link")
            if not directory.exists():
                directory.mkdir()
                created_dirs[directory] = directory.lstat()
            elif not directory.is_dir():
                raise RefusedRequest(f"{directory} is not a directory")
        target = directory / parts[-1]
        resolved = target.resolve()
        if base not in resolved.parents:
            raise RefusedRequest(f"{target} resolves outside output_dir")
        self._check_target(target)
        return target

    def _check_target(self, target: Path) -> None:
        if target.is_symlink():
            raise RefusedRequest(f"{target} is a symbolic link")
        if target.exists():
            if not target.is_file():
                raise RefusedRequest(f"{target} exists and is not a regular file")
            if not self.overwrite:
                raise RefusedRequest(f"{target} already exists; pass overwrite=true to replace it")


def _partial_prefix(target: Path) -> str:
    digest = hashlib.sha256(os.fsencode(os.path.normcase(target.name))).hexdigest()
    return f"{PARTIAL_PREFIX}{digest}-"


def _sweep_stale_partials(target: Path) -> None:
    """Remove only stale staging files for this target, regardless of overwrite."""
    prefix = _partial_prefix(target)
    partial_name = re.compile(rf"{re.escape(prefix)}[0-9a-f]{{16}}{re.escape(PARTIAL_SUFFIX)}")
    cutoff = time.time() - STALE_PARTIAL_SECS
    for part in target.parent.glob(f"{prefix}*{PARTIAL_SUFFIX}"):
        if not partial_name.fullmatch(part.name):
            continue
        with contextlib.suppress(OSError):
            if not part.is_symlink() and part.is_file() and part.stat().st_mtime < cutoff:
                part.unlink()


def _stream_to_partial(
    url: str, target: Path, limit: int, deadline: float, directory: _DownloadDirectory
) -> Tuple[Path, int]:
    """Stream ``url`` into a new ``.part`` file beside ``target``; return it and its size."""
    with _open(url, ALLOWED_DOWNLOAD_HOSTS, _remaining_download_time(deadline)) as response:
        _remaining_download_time(deadline)
        expected = _refuse_if_declared_too_large(response, limit, target.name)
        part = target.parent / f"{_partial_prefix(target)}{secrets.token_hex(8)}{PARTIAL_SUFFIX}"
        directory.check()
        handle = part.open("xb")
        try:
            written = 0
            with handle:
                while True:
                    chunk = response.read(DOWNLOAD_CHUNK_BYTES)
                    _remaining_download_time(deadline)
                    if not chunk:
                        break
                    written += len(chunk)
                    if written > limit:
                        raise RefusedRequest(f"{target.name} exceeds the {limit}-byte limit")
                    handle.write(chunk)
            if expected is not None and written != expected:
                raise OSError(f"Incomplete download of {target.name}: {written} of {expected} bytes")
        except BaseException:
            with contextlib.suppress(OSError, RefusedRequest):
                directory.remove(part)
            raise
    return part, written
