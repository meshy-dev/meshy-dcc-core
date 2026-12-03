"""Preflight the optional extension before starting a DCC server."""

from __future__ import annotations

import importlib
import sys

from meshy_dcc_core._windows_dll_search import prepare_embedded_python_dll_search
from meshy_dcc_core.constants import ENV_PYTHON3_DLL_DIR

_CORE_MODULE = "meshy_dcc_core._core"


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
            return
        message = (
            f"Cannot load {_CORE_MODULE}. Check the host's Python ABI and reinstall a matching Meshy DCC Core wheel."
        )
        if sys.platform == "win32":
            message += f" If python3.dll is outside the host's Python directories, set {ENV_PYTHON3_DLL_DIR}."
        raise RuntimeError(message) from exc
