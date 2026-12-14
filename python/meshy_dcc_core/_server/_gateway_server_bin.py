"""Locate the managed ``meshy-dcc-server`` binary.

Split out of ``gateway_guardian.py`` so the guardian keeps one responsibility:
deciding *whether* to (re)start the gateway. Finding the binary to start, and
deciding whether that binary belongs to the same release batch as the core, is
a separate concern and lives here.
"""

from __future__ import annotations

import importlib
import logging
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import threading
from typing import TYPE_CHECKING
from typing import Any
from typing import Optional

if TYPE_CHECKING:
    _BinaryIdentity = tuple[str, int, int, int, int]

from meshy_dcc_core._version_util import parse_semver as _parse_semver
from meshy_dcc_core.constants import ENV_CORE_VERSION
from meshy_dcc_core.constants import ENV_LEAVE_STAGED_UPDATE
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


def _resolve_server_bin() -> str:
    """Locate the Multi-Call ``meshy-dcc`` (or legacy ``meshy-dcc-server``) binary.

    Resolution order, deliberately putting the unmanaged lookup last:

    1. ``MESHY_DCC_SERVER_BIN`` — explicit operator override.
    2. ``shutil.which("meshy-dcc")`` then ``shutil.which("meshy-dcc-server")``
       — the PATH of the current environment. Under a managed (Rez/pip)
       deployment this is the resolved binary. A verified gateway takes
       precedence over a PATH candidate with an inconclusive probe.
    3. ``meshy_dcc_server.binary_path()`` — a legacy Python import, which can
       silently hit a copy that is not part of the resolve.

    Reaching step 3, or finding nothing at all, is logged at WARNING so the gap
    is observable instead of silent. The guardian re-runs this on every patrol
    cycle, so each outcome is reported once per process (see ``_warn_once``)
    rather than once per cycle.
    """
    explicit = (os.environ.get(ENV_SERVER_BIN) or "").strip()
    if explicit:
        return explicit
    unverified = None
    for name in ("meshy-dcc", "meshy-dcc-server"):
        binary = shutil.which(name)
        if not binary:
            continue
        result = _probe_server_binary(binary)
        if result is None:
            # Preserve PATH precedence for older binaries without a usable
            # --version, but prefer a verified gateway if one is available.
            unverified = unverified or binary
            continue
        version, server_capable = result
        if server_capable:
            _warn_on_server_version_drift(version, "PATH")
            return binary
        _warn_once(
            _WARN_CLIENT_ONLY,
            "%s on PATH (%s) is a client-only build without gateway support.",
            name,
            binary,
        )
    if unverified:
        return unverified
    _warn_once(
        _WARN_NOT_ON_PATH,
        "meshy-dcc is not on PATH; falling back to the legacy meshy_dcc_server "
        "Python package, which may resolve to an unmanaged install.",
    )
    from_module = _server_bin_from_module()
    if from_module:
        # The package supplies the binary here, so its version is evidence.
        _warn_on_server_version_drift(_server_module_version(), "Python package")
        return from_module
    _warn_once(
        _WARN_UNAVAILABLE,
        "meshy-dcc gateway binary unavailable; set %s to an explicit path.",
        ENV_SERVER_BIN,
    )
    return "meshy-dcc"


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
