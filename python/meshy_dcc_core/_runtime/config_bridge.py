"""Resolve the active HTTP config implementation and bridge to PyO3."""

from __future__ import annotations

from contextlib import suppress
from dataclasses import fields
from typing import Any

from meshy_dcc_core._runtime.core_availability import is_core_extension_available
from meshy_dcc_core._runtime.mcp_http_config import McpHttpConfig as PureMcpHttpConfig

_REQUIRED_NATIVE_ARGS = ("port", "server_name", "server_version")
_OPTIONAL_NATIVE_ARGS = ("enable_cors", "request_timeout_ms")
_NATIVE_PROPERTIES = (
    "adapter_version",
    *(
        field.name
        for field in fields(PureMcpHttpConfig)
        if field.name not in (*_REQUIRED_NATIVE_ARGS, *_OPTIONAL_NATIVE_ARGS, "endpoint_path")
    ),
)
_MISSING = object()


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

    try:
        kwargs = {name: getattr(config, name) for name in _REQUIRED_NATIVE_ARGS}
    except AttributeError as exc:
        raise TypeError("Expected McpHttpConfig attributes: port, server_name and server_version") from exc
    for name in _OPTIONAL_NATIVE_ARGS:
        value = getattr(config, name, _MISSING)
        if value is not _MISSING:
            kwargs[name] = value

    native = CoreMcpHttpConfig(**kwargs)
    if getattr(config, "endpoint_path", native.endpoint_path) != native.endpoint_path:
        raise ValueError("The native McpHttpConfig uses a fixed endpoint_path")
    for name in _NATIVE_PROPERTIES:
        value = getattr(config, name, _MISSING)
        if value is not _MISSING:
            setattr(native, name, value)
    return native


McpHttpConfig = resolve_mcp_http_config_class()
