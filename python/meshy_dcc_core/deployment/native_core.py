"""Preflight the optional extension before starting a DCC server."""

from __future__ import annotations

import base64
import csv
import hashlib
import importlib
from pathlib import Path
from pathlib import PurePosixPath
import sys

import meshy_dcc_core
from meshy_dcc_core._windows_dll_search import prepare_embedded_python_dll_search
from meshy_dcc_core.constants import ENV_PYTHON3_DLL_DIR

_CORE_MODULE = "meshy_dcc_core._core"
_DIST_INFO_PREFIX = "meshy_dcc_core-"


def _record_matches(info: Path, package: Path) -> bool:
    """Whether every package source file listed in *info*'s RECORD matches the disk."""
    try:
        package_root = package.resolve()
        with (info / "RECORD").open(encoding="utf-8", newline="") as handle:
            rows = list(csv.reader(handle))
    except (OSError, ValueError, csv.Error, RuntimeError):
        return False
    checked = False
    for row in rows:
        if len(row) < 2 or not row[0].startswith(package.name + "/") or not row[0].endswith(".py"):
            continue
        if ".." in PurePosixPath(row[0]).parts or "\\" in row[0] or not row[1].startswith("sha256="):
            return False
        try:
            source = (package.parent / row[0]).resolve()
            source.relative_to(package_root)
            digest = hashlib.sha256(source.read_bytes()).digest()
        except (OSError, ValueError, RuntimeError):
            return False
        if row[1] != "sha256=" + base64.urlsafe_b64encode(digest).rstrip(b"=").decode("ascii"):
            return False
        checked = True
    return checked


def _declares_native(info: Path) -> bool:
    try:
        lines = (info / "WHEEL").read_text(encoding="utf-8").splitlines()
    except (OSError, ValueError):
        return False
    for line in lines:
        key, _, value = line.partition(":")
        if key.strip().lower() == "root-is-purelib" and value.strip().lower() == "false":
            return True
    return False


def _imported_from_native_wheel() -> bool:
    """Whether the wheel that installed the imported package is a native build.

    Native and lite wheels share a distribution name, and both raise the same
    ``ModuleNotFoundError`` when ``_core`` is absent. The wheel contract marks
    native builds with ``Root-Is-Purelib: false``. Only metadata in the import
    root of this package counts, so other installations do not change the answer.
    Use RECORD to identify the installation when it is present. When several
    candidates exist, require exactly one matching RECORD. A lone WHEEL
    without a RECORD can still identify an unpacked native wheel.
    """
    package_file = vars(meshy_dcc_core).get("__file__")
    if not package_file:
        return False
    package = Path(package_file).absolute().parent
    try:
        infos = [entry for entry in package.parent.iterdir() if _is_our_dist_info(entry.name)]
    except OSError:
        return False
    if len(infos) > 1:
        infos = [info for info in infos if _record_matches(info, package)]
        return len(infos) == 1 and _declares_native(infos[0])
    if len(infos) != 1 or not _declares_native(infos[0]):
        return False
    info = infos[0]
    return not (info / "RECORD").is_file() or _record_matches(info, package)


def _is_our_dist_info(name: str) -> bool:
    name = name.lower()
    return name.startswith(_DIST_INFO_PREFIX) and name.endswith(".dist-info")


def preflight_native_core() -> None:
    """Allow lite installs and report damaged native installs before startup."""
    if _CORE_MODULE not in sys.modules:
        prepare_embedded_python_dll_search()
    try:
        core = importlib.import_module(_CORE_MODULE)
        for name in ("McpHttpConfig", "create_skill_server"):
            if not callable(getattr(core, name)):
                raise TypeError(f"{name} is not callable")
    except Exception as exc:
        if isinstance(exc, ModuleNotFoundError) and exc.name == _CORE_MODULE:
            if not _imported_from_native_wheel():
                return
            raise RuntimeError(
                f"The installed native Meshy DCC Core wheel is damaged: {_CORE_MODULE} is missing or "
                "does not match this Python. Reinstall the native wheel for the host's Python."
            ) from exc
        message = (
            f"Cannot load {_CORE_MODULE}. Check the host's Python ABI and reinstall a matching Meshy DCC Core wheel."
        )
        if sys.platform == "win32":
            message += f" If python3.dll is outside the host's Python directories, set {ENV_PYTHON3_DLL_DIR}."
        raise RuntimeError(message) from exc
