"""Resolve the active HTTP config implementation and bridge to PyO3."""

from __future__ import annotations

from contextlib import suppress
from typing import Any

from meshy_dcc_core._runtime.core_availability import is_core_extension_available
from meshy_dcc_core._runtime.mcp_http_config import McpHttpConfig as PureMcpHttpConfig

_REQUIRED_NATIVE_ARGS = ("port", "server_name", "server_version")
_NATIVE_CONSTRUCTOR_ARGS = (*_REQUIRED_NATIVE_ARGS, "enable_cors", "request_timeout_ms")


def resolve_mcp_http_config_class() -> type[Any]:
    """Return PyO3 ``McpHttpConfig`` when available, else the pure-Python dataclass."""
    if is_core_extension_available():
        with suppress(ImportError):
            from meshy_dcc_core._core import McpHttpConfig as CoreMcpHttpConfig

            return CoreMcpHttpConfig

    return PureMcpHttpConfig


def to_native_mcp_http_config(config: Any) -> Any:
    """Copy compatible config attributes when crossing into a PyO3 factory."""
    from meshy_dcc_core._core import McpHttpConfig as CoreMcpHttpConfig

    if config is None or isinstance(config, CoreMcpHttpConfig):
        return config

    if isinstance(config, PureMcpHttpConfig):
        overrides = config._native_overrides()
    else:
        try:
            overrides = vars(config).copy()
            overrides.update({name: getattr(config, name) for name in _REQUIRED_NATIVE_ARGS})
        except (AttributeError, TypeError) as exc:
            raise TypeError("Expected McpHttpConfig attributes: port, server_name and server_version") from exc

    kwargs = {name: overrides.pop(name) for name in _NATIVE_CONSTRUCTOR_ARGS if name in overrides}
    native = CoreMcpHttpConfig(**kwargs)
    if overrides.pop("endpoint_path", native.endpoint_path) != native.endpoint_path:
        raise ValueError("The native McpHttpConfig uses a fixed endpoint_path")
    for name, value in overrides.items():
        if name.startswith("_") or not hasattr(CoreMcpHttpConfig, name):
            raise TypeError(f"Unknown native McpHttpConfig attribute {name!r}")
        try:
            setattr(native, name, value)
        except AttributeError as exc:
            raise TypeError(f"Native McpHttpConfig attribute {name!r} is read-only") from exc
    return native


def __getattr__(name: str) -> Any:
    if name == "McpHttpConfig":
        return resolve_mcp_http_config_class()
    raise AttributeError(f"module {__name__!r} has no attribute {name!r}")
