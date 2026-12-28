"""Locate the managed ``meshy-dcc-server`` binary.

Split out of ``gateway_guardian.py`` so the guardian keeps one responsibility:
deciding *whether* to (re)start the gateway. Finding the binary to start, and
deciding whether that binary belongs to the same release batch as the core, is
a separate concern and lives here.
"""

from __future__ import annotations

import importlib
import json
import logging
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import sys
import threading
from typing import TYPE_CHECKING
from typing import Any
from typing import Callable
from typing import Optional

if TYPE_CHECKING:
    _BinaryIdentity = tuple[str, int, int, int, int]

from meshy_dcc_core._version_util import parse_semver as _parse_semver
from meshy_dcc_core.constants import ENV_CORE_VERSION
from meshy_dcc_core.constants import ENV_LEAVE_STAGED_UPDATE
from meshy_dcc_core.constants import ENV_MCP_INSTALL_DIR
from meshy_dcc_core.constants import ENV_SERVER_BIN

logger = logging.getLogger(__name__)

# Once-per-process warning keys. The guardian patrol re-resolves the binary on
# a timer (``probe_interval_secs``, 5s by default), so an unmanaged or missing
# server repeated these lines on every cycle -- roughly 24 records per minute
# per host. One report is enough for an operator to act on.
_WARN_NOT_ON_PATH = "not-on-path"
_WARN_UNAVAILABLE = "unavailable"
_WARN_CLIENT_ONLY = "client-only"
_WARN_MODULE_BINARY_PATH_UNAVAILABLE = "module-binary-path-unavailable"
_WARN_MODULE_BINARY_PATH_FAILED = "module-binary-path-failed"
_WARN_NOT_MULTI_CALL = "not-multi-call"

# ``meshy-dcc`` became the Multi-Call binary (CLI and gateway in one) in
# 0.4.0. An older ``meshy-dcc`` is a client that cannot serve the gateway, even
# though its version banner looks the same.
_MULTI_CALL_MIN_VERSION = "0.4.0"
_GATEWAY_BINARY_STEMS = ("meshy-dcc", "meshy-dcc-server")

# Where the installers put the binary. A host started from the Dock, Finder or
# a launcher does not inherit the login shell's PATH, so PATH alone misses it.
_MACOS_LAUNCH_AGENT_PLIST = "ai.meshy.dcc.gateway.plist"
_SYSTEMD_UNIT = "meshy-dcc-gateway.service"
_WINDOWS_RUN_KEY = r"Software\Microsoft\Windows\CurrentVersion\Run"
_WINDOWS_RUN_VALUE_NAME = "MeshyDccGateway"
_WINDOWS_LAUNCHER_STEM = "meshy-dcc-launcher"
_WINDOWS_INSTALLER_DIR = ("Programs", "Meshy DCC")

# Already-reported ledgers, so the guardian's periodic re-ensure does not
# flood logs: version pairs once per (server, core) pair, resolution outcomes
# once per key above.
_SERVER_VERSION_DRIFT_WARNED: set = set()
_SERVER_BIN_WARNED: set = set()


def _warn_once(key: str, message: str, *args: Any) -> None:
    """Log *message* at WARNING, at most once per process for a given *key*.

    Resolution runs on the guardian's patrol timer rather than once at startup,
    so a permanently degraded host would otherwise log the same line forever.
    """
    if key in _SERVER_BIN_WARNED:
        return
    _SERVER_BIN_WARNED.add(key)
    logger.warning(message, *args)


def _server_bin_from_module() -> str:
    """Last-resort lookup through the importable ``meshy_dcc_server`` package.

    This path can resolve a copy that is *not* part of the current environment
    (a stale user-level install, for example), so callers treat it as a
    degraded outcome and log at WARNING level.
    """
    try:
        binary_path = importlib.import_module("meshy_dcc_server").binary_path
    except Exception as exc:
        _warn_once(
            _WARN_MODULE_BINARY_PATH_UNAVAILABLE,
            "meshy_dcc_server.binary_path unavailable: %s",
            exc,
        )
        return ""
    try:
        return str(binary_path())
    except Exception as exc:
        _warn_once(
            _WARN_MODULE_BINARY_PATH_FAILED,
            "meshy_dcc_server.binary_path failed: %s",
            exc,
        )
        return ""


def _server_module_version() -> str:
    """Return ``meshy_dcc_server.__version__`` when the package is importable."""
    module = sys.modules.get("meshy_dcc_server")
    if module is None:
        try:
            module = importlib.import_module("meshy_dcc_server")
        except Exception:
            return ""
    return str(getattr(module, "__version__", "") or "")


_PROBE_CACHE_MAX_ENTRIES = 32
_PROBE_CACHE_LOCK = threading.Lock()
_PROBE_CACHE: dict[str, tuple[_BinaryIdentity, tuple[str, bool]]] = {}


def _binary_file_identity(binary: str) -> Optional[_BinaryIdentity]:
    """Return ``(resolved_path, st_dev, st_ino, st_size, st_mtime_ns)`` or ``None``."""
    try:
        resolved = Path(binary).resolve(strict=True)
        stat_result = resolved.stat()
    except OSError:
        return None
    return (
        str(resolved),
        stat_result.st_dev,
        stat_result.st_ino,
        stat_result.st_size,
        stat_result.st_mtime_ns,
    )


def _clear_probe_cache() -> None:
    """Clear the cached binary probe results (used by tests)."""
    with _PROBE_CACHE_LOCK:
        _PROBE_CACHE.clear()


def _run_server_binary_probe(binary: str) -> Optional[tuple[str, bool]]:
    probe_env = dict(os.environ)
    probe_env[ENV_LEAVE_STAGED_UPDATE] = "1"
    try:
        result = subprocess.run(
            [binary, "--version"],
            check=True,
            capture_output=True,
            text=True,
            errors="replace",
            timeout=1,
            env=probe_env,
            creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
        )
    except (OSError, subprocess.SubprocessError):
        return None
    # Only the known version banners establish a capability. In particular,
    # an empty or malformed response does not identify a desktop build.
    stdout = result.stdout.strip()
    match = re.fullmatch(
        r"meshy-dcc(?:-server)?\s+"
        r"(?P<version>v?[0-9]+\.[0-9]+\.[0-9]+(?:[-+][0-9a-z.+-]+)?)"
        r"(?:\s+\(client-only\))?",
        stdout,
        flags=re.IGNORECASE,
    )
    if match is None:
        return None
    return match["version"], "client-only" not in stdout.lower()


def _probe_server_binary(binary: str) -> Optional[tuple[str, bool]]:
    """Probe a PATH binary for ``(version, server_capable)``, keyed by file identity.

    Sets ``MESHY_DCC_LEAVE_STAGED_UPDATE=1`` so read-only capability checks
    never apply a staged update. Returns ``(version, False)`` when the binary
    identifies itself as a ``client-only`` build (without embedded gateway
    support) so resolution can fall back to ``meshy-dcc-server``. A failed or
    unrecognized probe returns ``None`` and is retried on the next patrol.

    Each cached entry binds ``binary`` to ``(resolved_path, st_dev, st_ino,
    st_size, st_mtime_ns)`` so replacing a ``client-only`` binary in place with
    a desktop Multi-Call build invalidates the cached result immediately. When
    ``os.stat`` fails, any stale entry for ``binary`` is evicted and the probe
    runs uncached.
    """
    identity = _binary_file_identity(binary)
    if identity is None:
        with _PROBE_CACHE_LOCK:
            _PROBE_CACHE.pop(binary, None)
        return _run_server_binary_probe(binary)
    with _PROBE_CACHE_LOCK:
        cached = _PROBE_CACHE.get(binary)
        if cached is not None and cached[0] == identity:
            return cached[1]
    result = _run_server_binary_probe(binary)
    if result is None:
        return None
    with _PROBE_CACHE_LOCK:
        if binary not in _PROBE_CACHE and len(_PROBE_CACHE) >= _PROBE_CACHE_MAX_ENTRIES:
            _PROBE_CACHE.pop(next(iter(_PROBE_CACHE)))
        _PROBE_CACHE[binary] = (identity, result)
    return result


def _warn_on_server_version_drift(server_version: str, source: str) -> None:
    """Warn once per version pair when the selected binary drifts from core."""
    if not server_version:
        return
    core_version = _get_core_version()
    if not core_version or core_version == "0.0.0-dev":
        return
    server_semver = _parse_semver(server_version)
    core_semver = _parse_semver(core_version)
    if server_semver is None or core_semver is None:
        return
    if server_semver[:2] == core_semver[:2]:
        return
    key = (server_version, core_version)
    if key in _SERVER_VERSION_DRIFT_WARNED:
        return
    _SERVER_VERSION_DRIFT_WARNED.add(key)
    logger.warning(
        "meshy-dcc-server %s (%s) does not match meshy-dcc-core %s. "
        "Install both components from the same major.minor release.",
        server_version,
        source,
        core_version,
    )


def _binary_stem(binary: str) -> str:
    # Split on both separators: Windows commands are parsed on every platform.
    name = re.split(r"[\\/]", binary)[-1].lower()
    return name[: -len(".exe")] if name.endswith(".exe") else name


def _is_older_version(candidate: str, minimum: str) -> bool:
    """Return True when *candidate* is strictly older than *minimum*."""
    candidate_semver = _parse_semver(candidate)
    minimum_semver = _parse_semver(minimum)
    return candidate_semver is not None and minimum_semver is not None and candidate_semver < minimum_semver


def _gateway_capability(binary: str) -> tuple[Optional[str], Optional[str]]:
    """Probe *binary* and return ``(version, rejection)``.

    ``rejection`` is ``None`` for a binary that can serve the gateway. Otherwise
    it names why not: ``unverified`` (no recognizable ``--version``),
    ``client_only`` (a build without the gateway) or ``not_multi_call`` (a
    ``meshy-dcc`` from before the Multi-Call binary, which is only a client).
    """
    probe = _probe_server_binary(binary)
    if probe is None:
        return None, "unverified"
    version, server_capable = probe
    if not server_capable:
        return version, "client_only"
    if _binary_stem(binary) == "meshy-dcc" and _is_older_version(version, _MULTI_CALL_MIN_VERSION):
        return version, "not_multi_call"
    return version, None


def _install_dir_candidates() -> list[str]:
    """Binaries in the install script's directory and the Windows installer's."""
    suffix = ".exe" if os.name == "nt" else ""
    dirs: list[Path] = []
    install_dir = (os.environ.get(ENV_MCP_INSTALL_DIR) or "").strip()
    if install_dir:
        dirs.append(Path(install_dir).expanduser())
    dirs.append(Path.home() / ".local" / "bin")
    if os.name == "nt":
        local_app_data = (os.environ.get("LOCALAPPDATA") or "").strip()
        if local_app_data:
            dirs.append(Path(local_app_data).joinpath(*_WINDOWS_INSTALLER_DIR))
    return [str(directory / f"{stem}{suffix}") for directory in dirs for stem in _GATEWAY_BINARY_STEMS]


def _program_from_launch_agent(plist_path: Path) -> Optional[str]:
    """Return the first ``ProgramArguments`` entry of a LaunchAgent plist."""
    try:
        import plistlib

        with plist_path.open("rb") as handle:
            program_arguments = plistlib.load(handle).get("ProgramArguments")
    except Exception:
        return None
    if isinstance(program_arguments, list) and program_arguments and isinstance(program_arguments[0], str):
        return program_arguments[0]
    return None


def _systemd_unit_path() -> Optional[Path]:
    """Return the unit file ``meshy-dcc service install`` wrote on Linux."""
    default = Path.home() / ".config"
    configured = Path(os.environ.get("XDG_CONFIG_HOME") or "")
    config_dirs = [configured, default] if configured.is_absolute() else [default]
    paths = [config_dir / "systemd" / "user" / _SYSTEMD_UNIT for config_dir in config_dirs]
    return next((path for path in paths if path.is_file()), None)


def _command_from_systemd_unit(unit: str) -> list[str]:
    """Return the command that ``ExecStart=/bin/sh -c 'exec "$0" "$@"'`` is given."""
    for line in unit.splitlines():
        if line.startswith("ExecStart="):
            words = shlex.split(line[len("ExecStart=") :])
            return [word.replace("%%", "%").replace("$$", "$") for word in words[3:]]
    return []


def _systemd_unit_candidate() -> Optional[str]:
    """Return the program the Linux gateway service runs."""
    path = _systemd_unit_path() if sys.platform == "linux" else None
    try:
        command = _command_from_systemd_unit(path.read_text(encoding="utf-8")) if path else []
    except (OSError, ValueError):
        return None
    return command[0] if command else None


def _launch_agent_candidate() -> Optional[str]:
    """Return the program the macOS gateway LaunchAgent runs."""
    if sys.platform != "darwin":
        return None
    return _program_from_launch_agent(Path.home() / "Library" / "LaunchAgents" / _MACOS_LAUNCH_AGENT_PLIST)


def _first_command_token(command: str) -> str:
    command = command.strip()
    if command.startswith('"'):
        closing = command.find('"', 1)
        return command[1:closing] if closing > 0 else ""
    return command.split(" ", 1)[0]


def _run_key_candidate() -> Optional[str]:
    """Return the program the Windows sign-in Run entry starts.

    The installer starts ``meshy-dcc.exe`` through a windowless launcher that
    sits next to it; the launcher itself is not the gateway.
    """
    if os.name != "nt":
        return None
    try:
        import winreg

        with winreg.OpenKey(winreg.HKEY_CURRENT_USER, _WINDOWS_RUN_KEY) as key:  # type: ignore[attr-defined]
            command, _kind = winreg.QueryValueEx(key, _WINDOWS_RUN_VALUE_NAME)  # type: ignore[attr-defined]
    except Exception:
        return None
    return _program_from_run_command(command) if isinstance(command, str) else None


def _program_from_run_command(command: str) -> Optional[str]:
    program = _first_command_token(command)
    if not program:
        return None
    if _binary_stem(program) == _WINDOWS_LAUNCHER_STEM:
        # The launcher sits next to meshy-dcc.exe in the install directory.
        separator = max(program.rfind("\\"), program.rfind("/"))
        return f"{program[: separator + 1]}meshy-dcc.exe"
    return program


def _sentinel_candidates(registry_dir: Optional[str]) -> list[str]:
    """Return the executables of gateways that registered in *registry_dir* before."""
    from meshy_dcc_core._server._gateway_registry import _resolve_registry_dir

    try:
        raw = (_resolve_registry_dir(registry_dir) / "services.json").read_text(encoding="utf-8")
        data = json.loads(raw) if raw.strip() else []
    except Exception:
        return []
    rows = list(data.values()) if isinstance(data, dict) else data
    if not isinstance(rows, list):
        return []
    found: list[str] = []
    for row in rows:
        if not isinstance(row, dict) or row.get("dcc_type") != "__gateway__":
            continue
        metadata = row.get("metadata")
        exe = metadata.get("gateway_process_exe") if isinstance(metadata, dict) else None
        if isinstance(exe, str) and exe.strip():
            found.append(exe.strip())
    return found


def _path_key(binary: str) -> str:
    """Return a comparison key so one file found twice is probed once."""
    return os.path.normcase(str(Path(binary).absolute()))


def _known_location_candidates(registry_dir: Optional[str] = None) -> list[str]:
    """Gateway binaries outside PATH, in the order they are tried.

    Only existing files named ``meshy-dcc`` or ``meshy-dcc-server`` qualify: a
    gateway sentinel written by a host process names the host's executable,
    which must never be run with ``--version``.
    """
    raw: list[Optional[str]] = []
    sources: tuple[Callable[[], Any], ...] = (
        _install_dir_candidates,
        _launch_agent_candidate,
        _systemd_unit_candidate,
        _run_key_candidate,
        lambda: _sentinel_candidates(registry_dir),
    )
    for source in sources:
        # An unreadable home or install directory rules out that location only.
        try:
            found = source()
        except (OSError, RuntimeError):
            continue
        raw.extend(found if isinstance(found, list) else [found])
    seen: set[str] = set()
    candidates: list[str] = []
    for candidate in raw:
        if not candidate or _binary_stem(candidate) not in _GATEWAY_BINARY_STEMS:
            continue
        try:
            key = _path_key(candidate)
            if key in seen or not Path(candidate).is_file():
                continue
        except (OSError, ValueError):
            # A directory this user cannot traverse is not a usable install.
            continue
        seen.add(key)
        candidates.append(candidate)
    return candidates


def _gateway_binary_candidates(registry_dir: Optional[str] = None) -> list[tuple[str, str]]:
    """PATH then known locations, accounting for hosts opened before Windows setup."""
    candidates: list[tuple[str, str]] = []
    for name in _GATEWAY_BINARY_STEMS:
        binary = shutil.which(name)
        if binary:
            candidates.append((binary, "PATH"))
    on_path = {_path_key(binary) for binary, _source in candidates}
    for binary in _known_location_candidates(registry_dir):
        if _path_key(binary) not in on_path:
            candidates.append((binary, "install location"))
    # A host already open during setup inherits the old PATH indefinitely.
    # Prefer the verified replacement service only over the default script
    # directory. Leave managed environments and explicit overrides in charge.
    run_entry = _run_key_candidate()
    if not run_entry or len(candidates) < 2:
        return candidates
    first = candidates[0][0]
    try:
        if _path_key(str(Path(first).parent)) != _path_key(str(Path.home() / ".local" / "bin")):
            return candidates
        # The default directory may have been found before the Run key
        # and kept with different casing. Probe the retained spelling.
        key = _path_key(run_entry)
        registered = next((path for path, _ in candidates[1:] if _path_key(path) == key), None)
    except (OSError, RuntimeError, ValueError):
        return candidates
    if registered:
        version, rejected = _gateway_capability(registered)
        if version and not rejected:
            old, _ = _gateway_capability(first)
            if old and _is_older_version(old, version):
                candidates.sort(key=lambda pair: pair[0] != registered)
    return candidates


def _resolve_server_bin(registry_dir: Optional[str] = None) -> str:
    """Locate the Multi-Call ``meshy-dcc`` (or legacy ``meshy-dcc-server``) binary.

    Resolution order, deliberately putting the unmanaged lookup last:

    1. ``MESHY_DCC_SERVER_BIN`` — explicit operator override.
    2. ``shutil.which("meshy-dcc")`` then ``shutil.which("meshy-dcc-server")``
       — the PATH of the current environment. Under a managed (Rez/pip)
       deployment this is the resolved binary. A newer registered Windows
       gateway precedes the default script copy on a stale PATH.
    3. The known install locations (see ``_known_location_candidates``).
       A verified gateway from any of these takes precedence over a PATH
       candidate with an inconclusive probe.
    4. ``meshy_dcc_server.binary_path()`` — a legacy Python import, which can
       silently hit a copy that is not part of the resolve.

    Returns an empty string when there is no binary at all. Reaching step 4, or
    finding nothing, is logged at WARNING so the gap is observable instead of
    silent. The guardian re-runs this on every patrol cycle, so each outcome is
    reported once per process (see ``_warn_once``) rather than once per cycle.
    """
    explicit = (os.environ.get(ENV_SERVER_BIN) or "").strip()
    if explicit:
        return explicit
    unverified = None
    for binary, source in _gateway_binary_candidates(registry_dir):
        version, rejection = _gateway_capability(binary)
        if rejection is None:
            _warn_on_server_version_drift(version or "", source)
            return binary
        if rejection == "unverified":
            # Older binaries lack a usable --version, and a first run can be
            # slow to answer; keep the first one as a last resort, but prefer
            # a verified gateway if one is available.
            unverified = unverified or binary
        elif rejection == "client_only":
            _warn_once(
                _WARN_CLIENT_ONLY,
                "%s (%s) is a client-only build without gateway support.",
                _binary_stem(binary),
                binary,
            )
        else:
            _warn_once(
                _WARN_NOT_MULTI_CALL,
                "meshy-dcc %s (%s) is a client from before %s and cannot run the gateway.",
                version,
                binary,
                _MULTI_CALL_MIN_VERSION,
            )
    if unverified:
        return unverified
    _warn_once(
        _WARN_NOT_ON_PATH,
        "meshy-dcc is not on PATH or in a known install location; falling back to "
        "the legacy meshy_dcc_server Python package, which may resolve to an unmanaged install.",
    )
    from_module = _server_bin_from_module()
    if from_module:
        # The package supplies the binary here, so its version is evidence.
        _warn_on_server_version_drift(_server_module_version(), "Python package")
        return from_module
    _warn_once(
        _WARN_UNAVAILABLE,
        "meshy-dcc gateway binary unavailable; install Meshy DCC or set %s to an explicit path.",
        ENV_SERVER_BIN,
    )
    return ""


def resolve_takeover_binary(
    minimum_version: str,
    *,
    registry_dir: Optional[str] = None,
    server_bin: Optional[str] = None,
) -> tuple[Optional[str], str]:
    """Find a binary that can replace an older running gateway.

    Asking the running gateway to yield is only safe when its successor is in
    hand: a verified gateway build (not client-only, a Multi-Call
    ``meshy-dcc`` or a ``meshy-dcc-server``) at least as new as
    *minimum_version*. An explicit *server_bin* or ``MESHY_DCC_SERVER_BIN`` is
    the only candidate when given.

    Returns ``(binary, "")``, or ``(None, reason)`` when no binary qualifies.
    """
    explicit = (server_bin or "").strip() or (os.environ.get(ENV_SERVER_BIN) or "").strip()
    candidates = [explicit] if explicit else [binary for binary, _source in _gateway_binary_candidates(registry_dir)]
    if not candidates:
        return None, "no_gateway_binary"
    reason = ""
    for binary in candidates:
        version, rejection = _gateway_capability(binary)
        if rejection is None and version is not None and _is_older_version(version, minimum_version):
            rejection = "older_than_core"
        if rejection is None:
            return binary, ""
        reason = reason or rejection
    return None, reason


def _get_core_version() -> str:
    """Return the meshy-dcc-core version string, or an empty string if unknown.

    Checks ``MESHY_DCC_CORE_VERSION`` env var first, then tries to read from the
    installed ``meshy_dcc_core`` package metadata.
    """
    env_version = (os.environ.get(ENV_CORE_VERSION) or "").strip()
    if env_version:
        return env_version
    try:
        from importlib.metadata import version as _pkg_version

        return _pkg_version("meshy-dcc-core")
    except Exception:
        return ""
