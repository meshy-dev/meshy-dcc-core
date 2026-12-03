"""Pure-Python ``McpHttpConfig`` for py37-lite and sidecar-backed adapters."""

from __future__ import annotations

from dataclasses import dataclass
from dataclasses import field
from typing import Any

_UNSET = object()


def _default_server_version() -> str:
    try:
        from importlib import metadata as importlib_metadata
    except ImportError:
        try:
            import importlib_metadata  # type: ignore[import-not-found]
        except ImportError:
            return "0.0.0-dev"
    try:
        return importlib_metadata.version("meshy-dcc-core")
    except Exception:
        return "0.0.0-dev"


@dataclass
class McpHttpConfig:
    """Python-visible MCP HTTP server configuration without PyO3."""

    port: int = 0
    server_name: str = "meshy-dcc"
    server_version: str = field(default_factory=_default_server_version)
    host: str = "127.0.0.1"
    endpoint_path: str = "/mcp"
    enable_cors: bool = False
    request_timeout_ms: int = 30000
    session_ttl_secs: int = 3600
    enable_tool_cache: bool = False
    enable_prometheus: bool = False
    gateway_port: int = 19765
    registry_dir: str | None = None
    dcc_version: str | None = ""
    scene: str | None = ""
    dcc_type: str | None = ""
    host_pid: int | None = None
    instance_metadata: dict[str, str] = field(default_factory=dict)
    standalone_main_thread_execution: bool = False
    exclude_skill_stubs_from_tools_list: bool = False
    exclude_group_stubs_from_tools_list: bool = False
    job_storage_path: str | None = None
    job_retention_hours: int | None = None
    sandbox_policy: Any = None

    def __init__(
        self,
        port: Any = _UNSET,
        server_name: str | None = None,
        server_version: str | None = None,
        **kwargs: Any,
    ) -> None:
        # Lite defaults stay readable on this object while native defaults stay in PyO3.
        explicit = set(kwargs)
        if port is not _UNSET:
            explicit.add("port")
        if server_name is not None:
            explicit.add("server_name")
        if server_version is not None:
            explicit.add("server_version")
        self.port = 0 if port is _UNSET else int(port)
        self.server_name = server_name if server_name is not None else "meshy-dcc"
        self.server_version = server_version if server_version is not None else _default_server_version()
        self.host = str(kwargs.pop("host", "127.0.0.1"))
        self.endpoint_path = str(kwargs.pop("endpoint_path", "/mcp"))
        self.enable_cors = bool(kwargs.pop("enable_cors", False))
        self.request_timeout_ms = int(kwargs.pop("request_timeout_ms", 30000))
        self.session_ttl_secs = int(kwargs.pop("session_ttl_secs", 3600))
        self.enable_tool_cache = bool(kwargs.pop("enable_tool_cache", False))
        self.enable_prometheus = bool(kwargs.pop("enable_prometheus", False))
        self.gateway_port = int(kwargs.pop("gateway_port", 19765))
        self.registry_dir = kwargs.pop("registry_dir", None)
        for name in ("dcc_version", "scene", "dcc_type"):
            value = kwargs.pop(name, "")
            setattr(self, name, str(value) if value is not None else None)
        raw_host_pid = kwargs.pop("host_pid", None)
        self.host_pid = int(raw_host_pid) if raw_host_pid is not None else None
        metadata = kwargs.pop("instance_metadata", None)
        self.instance_metadata = dict(metadata) if isinstance(metadata, dict) else {}
        self.standalone_main_thread_execution = bool(kwargs.pop("standalone_main_thread_execution", False))
        self.exclude_skill_stubs_from_tools_list = bool(kwargs.pop("exclude_skill_stubs_from_tools_list", False))
        self.exclude_group_stubs_from_tools_list = bool(kwargs.pop("exclude_group_stubs_from_tools_list", False))
        self.job_storage_path = kwargs.pop("job_storage_path", None)
        raw_retention = kwargs.pop("job_retention_hours", None)
        self.job_retention_hours = int(raw_retention) if raw_retention is not None else None
        self.sandbox_policy = kwargs.pop("sandbox_policy", None)
        for key, value in kwargs.items():
            setattr(self, key, value)
        self.__explicit_fields = explicit

    def __setattr__(self, name: str, value: Any) -> None:
        super().__setattr__(name, value)
        explicit = self.__dict__.get("_McpHttpConfig__explicit_fields")
        if explicit is not None and name != "_McpHttpConfig__explicit_fields":
            explicit.add(name)

    def _native_overrides(self) -> dict[str, Any]:
        overrides = {name: value for name, value in vars(self).items() if name in self.__explicit_fields}
        if self.instance_metadata:
            overrides["instance_metadata"] = self.instance_metadata
        return overrides

    def __repr__(self) -> str:
        return (
            f"McpHttpConfig(port={self.port}, server_name={self.server_name!r}, server_version={self.server_version!r})"
        )
