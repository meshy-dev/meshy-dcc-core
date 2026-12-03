"""A gateway that a host rebuilds or takes over applies its staged update.

``meshy-dcc list`` asks the gateway it starts to leave its staged update in
place. That request must not reach a gateway the guardian in a DCC host starts
later, even if the host somehow inherited it.
"""

from __future__ import annotations

import os

import meshy_dcc_core._server.gateway_guardian as gg

LEAVE_STAGED_UPDATE_ENV = "MESHY_DCC_LEAVE_STAGED_UPDATE"


def test_rebuilt_gateway_does_not_inherit_the_staged_update_request(monkeypatch, tmp_path) -> None:
    monkeypatch.setenv(LEAVE_STAGED_UPDATE_ENV, "1")
    cmd, env = gg.build_gateway_daemon_command(
        gateway_host="127.0.0.1",
        gateway_port=19867,
        registry_dir=str(tmp_path),
        dcc_type="custom-host",
        server_bin="fixture-gateway",
    )
    assert cmd[:2] == ["fixture-gateway", "gateway"]
    assert LEAVE_STAGED_UPDATE_ENV not in env
    assert env["MESHY_DCC_REGISTRY_DIR"] == str(tmp_path)
    # The host's own environment is left alone.
    assert os.environ[LEAVE_STAGED_UPDATE_ENV] == "1"
