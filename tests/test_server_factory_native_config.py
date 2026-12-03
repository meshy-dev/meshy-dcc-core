"""Pure Python configs can cross the native server factory boundary."""

from __future__ import annotations

import inspect
import subprocess
import sys
from textwrap import dedent

import pytest

from meshy_dcc_core._runtime.config_bridge import to_native_mcp_http_config
from meshy_dcc_core._runtime.mcp_http_config import McpHttpConfig as PureMcpHttpConfig
from meshy_dcc_core._runtime.server_factory import create_adapter_server
from meshy_dcc_core.constants import ENV_GATEWAY_PORT
from meshy_dcc_core.server_base import create_skill_server


@pytest.mark.parametrize("factory", [create_adapter_server, create_skill_server])
def test_native_server_factories_convert_pure_config(monkeypatch, tmp_path, factory):
    core = pytest.importorskip("meshy_dcc_core._core")
    create_native = core.create_skill_server
    sandbox = object()
    config = PureMcpHttpConfig(
        port=0,
        server_name="sample-mcp",
        server_version="2.3.4",
        host="::1",
        enable_cors=True,
        shutdown_on_drop=True,
        request_timeout_ms=500,
        gateway_port=0,
        registry_dir=str(tmp_path),
        adapter_version="1.2.3",
        sandbox_policy=sandbox,
    )
    config.instance_metadata["project"] = "sample"
    config.dcc_type = "python"
    config.adapter_dcc = "ui-control"
    config.heartbeat_secs = 1
    config.stale_timeout_secs = 10
    config.allowed_skill_names = ["ui-control"]
    received = []

    def inspect_config(app_name, config, **kwargs):
        received.append(config)
        return create_native(app_name, config, **kwargs)

    monkeypatch.setattr(core, "create_skill_server", inspect_config)
    assert factory("sample", config) is not None
    assert len(received) == 1
    assert isinstance(received[0], core.McpHttpConfig)
    for name in (
        "port",
        "server_name",
        "server_version",
        "host",
        "enable_cors",
        "request_timeout_ms",
        "gateway_port",
        "registry_dir",
        "adapter_version",
        "instance_metadata",
        "sandbox_policy",
        "shutdown_on_drop",
        "dcc_type",
        "adapter_dcc",
        "heartbeat_secs",
        "stale_timeout_secs",
        "allowed_skill_names",
    ):
        assert getattr(received[0], name) == getattr(config, name)


def test_unset_pure_fields_keep_native_defaults(monkeypatch):
    core = pytest.importorskip("meshy_dcc_core._core")
    monkeypatch.setenv(ENV_GATEWAY_PORT, "25463")
    defaults = core.McpHttpConfig()
    bridged = to_native_mcp_http_config(PureMcpHttpConfig())

    assert bridged.gateway_port == 25463
    for name, descriptor in vars(core.McpHttpConfig).items():
        if not name.startswith("_") and inspect.isdatadescriptor(descriptor):
            assert getattr(bridged, name) == getattr(defaults, name), name

    explicit = to_native_mcp_http_config(PureMcpHttpConfig(gateway_port=19765, enable_tool_cache=False, scene=""))
    assert explicit.gateway_port == 19765
    assert explicit.enable_tool_cache is False
    assert explicit.scene == ""


def test_unknown_pure_config_field_raises():
    pytest.importorskip("meshy_dcc_core._core")
    with pytest.raises((TypeError, ValueError), match="unknown_option"):
        to_native_mcp_http_config(PureMcpHttpConfig(unknown_option=True))


def test_custom_pure_endpoint_raises():
    pytest.importorskip("meshy_dcc_core._core")
    with pytest.raises(ValueError, match="endpoint_path"):
        to_native_mcp_http_config(PureMcpHttpConfig(endpoint_path="/custom"))


@pytest.mark.parametrize("entrypoint", ["adapter", "public"])
def test_server_factory_uses_core_when_it_loads_later(entrypoint):
    code = dedent(
        """
        import sys
        from types import ModuleType

        core_name = "meshy_dcc_core._core"
        sys.modules[core_name] = None

        from meshy_dcc_core._runtime import core_availability
        from meshy_dcc_core._runtime.server_factory import create_adapter_server

        if sys.argv[1] == "adapter":
            assert core_availability._CORE_AVAILABLE is None
            def create():
                return create_adapter_server("sample", None)
        else:
            from meshy_dcc_core.server_base import create_skill_server
            def create():
                return create_skill_server("sample", None)

        assert not core_availability.is_core_extension_available()
        native_server = object()
        core = ModuleType(core_name)
        core.McpHttpConfig = type("McpHttpConfig", (), {})
        core.create_skill_server = lambda *args, **kwargs: native_server
        sys.modules[core_name] = core

        assert create() is native_server
        """
    )
    subprocess.run([sys.executable, "-c", code, entrypoint], check=True, timeout=20)
