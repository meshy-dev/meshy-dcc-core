"""Pure Python configs can cross the native server factory boundary."""

from __future__ import annotations

import pytest

from meshy_dcc_core._runtime.mcp_http_config import McpHttpConfig as PureMcpHttpConfig
from meshy_dcc_core._runtime.server_factory import create_adapter_server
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
        request_timeout_ms=500,
        gateway_port=0,
        registry_dir=str(tmp_path),
        adapter_version="1.2.3",
        instance_metadata={"project": "sample"},
        sandbox_policy=sandbox,
    )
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
    ):
        assert getattr(received[0], name) == getattr(config, name)
