"""Preflight the optional extension before starting a DCC server."""

from __future__ import annotations

import importlib
from pathlib import Path
import sys

import meshy_dcc_core
from meshy_dcc_core._windows_dll_search import prepare_embedded_python_dll_search
from meshy_dcc_core.constants import ENV_PYTHON3_DLL_DIR

_CORE_MODULE = "meshy_dcc_core._core"
_DIST_INFO_PREFIX = "meshy_dcc_core-"


def _imported_from_native_wheel() -> bool:
    """Whether wheel metadata beside the imported package declares a native build.

    Native and lite wheels share a distribution name, and both raise the same
    ``ModuleNotFoundError`` when ``_core`` is absent. The wheel contract marks
    native builds with ``Root-Is-Purelib: false``. Only metadata in the import
    root of this package counts, so other installations do not change the answer.
    """
    root = Path(meshy_dcc_core.__file__).absolute().parent.parent
    try:
        entries = list(root.iterdir())
    except OSError:
        return False
    for entry in entries:
        name = entry.name.lower()
        if not (name.startswith(_DIST_INFO_PREFIX) and name.endswith(".dist-info")):
            continue
        try:
            lines = (entry / "WHEEL").read_text(encoding="utf-8").splitlines()
        except OSError:
            continue
        for line in lines:
            key, _, value = line.partition(":")
            if key.strip().lower() == "root-is-purelib" and value.strip().lower() == "false":
                return True
    return False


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
