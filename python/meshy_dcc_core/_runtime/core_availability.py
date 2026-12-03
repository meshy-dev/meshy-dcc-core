"""Detect whether the compiled ``meshy_dcc_core._core`` extension is loadable."""

from __future__ import annotations

import importlib
import sys

_CORE_AVAILABLE: bool | None = None


def is_core_extension_available() -> bool:
    """Return ``True`` when the PyO3 ``_core`` extension can be imported."""
    global _CORE_AVAILABLE
    if sys.modules.get("meshy_dcc_core._core") is not None:
        _CORE_AVAILABLE = True
    if _CORE_AVAILABLE is not None:
        return _CORE_AVAILABLE

    try:
        importlib.import_module("meshy_dcc_core._core")
    except ImportError:
        _CORE_AVAILABLE = False
    else:
        _CORE_AVAILABLE = True
    return _CORE_AVAILABLE
