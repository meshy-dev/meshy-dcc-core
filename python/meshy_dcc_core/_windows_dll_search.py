"""Windows DLL search setup for embedded Python hosts."""

from __future__ import annotations

import ntpath
import os
from pathlib import Path
import sys
import threading
from typing import Any

from meshy_dcc_core.constants import ENV_PYTHON3_DLL_DIR

_DLL_DIRECTORY_HANDLES: dict[str, Any] = {}
_DLL_DIRECTORY_LOCK = threading.Lock()


def prepare_embedded_python_dll_search() -> None:
    """Expose trusted embedded Python directories to ABI3 dependencies."""
    if sys.platform != "win32" or not hasattr(os, "add_dll_directory"):
        return
    directories = (
        os.environ.get(ENV_PYTHON3_DLL_DIR),
        sys.prefix,
        sys.base_prefix,
        Path(sys.executable).parent if sys.executable else None,
    )
    for directory in directories:
        if not directory:
            continue
        candidate = Path(directory)
        if not candidate.is_absolute():
            continue
        try:
            resolved = candidate.resolve(strict=True)
            if not resolved.is_dir():
                continue
            key = ntpath.normcase(str(resolved))
            with _DLL_DIRECTORY_LOCK:
                if key not in _DLL_DIRECTORY_HANDLES:
                    _DLL_DIRECTORY_HANDLES[key] = os.add_dll_directory(str(resolved))
        except (OSError, RuntimeError):
            continue
