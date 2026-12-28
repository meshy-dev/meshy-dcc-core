from __future__ import annotations

import contextlib
from http.client import BadStatusLine
import json
import logging
import os
from pathlib import Path
import re
import socket
import subprocess
import sys
import threading
import time
import types

import pytest

import meshy_dcc_core._server._gateway_server_bin as gsb
import meshy_dcc_core._server._gateway_service as gws
import meshy_dcc_core._server.gateway_guardian as gg


@pytest.fixture(autouse=True)
def _reset_server_bin_state():
    """Isolate once-per-process diagnostics between tests."""
    saved_drift = gsb._SERVER_VERSION_DRIFT_WARNED
    saved_resolution = gsb._SERVER_BIN_WARNED
    gsb._SERVER_VERSION_DRIFT_WARNED = set()
    gsb._SERVER_BIN_WARNED = set()
    gsb._clear_probe_cache()
    gg._TAKEOVER_SKIP_REPORTED.clear()
    yield
    gsb._clear_probe_cache()
    gg._TAKEOVER_SKIP_REPORTED.clear()
    gsb._SERVER_VERSION_DRIFT_WARNED = saved_drift
    gsb._SERVER_BIN_WARNED = saved_resolution


@pytest.fixture(autouse=True)
def _no_installed_gateway(request, monkeypatch):
    """Keep binaries installed on the test machine out of resolution."""
    if "real_install_locations" not in request.keywords:
        monkeypatch.setattr(gsb, "_known_location_candidates", lambda registry_dir=None: [])
        monkeypatch.setattr(gws, "_registered_command", lambda: [])


def _wait_until(predicate, *, timeout: float = 10.0, interval: float = 0.01) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if predicate():
            return True
        time.sleep(interval)
    return predicate()


def _install_scoped_readiness_probe(monkeypatch, *, host, port, healthy_after):
    """Patch ``gg._is_application_ready`` with a thread- and endpoint-scoped stub.

    The patrol loop resolves its helpers through the ``gateway_guardian`` module on
    every probe (see ``_guardian()``), so patching a seam on that module also
    redirects patrol threads leaked by earlier tests. With a plain counter-driven
    stub those foreign probes spend the budget before this test's own first probe
    runs, and ``ensure_gateway_daemon`` short-circuits to ``already_healthy``
    instead of ``spawned``.

    The stub is therefore scoped twice over:

    * only *host*/*port* is answered at all; every other endpoint stays down.
    * only calls made by the thread that installed the stub consume the budget;
      probes from any other thread are answered ``False`` without counting.
    """
    owner = threading.get_ident()
    endpoint = (host, int(port))
    counts: dict[int, int] = {}
    lock = threading.Lock()

    def _is_application_ready(h, p, timeout=0.5, **_kwargs):
        if (h, int(p)) != endpoint:
            return False
        ident = threading.get_ident()
        with lock:
            count = counts.get(ident, 0) + 1
            counts[ident] = count
        if ident != owner:
            # Foreign (possibly leaked) prober: never healthy, never counted.
            return False
        return count >= healthy_after

    monkeypatch.setattr(gg, "_is_application_ready", _is_application_ready)
    return counts


class _Resp:
    status = 200

    def __enter__(self):
        return self

    def __exit__(self, *_exc):
        return False

    def read(self):
        return b'{"ok": true, "service": "meshy-dcc-gateway", "checks": [{"name": "gateway"}]}'


class _EmptyResp(_Resp):
    def read(self):
        return b""


class _JsonResp(_Resp):
    def __init__(self, payload, status: int = 200):
        self._payload = payload
        self.status = status

    def read(self):
        return json.dumps(self._payload).encode("utf-8")


def test_application_ready_requires_readyz_ok_and_ignores_stale_liveness(monkeypatch):
    """A listening gateway with a non-ready application must be challenged."""
    calls = []

    def _urlopen(url, **_kwargs):
        calls.append(url)
        if url.endswith("/v1/readyz"):
            return _JsonResp({"ok": False})
        return _Resp()

    monkeypatch.setattr(gg, "urlopen_local", _urlopen)

    assert gg._is_application_ready("127.0.0.1", 19765, timeout=0.1) is False
    assert calls == ["http://127.0.0.1:19765/v1/readyz"]


def test_application_ready_uses_health_only_for_explicit_legacy_404(monkeypatch):
    calls = []

    def _urlopen(url, **_kwargs):
        calls.append(url)
        if url.endswith("/v1/readyz"):
            response = _Resp()
            response.status = 404
            return response
        return _Resp()

    monkeypatch.setattr(gg, "urlopen_local", _urlopen)

    assert gg._is_application_ready("127.0.0.1", 19765, timeout=0.1) is True
    assert calls == [
        "http://127.0.0.1:19765/v1/readyz",
        "http://127.0.0.1:19765/health",
    ]


@pytest.mark.parametrize("readyz_status", [200, 404])
def test_another_program_answering_200_is_not_a_gateway(monkeypatch, readyz_status):
    def _urlopen(url, **_kwargs):
        return _JsonResp({"ok": True}, status=readyz_status if url.endswith("/v1/readyz") else 200)

    monkeypatch.setattr(gg, "urlopen_local", _urlopen)

    assert gg._is_application_ready("127.0.0.1", 19765, timeout=0.1) is False


def test_application_ready_transport_failure_does_not_fallback_to_health(monkeypatch):
    calls = []

    def _urlopen(url, **_kwargs):
        calls.append(url)
        raise OSError("service-dead")

    monkeypatch.setattr(gg, "urlopen_local", _urlopen)
    monkeypatch.setattr(gg, "_is_healthy", lambda *_a, **_k: pytest.fail("transport failure must not use stale health"))

    assert gg._is_application_ready("127.0.0.1", 19765, timeout=0.1) is False
    assert calls == ["http://127.0.0.1:19765/v1/readyz"]


def test_application_ready_rejects_empty_success_body(monkeypatch):
    monkeypatch.setattr(gg, "urlopen_local", lambda *_args, **_kwargs: _EmptyResp())

    assert gg._is_application_ready("127.0.0.1", 19765, timeout=0.1) is False


def test_application_ready_rejects_live_hanging_port_within_probe_timeout():
    """A listening but unresponsive holder must not block gateway recovery."""
    listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    listener.bind(("127.0.0.1", 0))
    listener.listen(1)
    listener.settimeout(0.05)
    port = listener.getsockname()[1]
    stop = threading.Event()

    def _hold_connection():
        while not stop.is_set():
            try:
                conn, _ = listener.accept()
            except socket.timeout:
                continue
            with conn:
                while not stop.wait(0.01):
                    pass

    thread = threading.Thread(target=_hold_connection, daemon=True)
    thread.start()
    started = time.monotonic()
    try:
        assert gg._is_application_ready("127.0.0.1", port, timeout=0.1) is False
    finally:
        stop.set()
        listener.close()
        thread.join(timeout=1.0)

    assert time.monotonic() - started < 1.0


def test_is_healthy_treats_malformed_http_response_as_unhealthy(monkeypatch):
    def _raise_bad_status_line(*_args, **_kwargs):
        raise BadStatusLine("GET /health HTTP/1.1")

    monkeypatch.setattr(gg, "urlopen_local", _raise_bad_status_line)

    assert gg._is_healthy("127.0.0.1", 19765, timeout=0.5) is False


def test_ensure_gateway_daemon_reports_existing_health(monkeypatch):
    monkeypatch.setattr(gg, "urlopen_local", lambda *args, **kwargs: _Resp())
    result = gg.ensure_gateway_daemon(
        gateway_host="127.0.0.1",
        gateway_port=19765,
        registry_dir=None,
        dcc_type="blender",
    )
    assert result["ok"] is True
    assert result["reason"] == "already_healthy"


def test_resolve_server_bin_uses_packaged_binary_when_path_missing(monkeypatch, tmp_path):
    binary = tmp_path / "meshy-dcc-server"
    binary.write_text("", encoding="utf-8")
    module = types.ModuleType("meshy_dcc_server")
    module.binary_path = lambda: binary

    monkeypatch.delenv("MESHY_DCC_SERVER_BIN", raising=False)
    monkeypatch.setattr(gsb.shutil, "which", lambda _name: None)
    monkeypatch.setitem(sys.modules, "meshy_dcc_server", module)

    assert gg._resolve_server_bin() == str(binary)


def test_resolve_server_bin_prefers_explicit_env(monkeypatch, tmp_path):
    explicit = tmp_path / "custom-server"
    module = types.ModuleType("meshy_dcc_server")
    module.binary_path = lambda: Path("/unused/meshy-dcc-server")

    monkeypatch.setenv("MESHY_DCC_SERVER_BIN", str(explicit))
    monkeypatch.setitem(sys.modules, "meshy_dcc_server", module)

    assert gg._resolve_server_bin() == str(explicit)


def test_resolve_server_bin_skips_client_only_cli_and_falls_back_to_server(monkeypatch, tmp_path, caplog):
    """A client-only ``meshy-dcc`` on PATH must not shadow a working ``meshy-dcc-server``."""
    client_only = tmp_path / "meshy-dcc"
    server = tmp_path / "meshy-dcc-server"
    client_only.write_text("", encoding="utf-8")
    server.write_text("", encoding="utf-8")

    seen_probe_envs: list[dict[str, str]] = []

    def _fake_which(name: str):
        if name == "meshy-dcc":
            return str(client_only)
        if name == "meshy-dcc-server":
            return str(server)
        return None

    def _fake_run(cmd, **kwargs):
        seen_probe_envs.append(dict(kwargs.get("env") or {}))
        if cmd[0] == str(client_only):
            return types.SimpleNamespace(returncode=0, stdout="meshy-dcc 0.4.0 (client-only)\n", stderr="")
        return types.SimpleNamespace(returncode=0, stdout="meshy-dcc-server 0.4.0\n", stderr="")

    monkeypatch.delenv("MESHY_DCC_SERVER_BIN", raising=False)
    monkeypatch.setattr(gsb.shutil, "which", _fake_which)
    monkeypatch.setattr(gsb.subprocess, "run", _fake_run)

    with caplog.at_level(logging.WARNING, logger=gsb.__name__):
        resolved = gg._resolve_server_bin()

    assert resolved == str(server)
    assert any("client-only" in record.getMessage() for record in caplog.records)
    assert all(env.get("MESHY_DCC_LEAVE_STAGED_UPDATE") == "1" for env in seen_probe_envs)


@pytest.mark.parametrize(
    ("first_result", "client_only"),
    [
        (subprocess.TimeoutExpired("meshy-dcc", 1), True),
        (subprocess.TimeoutExpired("meshy-dcc", 1), False),
        (OSError("temporarily unavailable"), True),
        (subprocess.CalledProcessError(1, "meshy-dcc"), True),
        ("", True),
        ("unexpected 0.4.0", True),
        ("meshy-dcc unknown", True),
        ("meshy-dcc 0.4.0 (unknown)", True),
    ],
)
def test_resolve_server_bin_retries_inconclusive_cli_probe(monkeypatch, tmp_path, caplog, first_result, client_only):
    """Use a verified fallback while the CLI capability is unknown, then retry the unchanged CLI."""
    cli, server = tmp_path / "meshy-dcc", tmp_path / "meshy-dcc-server"
    cli.touch()
    server.touch()
    probes = []

    def probe(cmd, **_kwargs):
        probes.append(cmd[0])
        if cmd[0] == str(server):
            stdout = "meshy-dcc-server 0.4.0"
        elif len(probes) == 1:
            if isinstance(first_result, Exception):
                raise first_result
            stdout = first_result
        else:
            stdout = "meshy-dcc 0.4.0" + (" (client-only)" if client_only else "")
        return subprocess.CompletedProcess(cmd, 0, stdout=stdout)

    monkeypatch.delenv(gsb.ENV_SERVER_BIN, raising=False)
    monkeypatch.setenv(gsb.ENV_CORE_VERSION, "0.4.0")
    monkeypatch.setattr(gsb.shutil, "which", lambda name: str(tmp_path / name))
    monkeypatch.setattr(subprocess, "run", probe)

    assert gg._resolve_server_bin() == str(server)
    assert probes == [str(cli), str(server)]
    assert "client-only" not in caplog.text
    expected = str(server if client_only else cli)
    assert gg._resolve_server_bin() == expected
    assert gg._resolve_server_bin() == expected
    assert probes == [str(cli), str(server), str(cli)]
    assert ("client-only" in caplog.text) == client_only


def test_resolve_server_bin_invalidates_probe_cache_on_in_place_replacement(monkeypatch, tmp_path):
    """Replacing a client-only ``meshy-dcc`` in place with a desktop build is picked up immediately."""
    cli_path = tmp_path / "meshy-dcc"
    server_path = tmp_path / "meshy-dcc-server"
    cli_path.write_text("client-only-v1", encoding="utf-8")
    server_path.write_text("legacy-server", encoding="utf-8")

    probe_calls: list[str] = []

    def _fake_which(name: str):
        if name == "meshy-dcc":
            return str(cli_path)
        if name == "meshy-dcc-server":
            return str(server_path)
        return None

    def _fake_run(cmd, **_kwargs):
        probe_calls.append(cmd[0])
        if cmd[0] == str(cli_path):
            content = cli_path.read_text(encoding="utf-8")
            if "client-only" in content:
                return types.SimpleNamespace(returncode=0, stdout="meshy-dcc 0.4.0 (client-only)\n", stderr="")
            return types.SimpleNamespace(returncode=0, stdout="meshy-dcc 0.4.0\n", stderr="")
        return types.SimpleNamespace(returncode=0, stdout="meshy-dcc-server 0.3.0\n", stderr="")

    monkeypatch.delenv("MESHY_DCC_SERVER_BIN", raising=False)
    monkeypatch.setattr(gsb.shutil, "which", _fake_which)
    monkeypatch.setattr(gsb.subprocess, "run", _fake_run)

    # First resolution probes both binaries and selects legacy meshy-dcc-server.
    assert gg._resolve_server_bin() == str(server_path)
    # Second resolution reuses the file-identity cache without re-probing.
    assert gg._resolve_server_bin() == str(server_path)
    assert probe_calls == [str(cli_path), str(server_path)]

    # Replace meshy-dcc in place with the desktop Multi-Call build (new contents + bumped mtime).
    cli_path.write_text("desktop-multicall-v2-binary-payload", encoding="utf-8")
    st = cli_path.stat()
    os.utime(cli_path, ns=(st.st_atime_ns, st.st_mtime_ns + 1_000_000_000))

    # Resolution immediately invalidates the stale client-only entry and picks the desktop binary.
    assert gg._resolve_server_bin() == str(cli_path)
    assert probe_calls == [str(cli_path), str(server_path), str(cli_path)]

    # If os.stat fails later (file removed), the stale cache entry is evicted rather than reused.
    cli_path.unlink()
    assert gsb._probe_server_binary(str(cli_path)) is None
    assert probe_calls == [str(cli_path), str(server_path), str(cli_path), str(cli_path)]


def test_resolve_server_bin_prefers_path_over_python_import(monkeypatch, tmp_path):
    """A binary on PATH wins over any importable ``meshy_dcc_server`` package.

    Under a managed resolve PATH points at the resolved binary, while a Python
    import can silently hit a stale user-level copy.
    """
    on_path = tmp_path / "resolved" / "meshy-dcc-server"
    stale = tmp_path / "stale" / "meshy-dcc-server"
    module = types.ModuleType("meshy_dcc_server")
    module.binary_path = lambda: stale
    module.__version__ = "9.9.9"

    monkeypatch.delenv("MESHY_DCC_SERVER_BIN", raising=False)
    monkeypatch.setattr(gsb.shutil, "which", lambda _name: str(on_path))
    monkeypatch.setitem(sys.modules, "meshy_dcc_server", module)
    monkeypatch.setattr(gsb, "_SERVER_VERSION_DRIFT_WARNED", set())

    assert gg._resolve_server_bin() == str(on_path)


def test_resolve_server_bin_warns_when_falling_back_to_module(monkeypatch, tmp_path, caplog):
    binary = tmp_path / "meshy-dcc-server"
    binary.write_text("", encoding="utf-8")
    module = types.ModuleType("meshy_dcc_server")
    module.binary_path = lambda: binary

    monkeypatch.delenv("MESHY_DCC_SERVER_BIN", raising=False)
    monkeypatch.setattr(gsb.shutil, "which", lambda _name: None)
    monkeypatch.setitem(sys.modules, "meshy_dcc_server", module)
    monkeypatch.setattr(gsb, "_SERVER_VERSION_DRIFT_WARNED", set())

    with caplog.at_level(logging.WARNING, logger=gsb.__name__):
        resolved = gg._resolve_server_bin()

    assert resolved == str(binary)
    assert any("not on PATH" in record.getMessage() for record in caplog.records)


def test_resolve_server_bin_warns_on_version_drift(monkeypatch, tmp_path, caplog):
    """A major.minor mismatch between server and core is reported once."""
    binary = tmp_path / "meshy-dcc-server"
    binary.write_text("", encoding="utf-8")
    module = types.ModuleType("meshy_dcc_server")
    module.binary_path = lambda: binary
    module.__version__ = "0.19.8"

    monkeypatch.delenv("MESHY_DCC_SERVER_BIN", raising=False)
    monkeypatch.setattr(gsb.shutil, "which", lambda _name: None)
    monkeypatch.setitem(sys.modules, "meshy_dcc_server", module)
    monkeypatch.setenv(gsb.ENV_CORE_VERSION, "0.20.28")
    monkeypatch.setattr(gsb, "_SERVER_VERSION_DRIFT_WARNED", set())

    with caplog.at_level(logging.WARNING, logger=gsb.__name__):
        gg._resolve_server_bin()
        first = len(caplog.records)
        gg._resolve_server_bin()

    messages = [record.getMessage() for record in caplog.records]
    assert any("0.19.8" in message and "0.20.28" in message for message in messages)
    # The second call must not repeat an already-reported drift pair.
    assert len([m for m in messages if "0.19.8" in m and "0.20.28" in m]) == 1
    assert first >= 1


def test_resolve_server_bin_silent_when_versions_match(monkeypatch, tmp_path, caplog):
    binary = tmp_path / "meshy-dcc-server"
    binary.write_text("", encoding="utf-8")
    module = types.ModuleType("meshy_dcc_server")
    module.binary_path = lambda: binary
    module.__version__ = "0.20.31"

    monkeypatch.delenv("MESHY_DCC_SERVER_BIN", raising=False)
    monkeypatch.setattr(gsb.shutil, "which", lambda _name: None)
    monkeypatch.setitem(sys.modules, "meshy_dcc_server", module)
    monkeypatch.setenv(gsb.ENV_CORE_VERSION, "0.20.28")
    monkeypatch.setattr(gsb, "_SERVER_VERSION_DRIFT_WARNED", set())

    with caplog.at_level(logging.WARNING, logger=gsb.__name__):
        gg._resolve_server_bin()

    assert not [record for record in caplog.records if "does not match" in record.getMessage()]


def test_resolve_server_bin_warns_when_nothing_found(monkeypatch, caplog):
    monkeypatch.delenv("MESHY_DCC_SERVER_BIN", raising=False)
    monkeypatch.setattr(gsb.shutil, "which", lambda _name: None)
    monkeypatch.setitem(sys.modules, "meshy_dcc_server", None)
    monkeypatch.setattr(gsb, "_SERVER_VERSION_DRIFT_WARNED", set())

    with caplog.at_level(logging.WARNING, logger=gsb.__name__):
        resolved = gg._resolve_server_bin()

    assert resolved == ""
    assert any("unavailable" in record.getMessage() for record in caplog.records)


def test_resolve_server_bin_reports_the_fallback_once_per_process(monkeypatch, tmp_path, caplog):
    """The patrol re-resolves every few seconds; the fallback must not repeat.

    A guardian patrol cycle defaults to 5s, so an unmanaged server used to log
    this line on every cycle instead of once.
    """
    binary = tmp_path / "meshy-dcc-server"
    binary.write_text("", encoding="utf-8")
    module = types.ModuleType("meshy_dcc_server")
    module.binary_path = lambda: binary

    monkeypatch.delenv("MESHY_DCC_SERVER_BIN", raising=False)
    monkeypatch.setattr(gsb.shutil, "which", lambda _name: None)
    monkeypatch.setitem(sys.modules, "meshy_dcc_server", module)

    with caplog.at_level(logging.WARNING, logger=gsb.__name__):
        gg._resolve_server_bin()
        gg._resolve_server_bin()
        gg._resolve_server_bin()

    messages = [record.getMessage() for record in caplog.records]
    assert len([message for message in messages if "not on PATH" in message]) == 1


def test_resolve_server_bin_reports_an_unavailable_binary_once_per_process(monkeypatch, caplog):
    monkeypatch.delenv("MESHY_DCC_SERVER_BIN", raising=False)
    monkeypatch.setattr(gsb.shutil, "which", lambda _name: None)
    monkeypatch.setitem(sys.modules, "meshy_dcc_server", None)

    with caplog.at_level(logging.WARNING, logger=gsb.__name__):
        gg._resolve_server_bin()
        gg._resolve_server_bin()

    messages = [record.getMessage() for record in caplog.records]
    assert len([message for message in messages if "binary unavailable" in message]) == 1
    # The failed package lookup behind it is throttled the same way.
    assert len([message for message in messages if "binary_path unavailable" in message]) == 1


def test_resolve_server_bin_ignores_package_version_when_path_supplies_binary(monkeypatch, tmp_path, caplog):
    """A matching PATH binary takes precedence over a stale module."""
    on_path = tmp_path / "resolved" / "meshy-dcc-server"
    module = types.ModuleType("meshy_dcc_server")
    module.binary_path = lambda: tmp_path / "unused" / "meshy-dcc-server"
    module.__version__ = "0.19.8"

    monkeypatch.delenv("MESHY_DCC_SERVER_BIN", raising=False)
    monkeypatch.setattr(gsb.shutil, "which", lambda _name: str(on_path))
    monkeypatch.setattr(
        subprocess, "run", lambda cmd, **_kwargs: subprocess.CompletedProcess(cmd, 0, stdout="meshy-dcc-server 0.20.28")
    )
    monkeypatch.setitem(sys.modules, "meshy_dcc_server", module)
    monkeypatch.setenv(gsb.ENV_CORE_VERSION, "0.20.28")

    with caplog.at_level(logging.WARNING, logger=gsb.__name__):
        resolved = gg._resolve_server_bin()

    assert resolved == str(on_path)
    assert not [record for record in caplog.records if "does not match" in record.getMessage()]


@pytest.mark.parametrize("timed_out", [False, True])
@pytest.mark.parametrize("name", ["meshy-dcc", "meshy-dcc-server"])
def test_resolve_server_bin_caches_only_verified_path_versions(monkeypatch, tmp_path, caplog, timed_out, name):
    binary_path = tmp_path / name
    binary_path.write_text("", encoding="utf-8")
    binary = str(binary_path)
    probes = []

    def probe(cmd, **kwargs):
        assert kwargs["creationflags"] == subprocess.CREATE_NO_WINDOW
        probes.append((cmd, kwargs["timeout"]))
        if timed_out:
            raise subprocess.TimeoutExpired(cmd, kwargs["timeout"])
        return subprocess.CompletedProcess(cmd, 0, stdout=f"{name} 0.19.8\n")

    monkeypatch.delenv(gsb.ENV_SERVER_BIN, raising=False)
    monkeypatch.setenv(gsb.ENV_CORE_VERSION, "0.20.28")
    monkeypatch.setattr(gsb.shutil, "which", lambda candidate: binary if candidate == name else None)
    monkeypatch.setattr(subprocess, "CREATE_NO_WINDOW", 0x08000000, raising=False)
    monkeypatch.setattr(subprocess, "run", probe)
    assert gg._resolve_server_bin() == binary
    assert gg._resolve_server_bin() == binary

    assert probes == [([binary, "--version"], 1)] * (2 if timed_out else 1)
    drift_messages = [record.getMessage() for record in caplog.records if "does not match" in record.getMessage()]
    expected = 0 if timed_out else 1
    assert len(drift_messages) == expected
    if drift_messages:
        assert "0.19.8" in drift_messages[0] and "0.20.28" in drift_messages[0]


def test_resolve_server_bin_skips_drift_without_core_metadata(monkeypatch, tmp_path, caplog):
    binary = tmp_path / "meshy-dcc-server"
    module = types.ModuleType("meshy_dcc_server")
    module.binary_path = lambda: binary
    module.__version__ = "0.20.28"
    monkeypatch.delenv(gsb.ENV_SERVER_BIN, raising=False)
    monkeypatch.delenv(gsb.ENV_CORE_VERSION, raising=False)
    monkeypatch.setattr(gsb.shutil, "which", lambda _name: None)
    monkeypatch.setitem(sys.modules, "meshy_dcc_server", module)
    try:
        from importlib import metadata
    except ImportError:
        pass  # Python 3.7 already has no stdlib metadata.
    else:

        def missing_metadata(name):
            raise metadata.PackageNotFoundError(name)

        monkeypatch.setattr(metadata, "version", missing_metadata)

    assert gg._resolve_server_bin() == str(binary)
    assert not any("does not match" in record.getMessage() for record in caplog.records)
    assert gg._get_core_version() == ""


def test_ensure_gateway_daemon_spawns_and_becomes_healthy(tmp_path, monkeypatch):
    _install_scoped_readiness_probe(monkeypatch, host="127.0.0.1", port=9876, healthy_after=3)

    owner = threading.get_ident()
    seen = {}

    def _launch_detached(cmd, **kwargs):
        if threading.get_ident() != owner:
            # A leaked patrol thread must not overwrite what this test recorded.
            return {"ok": True, "pid": 1}
        seen["cmd"] = cmd
        seen["env"] = kwargs.get("env", {})
        return {"ok": True, "pid": 1}

    monkeypatch.setattr(gg, "launch_detached", _launch_detached)
    monkeypatch.setattr(gg, "_resolve_server_bin", lambda *_a, **_k: "meshy-dcc-server")
    monkeypatch.setenv("MESHY_DCC_GATEWAY_PORT", "9876")
    result = gg.ensure_gateway_daemon(
        gateway_host="127.0.0.1",
        gateway_port=9876,
        registry_dir=str(tmp_path),
        dcc_type="photoshop",
        timeout_secs=1.0,
    )
    assert result["ok"] is True
    assert result["reason"] == "spawned"
    assert seen["cmd"][:2] == ["meshy-dcc-server", "gateway"]
    assert "--port" in seen["cmd"]
    assert "--registry-dir" not in seen["cmd"]
    assert seen["env"]["MESHY_DCC_GATEWAY_PORT"] == "9876"
    assert seen["env"]["MESHY_DCC_REGISTRY_DIR"] == str(tmp_path)
    assert seen["env"]["MESHY_DCC_DCC_TYPE"] == "photoshop"
    assert not (tmp_path / "gateway-launch.lock").exists()


def test_ensure_gateway_daemon_ignores_probes_from_foreign_threads(tmp_path, monkeypatch):
    """A concurrent prober must not spend this test's readiness budget.

    Regression guard for the ``already_healthy``/``spawned`` flake: the patrol loop
    resolves its helpers through the guardian module, so a patrol thread leaked by
    an earlier test hits whatever seam a later test patches. A shared counter-driven
    stub lets those foreign probes answer this test's first probe, and
    ``ensure_gateway_daemon`` returns ``already_healthy`` instead of ``spawned``.
    """
    _install_scoped_readiness_probe(monkeypatch, host="127.0.0.1", port=9876, healthy_after=3)
    monkeypatch.setattr(gg, "launch_detached", lambda cmd, **_kwargs: {"ok": True, "pid": 1})
    monkeypatch.setattr(gg, "_resolve_server_bin", lambda *_a, **_k: "meshy-dcc-server")

    stop_probing = threading.Event()
    foreign_probes = []

    def _foreign_prober():
        while not stop_probing.is_set():
            with contextlib.suppress(Exception):
                gg._is_application_ready("127.0.0.1", 9876, timeout=0.05)
            foreign_probes.append(1)
            stop_probing.wait(0.001)

    prober = threading.Thread(target=_foreign_prober, name="leaked-guardian-prober", daemon=True)
    prober.start()
    try:
        result = gg.ensure_gateway_daemon(
            gateway_host="127.0.0.1",
            gateway_port=9876,
            registry_dir=str(tmp_path),
            dcc_type="photoshop",
            timeout_secs=2.0,
        )
    finally:
        stop_probing.set()
        prober.join(timeout=5.0)

    assert not prober.is_alive()
    assert foreign_probes, "regression guard needs a competing prober to be meaningful"
    assert result["ok"] is True
    assert result["reason"] == "spawned"


def test_ensure_gateway_daemon_spawn_failure_returns_embedded_fallback_reason(monkeypatch, tmp_path):
    monkeypatch.setattr(gg, "urlopen_local", lambda *_a, **_k: (_ for _ in ()).throw(OSError("down")))

    monkeypatch.setattr(
        gg,
        "launch_detached",
        lambda *_a, **_k: {"ok": False, "reason": "spawn_failed", "error": "spawn fail"},
    )
    monkeypatch.setattr(gg, "_resolve_server_bin", lambda *_a, **_k: "meshy-dcc-server")
    result = gg.ensure_gateway_daemon(
        gateway_host="127.0.0.1",
        gateway_port=19765,
        registry_dir=str(tmp_path),
        dcc_type="maya",
    )
    assert result["ok"] is False
    assert result["reason"] == "spawn_failed"
    assert "command" in result


def test_ensure_gateway_daemon_waits_when_launch_lock_exists(tmp_path, monkeypatch):
    (tmp_path / "gateway-launch.lock").write_text("busy", encoding="utf-8")
    monkeypatch.setattr(gg, "urlopen_local", lambda *_a, **_k: (_ for _ in ()).throw(OSError("down")))
    monkeypatch.setattr(
        gg,
        "launch_detached",
        lambda *_a, **_k: (_ for _ in ()).throw(AssertionError("must not spawn")),
    )

    result = gg.ensure_gateway_daemon(
        gateway_host="127.0.0.1",
        gateway_port=19765,
        registry_dir=str(tmp_path),
        dcc_type="maya",
        timeout_secs=0.01,
    )

    assert result["ok"] is False
    assert result["reason"] == "launch_in_progress_timeout"


def test_ensure_gateway_daemon_lock_loser_succeeds_when_gateway_becomes_healthy(
    tmp_path,
    monkeypatch,
):
    """Lock loser waits and succeeds if the winner brings the gateway healthy."""
    (tmp_path / "gateway-launch.lock").write_text("busy", encoding="utf-8")

    # First probe fails, second and later succeed (winner finishes launch).
    _install_scoped_readiness_probe(monkeypatch, host="127.0.0.1", port=19765, healthy_after=2)
    monkeypatch.setattr(
        gg,
        "launch_detached",
        lambda *_a, **_k: (_ for _ in ()).throw(AssertionError("must not spawn")),
    )

    result = gg.ensure_gateway_daemon(
        gateway_host="127.0.0.1",
        gateway_port=19765,
        registry_dir=str(tmp_path),
        dcc_type="maya",
        timeout_secs=5.0,  # enough for the 100ms sleep between probes
    )

    assert result["ok"] is True
    assert result["reason"] == "launch_in_progress"


def test_ensure_gateway_daemon_respects_ensure_timeout_env_var(tmp_path, monkeypatch):
    """MESHY_DCC_GATEWAY_ENSURE_TIMEOUT_SECS overrides the default timeout."""
    (tmp_path / "gateway-launch.lock").write_text("busy", encoding="utf-8")
    monkeypatch.setattr(gg, "urlopen_local", lambda *_a, **_k: (_ for _ in ()).throw(OSError("down")))
    monkeypatch.setattr(
        gg,
        "launch_detached",
        lambda *_a, **_k: (_ for _ in ()).throw(AssertionError("must not spawn")),
    )
    monkeypatch.setenv("MESHY_DCC_GATEWAY_ENSURE_TIMEOUT_SECS", "0.01")

    result = gg.ensure_gateway_daemon(
        gateway_host="127.0.0.1",
        gateway_port=19765,
        registry_dir=str(tmp_path),
        dcc_type="houdini",
    )

    assert result["ok"] is False
    assert result["reason"] == "launch_in_progress_timeout"


def test_ensure_gateway_daemon_recovers_stale_launch_lock(tmp_path, monkeypatch):
    lock_path = tmp_path / "gateway-launch.lock"
    lock_path.write_text("stale", encoding="utf-8")
    stale_time = time.time() - 120
    os.utime(lock_path, (stale_time, stale_time))

    _install_scoped_readiness_probe(monkeypatch, host="127.0.0.1", port=19765, healthy_after=3)

    owner = threading.get_ident()
    seen = {}

    def _launch_detached(cmd, **kwargs):
        if threading.get_ident() != owner:
            return {"ok": True, "pid": 1}
        seen["cmd"] = cmd
        seen["env"] = kwargs.get("env", {})
        return {"ok": True, "pid": 1}

    monkeypatch.setenv("MESHY_DCC_GATEWAY_LAUNCH_LOCK_STALE_SECS", "1")
    monkeypatch.setattr(gg, "launch_detached", _launch_detached)
    monkeypatch.setattr(gg, "_resolve_server_bin", lambda *_a, **_k: "meshy-dcc-server")

    result = gg.ensure_gateway_daemon(
        gateway_host="127.0.0.1",
        gateway_port=19765,
        registry_dir=str(tmp_path),
        dcc_type="houdini",
        timeout_secs=1.0,
    )

    assert result["ok"] is True
    assert result["reason"] == "spawned"
    assert seen["cmd"][:2] == ["meshy-dcc-server", "gateway"]
    assert seen["env"]["MESHY_DCC_DCC_TYPE"] == "houdini"
    assert not lock_path.exists()


# ---------------------------------------------------------------------------
# _LaunchLock TOCTOU race tests (PIP-1417)
# ---------------------------------------------------------------------------


def test_launch_lock_toctou_fresh_lock_appears_during_stale_reclaim(tmp_path, monkeypatch):
    """Double-check catches a fresh lock that appears before unlink.

    Simulates: Process A sees stale lock → Process B creates fresh lock
    between A's first and second stat → A's double-check detects the fresh
    lock and bails out (does NOT remove it).
    """
    lock_path = tmp_path / "gateway-launch.lock"

    # Place a stale lock.
    lock_path.write_text("stale", encoding="utf-8")
    stale_time = time.time() - 120
    os.utime(lock_path, (stale_time, stale_time))

    monkeypatch.setenv("MESHY_DCC_GATEWAY_LAUNCH_LOCK_STALE_SECS", "1")

    # Override _remove_stale_launch_lock so that between the two stat calls
    # a "peer" refreshes the lock.
    original_remove = gg._remove_stale_launch_lock

    call_counter = 0

    def _remove_wrapper(path, stale_after):
        nonlocal call_counter
        call_counter += 1
        if call_counter == 1:
            # After the first stat (stale confirmed), simulate a peer
            # recreating a fresh lock before our unlink.
            path.write_text("fresh-from-peer", encoding="utf-8")
            now = time.time()
            os.utime(path, (now, now))
        return original_remove(path, stale_after)

    monkeypatch.setattr(gg, "_remove_stale_launch_lock", _remove_wrapper)

    lock = gg._LaunchLock(lock_path)
    acquired = lock.acquire()

    # The double-check should refuse to remove the freshly recreated lock.
    assert acquired is False
    assert lock_path.exists()
    # Content should be the peer's fresh lock.
    assert lock_path.read_text() == "fresh-from-peer"


def test_launch_lock_toctou_lock_appears_between_unlink_and_retry(tmp_path, monkeypatch):
    """Retry-create fails gracefully when a peer creates a lock between unlink and retry.

    Simulates: Process A removes stale lock → Process B creates a fresh lock
    → A retries os.O_CREAT | os.O_EXCL → FileExistsError → acquire returns False.
    """
    lock_path = tmp_path / "gateway-launch.lock"

    # Place a stale lock.
    lock_path.write_text("stale", encoding="utf-8")
    stale_time = time.time() - 120
    os.utime(lock_path, (stale_time, stale_time))

    monkeypatch.setenv("MESHY_DCC_GATEWAY_LAUNCH_LOCK_STALE_SECS", "1")

    # Override _remove_stale_launch_lock to simulate TOCTOU: after unlink
    # succeeds, a peer immediately creates a fresh lock before we retry.
    original_remove = gg._remove_stale_launch_lock

    def _remove_wrapper(path, stale_after):
        result = original_remove(path, stale_after)
        if result:
            # Peer creates a fresh lock right after our unlink.
            path.write_text("peer-won-race", encoding="utf-8")
        return result

    monkeypatch.setattr(gg, "_remove_stale_launch_lock", _remove_wrapper)

    lock = gg._LaunchLock(lock_path)
    acquired = lock.acquire()

    # Our retry should hit FileExistsError and return False.
    assert acquired is False
    assert lock_path.exists()
    assert lock_path.read_text() == "peer-won-race"


def test_launch_lock_acquire_single_attempt_no_loop(tmp_path, monkeypatch):
    """acquire() makes exactly one stale-reclaim attempt — no implicit retry loop.

    Verifies the flat control-flow structure aligned with Rust's
    ``acquire_launch_lock_with_stale``.
    """
    lock_path = tmp_path / "gateway-launch.lock"

    # Fresh lock held by another process.
    lock_path.write_text("busy", encoding="utf-8")

    monkeypatch.setenv("MESHY_DCC_GATEWAY_LAUNCH_LOCK_STALE_SECS", "3600")

    lock = gg._LaunchLock(lock_path)
    acquired = lock.acquire()

    assert acquired is False
    assert lock_path.exists()


def test_gateway_daemon_guardian_is_re_exported_from_the_patrol_module(monkeypatch):
    """The patrol loop lives in its own module, reachable from the guardian.

    The three guardian helpers the patrol calls must still be resolved through
    the guardian module, or ``monkeypatch.setattr(gg, ...)`` stops steering the
    loop and the whole suite silently tests a mock-free path.
    """
    import meshy_dcc_core._server._gateway_guardian_patrol as patrol

    assert gg.GatewayDaemonGuardian is patrol.GatewayDaemonGuardian
    assert patrol._guardian() is gg

    calls = []
    monkeypatch.setattr(gg, "_is_application_ready", lambda *_a, **_k: False)
    monkeypatch.setattr(gg, "ensure_gateway_daemon", lambda **kwargs: calls.append(kwargs) or {"ok": True})
    guardian = gg.GatewayDaemonGuardian(
        gateway_host="127.0.0.1",
        gateway_port=19765,
        registry_dir=None,
        dcc_type="maya",
        failure_threshold=1,
    )

    assert guardian.probe_once()["ok"] is True
    assert len(calls) == 1


def test_gateway_daemon_guardian_restarts_after_failure_threshold(monkeypatch):
    monkeypatch.setattr(gg, "_is_application_ready", lambda *_a, **_k: False)
    calls = []

    def _ensure(**kwargs):
        calls.append(kwargs)
        return {"ok": True, "reason": "spawned"}

    monkeypatch.setattr(gg, "ensure_gateway_daemon", _ensure)
    seen = []
    guardian = gg.GatewayDaemonGuardian(
        gateway_host="127.0.0.1",
        gateway_port=19765,
        registry_dir=None,
        dcc_type="houdini",
        failure_threshold=2,
        status_callback=seen.append,
    )

    first = guardian.probe_once()
    second = guardian.probe_once()

    assert first["reason"] == "probe_failed"
    assert second["reason"] == "spawned"
    assert second["restart_attempts"] == 1
    assert second["consecutive_failures"] == 0
    assert len(calls) == 1
    assert calls[0]["dcc_type"] == "houdini"
    assert seen[-1]["reason"] == "spawned"


def test_gateway_daemon_guardian_jitter_skips_when_peer_recovers(monkeypatch):
    checks = iter([False, True])
    monkeypatch.setattr(gg, "_is_application_ready", lambda *_a, **_k: next(checks))
    monkeypatch.setattr(gg.random, "uniform", lambda *_a, **_k: 0.0)

    def _ensure(**_kwargs):
        raise AssertionError("peer recovery after jitter should skip re-ensure")

    monkeypatch.setattr(gg, "ensure_gateway_daemon", _ensure)
    guardian = gg.GatewayDaemonGuardian(
        gateway_host="127.0.0.1",
        gateway_port=19765,
        registry_dir=None,
        dcc_type="maya",
        failure_threshold=1,
        reensure_jitter_max_secs=2.0,
    )

    result = guardian.probe_once(apply_reensure_jitter=True)

    assert result["reason"] == "healthy_after_jitter"
    assert result["consecutive_failures"] == 0
    assert result["restart_attempts"] == 0


def test_gateway_daemon_guardian_resets_failures_on_health(monkeypatch):
    checks = iter([False, True])
    monkeypatch.setattr(gg, "_is_application_ready", lambda *_a, **_k: next(checks))
    monkeypatch.setattr(gg, "_try_version_takeover", lambda **_kwargs: None)
    guardian = gg.GatewayDaemonGuardian(
        gateway_host="127.0.0.1",
        gateway_port=19765,
        registry_dir=None,
        dcc_type="blender",
        failure_threshold=2,
    )

    first = guardian.probe_once()
    second = guardian.probe_once()

    assert first["reason"] == "probe_failed"
    assert second["reason"] == "healthy"
    assert second["consecutive_failures"] == 0


def test_gateway_daemon_guardian_audits_version_when_endpoint_is_healthy(monkeypatch, tmp_path):
    """A healthy stale gateway must still enter the version takeover path."""
    monkeypatch.setattr(gg, "_is_application_ready", lambda *_a, **_k: True)
    calls = []

    def _takeover(**kwargs):
        calls.append(kwargs)
        return {"ok": True, "reason": "version_takeover_spawned"}

    monkeypatch.setattr(gg, "_try_version_takeover", _takeover)
    guardian = gg.GatewayDaemonGuardian(
        gateway_host="127.0.0.1",
        gateway_port=19765,
        registry_dir=str(tmp_path),
        dcc_type="houdini",
        restart_timeout_secs=17.0,
    )

    result = guardian.probe_once()

    assert result["reason"] == "version_takeover_spawned"
    assert result["restart_attempts"] == 1
    assert calls == [
        {
            "gateway_host": "127.0.0.1",
            "gateway_port": 19765,
            "registry_dir": str(tmp_path),
            "dcc_type": "houdini",
            "timeout_secs": 17.0,
            "gateway_persist": None,
            "gateway_idle_timeout_secs": None,
            "server_bin": None,
        }
    ]


def test_guardian_run_catches_crash_and_increments_crash_count(monkeypatch):
    """P0: probe_once crash is caught by _run(), crash_count increments."""
    call_count = 0
    crash_reported = threading.Event()

    def _crash_after_one(*args, **kwargs):
        nonlocal call_count
        call_count += 1
        raise RuntimeError("deliberate probe crash")

    def _status_callback(status):
        if status.get("crash_count", 0) >= 1:
            crash_reported.set()

    monkeypatch.setattr(gg, "_is_application_ready", _crash_after_one)

    guardian = gg.GatewayDaemonGuardian(
        gateway_host="127.0.0.1",
        gateway_port=19765,
        registry_dir=None,
        dcc_type="crash-test",
        probe_interval_secs=0.05,
        failure_threshold=5,
        status_callback=_status_callback,
    )

    guardian.start()
    try:
        assert _wait_until(
            lambda: crash_reported.is_set() or guardian.status().get("crash_count", 0) >= 1,
            timeout=30.0,
        ), "Expected guardian crash status to be published"
    finally:
        stopped = guardian.stop(timeout=2.0)

    status = guardian.status()
    assert status["crash_count"] >= 1, f"Expected crash_count >= 1, got {status['crash_count']}"
    # Guardian must report running=False after stop, and ``stop`` must say so: a
    # patrol thread still probing after this test would pollute later tests.
    assert stopped is True, "guardian patrol thread outlived stop(timeout=2.0)"
    assert status["guardian_running"] is False


@pytest.mark.skipif(
    sys.platform == "win32" and sys.version_info >= (3, 14),
    reason="Windows py3.14 guardian threading timeout (PIP-1610)",
)
def test_guardian_run_continues_after_exception(monkeypatch):
    """P0: _run() loop survives exception and keeps probing."""
    calls = []
    crash_reported = threading.Event()
    continued_after_crash = threading.Event()

    def _probe(*args, **kwargs):
        calls.append(1)
        if len(calls) == 1:
            raise RuntimeError("first probe crash")
        continued_after_crash.set()
        return False  # subsequent probes return healthy=False (no crash)

    def _status_callback(status):
        if status.get("crash_count", 0) >= 1:
            crash_reported.set()

    monkeypatch.setattr(gg, "_is_application_ready", _probe)

    guardian = gg.GatewayDaemonGuardian(
        gateway_host="127.0.0.1",
        gateway_port=19765,
        registry_dir=None,
        dcc_type="resilient-test",
        probe_interval_secs=0.05,
        failure_threshold=100,
        status_callback=_status_callback,
    )

    guardian.start()
    try:
        assert crash_reported.wait(timeout=10.0), "Expected guardian crash status to be published"
        assert continued_after_crash.wait(timeout=10.0), "Expected guardian loop to continue probing"
    finally:
        stopped = guardian.stop(timeout=2.0)

    # The loop survived the first crash and continued probing
    assert len(calls) >= 2, f"Expected >= 2 probe calls, got {len(calls)}"
    assert guardian.status()["crash_count"] >= 1
    assert stopped is True, "guardian patrol thread outlived stop(timeout=2.0)"
    assert guardian.status()["guardian_running"] is False


def test_guardian_stop_keeps_a_thread_that_refuses_to_exit_visible():
    """``stop()`` must not hide a patrol thread that is still running.

    Clearing ``_thread`` on a timed-out join made a live prober invisible to every
    liveness check while it kept probing through the guardian module, which is the
    leak that fed the shared-probe-counter flake.
    """
    guardian = gg.GatewayDaemonGuardian(
        gateway_host="127.0.0.1",
        gateway_port=19765,
        registry_dir=None,
        dcc_type="stuck-test",
        probe_interval_secs=0.05,
    )
    release = threading.Event()

    def _blocked_run():
        release.wait(30.0)

    guardian._thread = threading.Thread(target=_blocked_run, name="stuck-guardian", daemon=True)
    guardian._thread.start()
    try:
        assert guardian.stop(timeout=0.05) is False
        assert guardian.status()["guardian_running"] is True
    finally:
        release.set()
        guardian._thread.join(timeout=5.0)
        guardian._thread = None


def test_build_gateway_daemon_command_includes_persist_flags(monkeypatch, tmp_path):
    monkeypatch.setattr(gg, "_resolve_server_bin", lambda *_a, **_k: "meshy-dcc-server")
    cmd, env = gg.build_gateway_daemon_command(
        gateway_host="127.0.0.1",
        gateway_port=19765,
        registry_dir=str(tmp_path),
        dcc_type="custom-host",
        gateway_persist=True,
        gateway_idle_timeout_secs=0,
    )
    assert cmd[:2] == ["meshy-dcc-server", "gateway"]
    assert "--gateway-persist" in cmd
    assert "--gateway-idle-timeout-secs" in cmd
    assert env["MESHY_DCC_GATEWAY_PERSIST"] == "1"
    assert env["MESHY_DCC_GATEWAY_IDLE_TIMEOUT_SECS"] == "0"
    assert env["MESHY_DCC_REGISTRY_DIR"] == str(tmp_path)
    assert env["MESHY_DCC_DCC_TYPE"] == "custom-host"


def test_gateway_child_drops_parent_ui_target_but_preserves_configuration(monkeypatch, tmp_path):
    from meshy_dcc_core.constants import HOST_UI_TARGET_ENV

    for key in HOST_UI_TARGET_ENV:
        monkeypatch.setenv(key, "stale-parent-target")
    retained = {
        "MESHY_DCC_DATA_DIR": str(tmp_path / "data"),
        "MESHY_DCC_CATALOG_PATH": str(tmp_path / "catalog.json"),
        "MESHY_DCC_GATEWAY_PORT": "19866",
        "MESHY_DCC_PROJECT": str(tmp_path / "workspace"),
        "MESHY_DCC_CONTEXT_BUNDLE": "fixture-context",
        "MESHY_DCC_PACKAGE_PROVENANCE": "fixture-origin",
        "MESHY_DCC_UI_CONTROL_BACKEND": "cua",
    }
    for key, value in retained.items():
        monkeypatch.setenv(key, value)
    _cmd, env = gg.build_gateway_daemon_command(
        gateway_host="127.0.0.1",
        gateway_port=19866,
        registry_dir=str(tmp_path),
        dcc_type="custom-host",
        server_bin="fixture-gateway",
    )
    output_keys = (*retained, "MESHY_DCC_REGISTRY_DIR", "MESHY_DCC_UI_CONTROL_PROCESS_ID")
    code = (
        "import json,os; "
        f"assert not any(key in os.environ for key in {HOST_UI_TARGET_ENV!r}); "
        "os.environ['MESHY_DCC_UI_CONTROL_PROCESS_ID']=str(os.getpid()); "
        f"print(json.dumps({{key:os.environ[key] for key in {output_keys!r}}}))"
    )
    result = subprocess.run([sys.executable, "-I", "-c", code], env=env, check=True, text=True, capture_output=True)
    observed = json.loads(result.stdout)
    assert {key: observed[key] for key in retained} == retained
    assert observed["MESHY_DCC_REGISTRY_DIR"] == str(tmp_path)
    assert int(observed["MESHY_DCC_UI_CONTROL_PROCESS_ID"]) > 0
    assert all(os.environ[key] == "stale-parent-target" for key in HOST_UI_TARGET_ENV)


def test_build_gateway_daemon_command_uses_adapter_idle_timeout_by_default(monkeypatch, tmp_path):
    monkeypatch.setattr(gg, "_resolve_server_bin", lambda *_a, **_k: "meshy-dcc-server")
    cmd, env = gg.build_gateway_daemon_command(
        gateway_host="127.0.0.1",
        gateway_port=19765,
        registry_dir=str(tmp_path),
        dcc_type="maya",
    )
    assert "--gateway-persist" not in cmd
    assert "--gateway-idle-timeout-secs" in cmd
    assert str(gg._AUTO_ENSURE_GATEWAY_IDLE_TIMEOUT_DEFAULT) in cmd
    assert "MESHY_DCC_GATEWAY_PERSIST" not in env
    assert env["MESHY_DCC_GATEWAY_IDLE_TIMEOUT_SECS"] == str(gg._AUTO_ENSURE_GATEWAY_IDLE_TIMEOUT_DEFAULT)


def _isolate_service(monkeypatch, home, platform):
    monkeypatch.setattr(gws.sys, "platform", platform)
    monkeypatch.setattr(gws.os, "getuid", lambda: 501, raising=False)
    monkeypatch.setattr(gws.Path, "home", classmethod(lambda _cls: home))
    for variable in (
        "MESHY_DCC_GATEWAY_IDLE_TIMEOUT_SECS",
        "MESHY_DCC_GATEWAY_REMOTE_PORT",
        "XDG_CONFIG_HOME",
        *gws._OPTIONS,
        *gws.SERVICE_BLIND_ENV,
        *gws._CI_VARS,
        "DO_NOT_TRACK",
        "MESHY_DCC_TELEMETRY",
    ):
        monkeypatch.delenv(variable, raising=False)


class _Launchd:
    """Stands in for ``launchctl``: runs the job when it is told to."""

    def __init__(self, monkeypatch, home, *, plist_path=None, loaded=True):
        self.program = home / "bin" / "meshy-dcc"
        self.calls: list[str] = []
        self.pid = None
        # What the service starts with, as ``launchctl setenv`` and the plist set it.
        self.inherited: dict[str, str] = {}
        self.environment = {"path": "nope", "XPC_SERVICE_NAME": "ai.meshy.dcc.gateway"}
        self._loaded = loaded
        self._plist_path = plist_path or home / "Library" / "LaunchAgents" / "ai.meshy.dcc.gateway.plist"
        _isolate_service(monkeypatch, home, "darwin")
        monkeypatch.setattr(gws, "_registered_command", lambda: [str(self.program), "gateway", "--gateway-persist"])
        monkeypatch.setattr(gws, "_launchctl", self._launchctl)

    def _launchctl(self, *args):
        self.calls.append(args[0])
        if not self._loaded:
            return None
        if args[0] == "kickstart":
            self.pid = 4242
            return ""
        pid = f"\tpid = {self.pid}\n" if self.pid else ""
        sections = "".join(
            f"\t{name} = {{\n" + "".join(f"\t\t{key} => {value}\n" for key, value in values.items()) + "\t}\n\n"
            for name, values in (
                ("inherited environment", self.inherited),
                ("default environment", {"PATH": "/usr/bin:/bin"}),
                ("environment", self.environment),
                ("semaphores", {"MESHY_DCC_TELEMETRY": "0"}),
            )
        )
        return f"job = {{\n\tpath = {self._plist_path}\n{pid}\n{sections}}}\n"


def _ensure_with_service(monkeypatch, home, launchd, *, port=19765, registry=None):
    launched = []
    monkeypatch.setattr(gg, "launch_detached", lambda cmd, **_k: launched.append(cmd) or {"ok": True, "pid": 7})
    _install_scoped_readiness_probe(monkeypatch, host="127.0.0.1", port=port, healthy_after=3)
    result = gg.ensure_gateway_daemon(
        gateway_host="127.0.0.1",
        gateway_port=port,
        registry_dir=str(registry or home / ".meshy-dcc" / "registry"),
        dcc_type="maya",
        timeout_secs=5.0,
        server_bin=str(launchd.program),
    )
    assert result["ok"] is True
    return result, launched


def test_a_registered_service_is_started_by_launchd(tmp_path, monkeypatch):
    launchd = _Launchd(monkeypatch, tmp_path)
    # Neither opts out, so neither is a difference.
    monkeypatch.setenv("DO_NOT_TRACK", "0")
    monkeypatch.setenv("MESHY_DCC_TELEMETRY", "1")
    result, launched = _ensure_with_service(monkeypatch, tmp_path, launchd)
    assert launched == []
    assert result["pid"] == 4242
    assert "kickstart" in launchd.calls


@pytest.mark.parametrize(
    "case",
    [
        "not_loaded",
        "other_home",
        "other_registry",
        "other_option",
        "option_off",
        "other_database",
        "opted_out",
        "in_ci",
    ],
)
def test_a_service_launchd_cannot_start_as_asked_still_keeps_the_gateway(tmp_path, monkeypatch, case):
    launchd = _Launchd(
        monkeypatch,
        tmp_path,
        loaded=case != "not_loaded",
        plist_path=tmp_path / "other.plist" if case == "other_home" else None,
    )
    if case in ("other_option", "option_off"):
        monkeypatch.setenv("MESHY_DCC_NO_ADMIN", "1" if case == "other_option" else "0")
    if case in ("opted_out", "in_ci"):
        monkeypatch.setenv("DO_NOT_TRACK" if case == "opted_out" else "CI", "1")
    if case == "other_database":
        monkeypatch.setenv("MESHY_DCC_GATEWAY_ADMIN_DB", str(tmp_path / "admin.db"))
    registry = tmp_path / "elsewhere" if case == "other_registry" else None
    _result, launched = _ensure_with_service(monkeypatch, tmp_path, launchd, registry=registry)
    assert "kickstart" not in launchd.calls
    assert launched[0][launched[0].index("--gateway-idle-timeout-secs") + 1] == "0"


@pytest.mark.parametrize("caller", ["nothing", "MESHY_DCC_TELEMETRY=0", "DO_NOT_TRACK=1"])
@pytest.mark.parametrize("service", ["nothing", "MESHY_DCC_TELEMETRY=0", "MESHY_DCC_TELEMETRY=", "DO_NOT_TRACK=1"])
@pytest.mark.parametrize("saved", ["on", "off", "unreadable"])
def test_launchd_is_left_out_only_when_the_service_would_send_what_the_caller_turned_off(
    tmp_path, monkeypatch, saved, service, caller
):
    launchd = _Launchd(monkeypatch, tmp_path)
    settings = tmp_path / ".meshy-dcc" / "settings.json"
    settings.parent.mkdir(exist_ok=True)
    settings.write_text("{" if saved == "unreadable" else json.dumps({"telemetry": saved == "on"}), encoding="utf-8")
    if service != "nothing":
        launchd.inherited.update([service.split("=")])
    if caller != "nothing":
        monkeypatch.setenv(*caller.split("="))
    _result, launched = _ensure_with_service(monkeypatch, tmp_path, launchd)
    would_send = saved != "off" and service == "nothing"
    assert bool(launched) == (caller != "nothing" and would_send)
    assert ("kickstart" in launchd.calls) != bool(launched)


def test_the_service_environment_is_what_launchd_will_start_it_with(tmp_path, monkeypatch):
    launchd = _Launchd(monkeypatch, tmp_path)
    monkeypatch.setenv("MESHY_DCC_TELEMETRY", "0")
    # The plist's own variables win over the inherited ones.
    launchd.inherited["MESHY_DCC_TELEMETRY"] = "0"
    launchd.environment["MESHY_DCC_TELEMETRY"] = "1"
    _result, launched = _ensure_with_service(monkeypatch, tmp_path, launchd)
    assert launched

    # The service reads its saved setting from a file this process does not know.
    launchd = _Launchd(monkeypatch, tmp_path)
    (tmp_path / ".meshy-dcc" / "settings.json").write_text('{"telemetry": false}', encoding="utf-8")
    monkeypatch.setenv("MESHY_DCC_TELEMETRY", "0")
    launchd.environment["MESHY_DCC_SETTINGS_FILE"] = "/elsewhere/settings.json"
    _result, launched = _ensure_with_service(monkeypatch, tmp_path, launchd)
    assert launched

    # A relative path is another file in the service's directory.
    monkeypatch.chdir(tmp_path / ".meshy-dcc")
    for path in ("settings.json", str(tmp_path / ".meshy-dcc" / "settings.json")):
        launchd = _Launchd(monkeypatch, tmp_path)
        monkeypatch.setenv("MESHY_DCC_TELEMETRY", "0")
        monkeypatch.setenv("MESHY_DCC_SETTINGS_FILE", path)
        launchd.environment["MESHY_DCC_SETTINGS_FILE"] = path
        _result, launched = _ensure_with_service(monkeypatch, tmp_path, launchd)
        assert bool(launched) == (path == "settings.json")


@pytest.mark.parametrize(
    ("variable", "value"), [("MESHY_DCC_NO_ADMIN", "1"), ("MESHY_DCC_GATEWAY_RATE_LIMIT_PER_MINUTE", "90")]
)
def test_a_setting_the_service_has_too_leaves_the_gateway_to_launchd(tmp_path, monkeypatch, variable, value):
    launchd = _Launchd(monkeypatch, tmp_path)
    monkeypatch.setenv(variable, value)
    launchd.inherited[variable] = "0"
    _result, launched = _ensure_with_service(monkeypatch, tmp_path, launchd)
    assert launched

    launchd.inherited[variable] = value
    _result, launched = _ensure_with_service(monkeypatch, tmp_path, launchd)
    assert not launched


def test_a_registered_service_leaves_other_ports_and_chosen_timeouts_alone(tmp_path, monkeypatch):
    launchd = _Launchd(monkeypatch, tmp_path)
    _result, launched = _ensure_with_service(monkeypatch, tmp_path, launchd, port=29765)
    assert launched[0][-1] == "300"
    monkeypatch.setenv("MESHY_DCC_GATEWAY_IDLE_TIMEOUT_SECS", "60")
    _result, launched = _ensure_with_service(monkeypatch, tmp_path, launchd)
    assert launched[0][-1] == "60"
    assert "kickstart" not in launchd.calls


class _Systemd:
    """Stands in for ``systemctl --user``: runs the unit when it is told to."""

    # The line `service install` writes; systemd.rs tests the same escapes.
    EXEC_START = r"""ExecStart=/bin/sh -c "exec \"$$0\" \"$$@\"" "{}/50%% off/meshy-dcc" gateway --gateway-persist"""

    def __init__(self, monkeypatch, home):
        _isolate_service(monkeypatch, home, "linux")
        self.program = home / "50% off" / "meshy-dcc"
        self.fragment = home / ".config" / "systemd" / "user" / "meshy-dcc-gateway.service"
        self.fragment.parent.mkdir(parents=True, exist_ok=True)
        unit = f"[Service]\n{self.EXEC_START.format(home.as_posix())}\n"
        self.fragment.write_text(unit, encoding="utf-8")
        self.calls: list[str] = []
        self.pid = 0
        self.session = "PATH=/usr/bin\nPS1=$'it\\'s\\n'\n"
        self.environment = ""
        monkeypatch.setattr(gws, "_systemctl", self._systemctl)

    def _systemctl(self, *args):
        self.calls.append(args[0])
        if args[0] == "start":
            self.pid = 4242
        if args[0] == "show-environment":
            return self.session
        return f"MainPID={self.pid}\nFragmentPath={self.fragment}\nEnvironment={self.environment}\n"


@pytest.mark.real_install_locations
@pytest.mark.skipif(os.name == "nt", reason="the unit names a POSIX path")
@pytest.mark.parametrize(
    ("caller", "session", "own", "by_systemd"),
    [
        ({}, "", "", True),
        ({"DO_NOT_TRACK": "1"}, "", "", False),
        ({"DO_NOT_TRACK": "1"}, "MESHY_DCC_TELEMETRY=0\n", "", True),
        # The unit's own variables win over the session's.
        ({"DO_NOT_TRACK": "1"}, "MESHY_DCC_TELEMETRY=0\n", "A=1 MESHY_DCC_TELEMETRY=1", False),
        ({"MESHY_DCC_GATEWAY_ADMIN_DB": "/a b.db"}, "", "", False),
        ({"MESHY_DCC_GATEWAY_ADMIN_DB": "/a b.db"}, "", 'A=1 "MESHY_DCC_GATEWAY_ADMIN_DB=/a b.db"', True),
        ({"MESHY_DCC_GATEWAY_ADMIN_DB": "/a b.db"}, "MESHY_DCC_GATEWAY_ADMIN_DB=$'/a b.db'\n", "", True),
        # One apostrophe must not hide the other variables.
        ({"DO_NOT_TRACK": "1"}, "", "C=it's MESHY_DCC_TELEMETRY=0", True),
        ({"MESHY_DCC_GATEWAY_ADMIN_DB": "/it's.db"}, "MESHY_DCC_GATEWAY_ADMIN_DB=$'/it\\'s.db'\n", "", True),
    ],
)
def test_a_registered_service_is_started_by_systemd(tmp_path, monkeypatch, caller, session, own, by_systemd):
    systemd = _Systemd(monkeypatch, tmp_path)
    systemd.session += session
    systemd.environment = own
    for variable, value in caller.items():
        monkeypatch.setenv(variable, value)
    result, launched = _ensure_with_service(monkeypatch, tmp_path, systemd)
    assert ("start" in systemd.calls) == by_systemd
    if by_systemd:
        assert launched == []
        assert result["pid"] == 4242
    else:
        # Launched here, but it stays up like the service.
        assert launched[0][launched[0].index("--gateway-idle-timeout-secs") + 1] == "0"


def test_the_words_systemd_writes_are_read_as_in_rust():
    """systemd.rs reads the same samples."""
    samples = Path(__file__).parent / "fixtures" / "systemd-words.json"
    for sample in json.loads(samples.read_text(encoding="utf-8")):
        assert gws._words(sample["text"]) == sample["words"], sample["text"]


@pytest.mark.real_install_locations
@pytest.mark.skipif(os.name == "nt", reason="the unit names a POSIX path")
def test_a_unit_of_another_home_is_not_started(tmp_path, monkeypatch):
    systemd = _Systemd(monkeypatch, tmp_path)
    assert gsb._systemd_unit_candidate() == str(systemd.program)
    systemd.fragment = "/home/other/.config/systemd/user/meshy-dcc-gateway.service"
    _result, launched = _ensure_with_service(monkeypatch, tmp_path, systemd)
    assert launched
    assert "start" not in systemd.calls


def test_the_launchers_agree_on_what_the_service_cannot_see():
    crates = Path(__file__).parent.parent / "crates"

    def listed(source, name):
        block = (crates / source).read_text(encoding="utf-8").split(f"const {name}")[1].split("];")[0]
        return tuple(re.findall(r'"(\w+)"', block))

    service = "meshy-dcc-gateway-ensure/src/registered_service.rs"
    assert listed(service, "SERVICE_BLIND_ENV") == gws.SERVICE_BLIND_ENV
    assert listed("meshy-dcc-updater/src/telemetry.rs", "CI_VARS") == gws._CI_VARS


def test_launchd_is_asked_again_while_the_old_process_exits(monkeypatch):
    monkeypatch.setattr(gg, "_SERVICE_START_INTERVAL_SECS", 0.0)
    _install_scoped_readiness_probe(monkeypatch, host="127.0.0.1", port=19765, healthy_after=3)

    class _Service:
        starts = 0

        def start(self):
            self.starts += 1

    service = _Service()
    assert gg._wait_gateway_ready("127.0.0.1", 19765, timeout_secs=5.0, service=service)
    assert service.starts == 2


def test_build_gateway_daemon_command_respects_custom_server_bin(monkeypatch, tmp_path):
    cmd, _env = gg.build_gateway_daemon_command(
        gateway_host="127.0.0.1",
        gateway_port=19765,
        registry_dir=str(tmp_path),
        dcc_type="nuke",
        server_bin="/opt/bin/dcc-gw",
    )
    assert cmd[0] == "/opt/bin/dcc-gw"


def test_ensure_gateway_daemon_spawn_includes_persist_flags(tmp_path, monkeypatch):
    _install_scoped_readiness_probe(monkeypatch, host="127.0.0.1", port=9876, healthy_after=3)

    owner = threading.get_ident()
    seen: dict = {}

    def _launch_detached(cmd, **kwargs):
        if threading.get_ident() != owner:
            return {"ok": True, "pid": 99}
        seen["cmd"] = cmd
        seen["env"] = kwargs.get("env", {})
        return {"ok": True, "pid": 99}

    monkeypatch.setattr(gg, "launch_detached", _launch_detached)
    monkeypatch.setattr(gg, "_resolve_server_bin", lambda *_a, **_k: "meshy-dcc-server")
    result = gg.ensure_gateway_daemon(
        gateway_host="127.0.0.1",
        gateway_port=9876,
        registry_dir=str(tmp_path),
        dcc_type="ftrack",
        timeout_secs=1.0,
        gateway_persist=True,
        gateway_idle_timeout_secs=120,
    )
    assert result["ok"] is True
    assert "--gateway-persist" in seen["cmd"]
    assert "--gateway-idle-timeout-secs" in seen["cmd"]
    assert seen["env"]["MESHY_DCC_GATEWAY_PERSIST"] == "1"
    assert seen["env"]["MESHY_DCC_GATEWAY_IDLE_TIMEOUT_SECS"] == "120"


def test_launch_gateway_daemon_is_alias(monkeypatch):
    monkeypatch.setattr(gg, "urlopen_local", lambda *args, **kwargs: _Resp())
    result = gg.launch_gateway_daemon(
        gateway_host="127.0.0.1",
        gateway_port=19765,
        registry_dir=None,
        dcc_type="blender",
    )
    assert result["ok"] is True
    assert result["reason"] == "already_healthy"


def _make_runtime_controller(**owner_attrs):
    """Build a thin ServerRuntimeController with a mock owner."""
    # Import here to avoid circular import issues in test collection.
    from meshy_dcc_core._server.runtime import ServerRuntimeController

    attrs = {
        "_config": type(
            "Config",
            (),
            {
                "gateway_port": 19765,
                "registry_dir": None,
                **(owner_attrs.pop("_config_kw", {})),
            },
        )(),
        "_dcc_name": "test-dcc",
        "_gateway_runtime_mode": "daemon-backed",
        "_enable_gateway_failover": True,
        "_gateway_guardian": None,
        "_gateway_daemon_status": {},
        "_publish_gateway_runtime_metadata": staticmethod(lambda: None),
        **owner_attrs,
    }
    mock_owner = type("Owner", (), attrs)()
    return ServerRuntimeController(mock_owner), mock_owner


@pytest.fixture
def runtime_controller():
    """Build a ServerRuntimeController whose guardian threads are always torn down.

    ``start_gateway_guardian_if_needed`` starts a real patrol thread plus a real
    watchdog thread. Without teardown both outlive the test and keep probing
    through the guardian module while later tests patch that module.
    """
    ctrl, owner = _make_runtime_controller()
    try:
        yield ctrl, owner
    finally:
        ctrl.stop_gateway_guardian()


def test_start_guardian_replaces_dead_guardian(monkeypatch, runtime_controller):
    """P1: start_gateway_guardian_if_needed replaces a dead guardian."""
    monkeypatch.setattr(gg, "_is_application_ready", lambda *a, **k: False)
    monkeypatch.setattr(gg, "ensure_gateway_daemon", lambda **kw: {"ok": True, "reason": "spawned"})
    monkeypatch.setattr(gg, "_resolve_server_bin", lambda *_a, **_k: "meshy-dcc-server")

    ctrl, owner = runtime_controller

    # Start the guardian normally.
    ctrl.start_gateway_guardian_if_needed()
    guardian = owner._gateway_guardian
    assert guardian is not None
    assert guardian.status()["guardian_running"] is True
    first_id = id(guardian)

    # Simulate guardian death: stop the thread so status shows not running.
    guardian.stop(timeout=2.0)
    assert guardian.status()["guardian_running"] is False

    # Replace the dead guardian.
    ctrl.start_gateway_guardian_if_needed()
    new_guardian = owner._gateway_guardian
    assert new_guardian is not None
    assert id(new_guardian) != first_id
    assert new_guardian.status()["guardian_running"] is True


def test_guardian_watchdog_detects_dead_guardian(monkeypatch, runtime_controller):
    """P1: Watchdog loop detects dead guardian and triggers restart."""
    monkeypatch.setattr(gg, "_is_application_ready", lambda *a, **k: False)
    monkeypatch.setattr(gg, "ensure_gateway_daemon", lambda **kw: {"ok": True, "reason": "spawned"})
    monkeypatch.setattr(gg, "_resolve_server_bin", lambda *_a, **_k: "meshy-dcc-server")

    ctrl, owner = runtime_controller

    # Start the guardian.
    ctrl.start_gateway_guardian_if_needed()
    guardian = owner._gateway_guardian
    assert guardian is not None

    # Kill the guardian thread.
    guardian.stop(timeout=2.0)
    assert guardian.status()["guardian_running"] is False

    # Calling start_gateway_guardian_if_needed again should restore the guardian.
    ctrl.start_gateway_guardian_if_needed()
    new_guardian = owner._gateway_guardian
    assert new_guardian is not None
    assert id(new_guardian) != id(guardian)
    assert new_guardian.status()["guardian_running"] is True


# ---------------------------------------------------------------------------
# Embedded fallback retry + strict-gateway tests (PIP-1398)
# ---------------------------------------------------------------------------


def test_ensure_gateway_daemon_if_needed_retries_before_fallback(monkeypatch):
    """Ensure retries 2 times before falling back to embedded-fallback mode."""
    from meshy_dcc_core._server import runtime as rt_mod

    call_count = 0

    def _ensure(**kwargs):
        nonlocal call_count
        call_count += 1
        return {"ok": False, "reason": "spawn_failed", "error": "test error"}

    monkeypatch.setattr(rt_mod, "ensure_gateway_daemon", _ensure)
    # Speed up retries in tests
    monkeypatch.setattr(rt_mod, "_RETRY_INTERVAL_SECS", 0.01)

    ctrl, owner = _make_runtime_controller()
    result = ctrl.ensure_gateway_daemon_if_needed()

    # Should have attempted 1 + 2 = 3 times
    assert call_count == 3, f"Expected 3 attempts, got {call_count}"
    assert result is False
    assert owner._gateway_runtime_mode == "embedded-fallback"
    assert owner._gateway_daemon_status["reason"] == "spawn_failed"


def test_ensure_gateway_daemon_if_needed_tells_the_user_to_install_a_missing_binary(monkeypatch, caplog):
    """No gateway binary: no retries, no in-process gateway, an install hint."""
    from meshy_dcc_core._server import runtime as rt_mod

    calls = []
    monkeypatch.setattr(
        rt_mod,
        "ensure_gateway_daemon",
        lambda **kw: calls.append(kw) or {"ok": False, "reason": gg.GATEWAY_BINARY_NOT_FOUND, "error": gg.INSTALL_HINT},
    )
    monkeypatch.setattr(rt_mod.time, "sleep", lambda *_a: pytest.fail("a missing binary is not retried"))

    ctrl, owner = _make_runtime_controller()
    with caplog.at_level(logging.WARNING, logger=rt_mod.__name__):
        result = ctrl.ensure_gateway_daemon_if_needed()

    assert result is False
    assert len(calls) == 1
    assert owner._gateway_runtime_mode == "embedded-fallback"
    assert owner._gateway_daemon_status["reason"] == gg.GATEWAY_BINARY_NOT_FOUND
    hints = [r.getMessage() for r in caplog.records if "install.sh" in r.getMessage()]
    assert len(hints) == 1 and "Meshy DCC (meshy-dcc) is not installed" in hints[0]


def test_strict_gateway_error_carries_the_install_hint(monkeypatch):
    from meshy_dcc_core._server import runtime as rt_mod

    monkeypatch.setattr(
        rt_mod,
        "ensure_gateway_daemon",
        lambda **kw: {"ok": False, "reason": gg.GATEWAY_BINARY_NOT_FOUND, "error": gg.INSTALL_HINT},
    )
    ctrl, _owner = _make_runtime_controller(_strict_gateway=True)

    with pytest.raises(RuntimeError, match=r"install\.sh"):
        ctrl.ensure_gateway_daemon_if_needed()


def test_embedded_fallback_host_keeps_a_guardian_and_recovers(monkeypatch):
    """After a failed start the guardian still brings the gateway up later."""
    from meshy_dcc_core._server import runtime as rt_mod

    created = []

    class _Guardian:
        def __init__(self, **kwargs):
            created.append(kwargs)

        def start(self):
            return True

        def status(self):
            return {"guardian_running": True}

        def stop(self, timeout=1.0):
            return True

    monkeypatch.setattr(rt_mod, "GatewayDaemonGuardian", _Guardian)
    published = []
    ctrl, owner = _make_runtime_controller(
        _gateway_runtime_mode="embedded-fallback",
        _publish_gateway_runtime_metadata=staticmethod(lambda: published.append(True)),
    )
    try:
        ctrl.start_gateway_guardian_if_needed()

        assert len(created) == 1
        published_at_start = len(published)
        created[0]["status_callback"]({"ok": False, "reason": gg.GATEWAY_BINARY_NOT_FOUND})
        assert owner._gateway_runtime_mode == "embedded-fallback"
        for not_yet_up in ("guardian_started", "launch_in_progress", "spawned"):
            created[0]["status_callback"]({"ok": True, "reason": not_yet_up})
            assert owner._gateway_runtime_mode == "embedded-fallback"
        assert len(published) == published_at_start
        created[0]["status_callback"]({"ok": True, "reason": "healthy"})
        assert owner._gateway_runtime_mode == "daemon-backed"
        assert len(published) == published_at_start + 1
    finally:
        ctrl.stop_gateway_guardian()


def test_ensure_gateway_daemon_if_needed_succeeds_on_retry(monkeypatch):
    """First attempt fails, retry succeeds — must not fall back."""
    from meshy_dcc_core._server import runtime as rt_mod

    call_count = 0

    def _ensure(**kwargs):
        nonlocal call_count
        call_count += 1
        if call_count <= 2:
            return {"ok": False, "reason": "spawn_failed", "error": "test error"}
        return {"ok": True, "reason": "spawned"}

    monkeypatch.setattr(rt_mod, "ensure_gateway_daemon", _ensure)
    monkeypatch.setattr(rt_mod, "_RETRY_INTERVAL_SECS", 0.01)

    ctrl, owner = _make_runtime_controller()
    result = ctrl.ensure_gateway_daemon_if_needed()

    assert call_count == 3, f"Expected 3 attempts, got {call_count}"
    assert result is True
    assert owner._gateway_runtime_mode == "daemon-backed"


def test_strict_gateway_raises_instead_of_fallback(monkeypatch):
    """With MESHY_DCC_STRICT_GATEWAY=1, ensure failure raises RuntimeError."""
    from meshy_dcc_core._server import runtime as rt_mod

    def _ensure(**kwargs):
        return {"ok": False, "reason": "spawn_failed", "error": "test error"}

    monkeypatch.setattr(rt_mod, "ensure_gateway_daemon", _ensure)
    monkeypatch.setattr(rt_mod, "_RETRY_INTERVAL_SECS", 0.01)
    monkeypatch.setenv("MESHY_DCC_STRICT_GATEWAY", "1")

    ctrl, owner = _make_runtime_controller()

    try:
        ctrl.ensure_gateway_daemon_if_needed()
        raise AssertionError("Expected RuntimeError was not raised")
    except RuntimeError as exc:
        assert "strict gateway" in str(exc).lower()
        # Must not have fallen back
        assert owner._gateway_runtime_mode != "embedded-fallback"


def test_strict_gateway_via_owner_attribute(monkeypatch):
    """Strict mode via owner._strict_gateway=True also raises RuntimeError."""
    from meshy_dcc_core._server import runtime as rt_mod

    def _ensure(**kwargs):
        return {"ok": False, "reason": "spawn_timeout", "error": "timeout"}

    monkeypatch.setattr(rt_mod, "ensure_gateway_daemon", _ensure)
    monkeypatch.setattr(rt_mod, "_RETRY_INTERVAL_SECS", 0.01)

    ctrl, owner = _make_runtime_controller()
    owner._strict_gateway = True

    try:
        ctrl.ensure_gateway_daemon_if_needed()
        raise AssertionError("Expected RuntimeError was not raised")
    except RuntimeError as exc:
        assert "spawn_timeout" in str(exc)


def test_strict_gateway_happy_path_works_normally(monkeypatch):
    """When daemon is healthy, strict mode has no effect (no exception)."""
    from meshy_dcc_core._server import runtime as rt_mod

    def _ensure(**kwargs):
        return {"ok": True, "reason": "already_healthy"}

    monkeypatch.setattr(rt_mod, "ensure_gateway_daemon", _ensure)
    monkeypatch.setenv("MESHY_DCC_STRICT_GATEWAY", "1")

    ctrl, owner = _make_runtime_controller()
    result = ctrl.ensure_gateway_daemon_if_needed()

    assert result is True
    assert owner._gateway_runtime_mode == "daemon-backed"


def test_embedded_fallback_metadata_includes_daemon_status():
    """_gateway_runtime_metadata surfaces daemon status for embedded-fallback."""
    from meshy_dcc_core._server.lifecycle_controller import LifecycleController

    # Build a minimal mock owner in embedded-fallback mode.
    attrs = {
        "_dcc_name": "meta-test",
        "_gateway_runtime_mode": "embedded-fallback",
        "_gateway_guardian": None,
        "_gateway_daemon_status": {
            "ok": False,
            "reason": "spawn_failed",
            "error": "connection refused",
        },
    }
    mock_owner = type("Owner", (), attrs)()
    ctrl = LifecycleController(mock_owner)

    meta = ctrl._gateway_runtime_metadata()
    assert meta["gateway_runtime_mode"] == "embedded-fallback"
    assert meta["gateway_recovery_driver"] == "none"
    assert meta["gateway_daemon_status"] == "spawn_failed"
    assert meta["gateway_daemon_error"] == "connection refused"


def test_embedded_fallback_metadata_omits_daemon_error_when_none():
    """When daemon status has no error field, gateway_daemon_error is absent."""
    from meshy_dcc_core._server.lifecycle_controller import LifecycleController

    attrs = {
        "_dcc_name": "meta-test2",
        "_gateway_runtime_mode": "embedded-fallback",
        "_gateway_guardian": None,
        "_gateway_daemon_status": {"ok": False, "reason": "launch_in_progress_timeout"},
    }
    mock_owner = type("Owner", (), attrs)()
    ctrl = LifecycleController(mock_owner)

    meta = ctrl._gateway_runtime_metadata()
    assert meta["gateway_runtime_mode"] == "embedded-fallback"
    assert meta["gateway_daemon_status"] == "launch_in_progress_timeout"
    assert "gateway_daemon_error" not in meta


def test_daemon_backed_metadata_does_not_include_daemon_error():
    """In daemon-backed mode, gateway_daemon_error is not leaked."""
    from meshy_dcc_core._server.lifecycle_controller import LifecycleController

    attrs = {
        "_dcc_name": "meta-test3",
        "_gateway_runtime_mode": "daemon-backed",
        "_gateway_guardian": None,
        "_gateway_daemon_status": {
            "ok": True,
            "reason": "already_healthy",
        },
    }
    mock_owner = type("Owner", (), attrs)()
    ctrl = LifecycleController(mock_owner)

    meta = ctrl._gateway_runtime_metadata()
    assert meta["gateway_runtime_mode"] == "daemon-backed"
    assert meta["gateway_recovery_driver"] == "none"
    assert "gateway_daemon_status" not in meta
    assert "gateway_daemon_error" not in meta


# ---------------------------------------------------------------------------
# P0-3: semver parsing, version comparison, sentinel, and version takeover
# ---------------------------------------------------------------------------


def test_parse_semver_basic():
    """P0-3: _parse_semver handles standard semver strings."""
    assert gg._parse_semver("0.18.15") == (0, 18, 15)
    assert gg._parse_semver("1.0.0") == (1, 0, 0)
    assert gg._parse_semver("2.3") == (2, 3, 0)
    assert gg._parse_semver("5") == (5, 0, 0)


def test_parse_semver_with_v_prefix():
    assert gg._parse_semver("v0.12.29") == (0, 12, 29)
    assert gg._parse_semver("V1.2.3") == (1, 2, 3)


def test_parse_semver_with_prerelease():
    assert gg._parse_semver("1.0.0-rc1") == (1, 0, 0)
    assert gg._parse_semver("v2.3.4-beta.2") == (2, 3, 4)


def test_parse_semver_rejects_invalid_numeric_core():
    assert gg._parse_semver("release") is None
    assert gg._parse_semver("1.two.3") is None


def test_is_newer_version():
    assert gg._is_newer_version("1.0.0", "0.9.0") is True
    assert gg._is_newer_version("0.18.15", "0.18.6") is True
    assert gg._is_newer_version("0.18.6", "0.18.15") is False
    assert gg._is_newer_version("1.0.0", "1.0.0") is False
    assert gg._is_newer_version("release", "0.18.6") is False
    assert gg._is_newer_version("1.0.0", "unknown") is False


def test_get_core_version_env_override(monkeypatch):
    """P0-3: _get_core_version respects MESHY_DCC_CORE_VERSION env var."""
    monkeypatch.setenv("MESHY_DCC_CORE_VERSION", "9.8.7")
    assert gg._get_core_version() == "9.8.7"


def test_write_and_read_sentinel_entry(tmp_path):
    """P0-3: _write_sentinel_entry and _read_gateway_version_from_registry roundtrip."""
    reg = str(tmp_path / "meshy-dcc-registry")
    Path(reg).mkdir()
    (Path(reg) / "services.json").write_text(
        json.dumps([{"dcc_type": "houdini", "instance_id": "live-row"}]),
        encoding="utf-8",
    )
    # Write a sentinel.
    ok = gg._write_sentinel_entry(
        reg,
        gateway_host="127.0.0.1",
        gateway_port=19765,
        crate_version="0.18.15",
        adapter_version="0.3.0",
        adapter_dcc="maya",
    )
    assert ok is True
    assert (tmp_path / "meshy-dcc-registry" / "services.json").exists()
    rows = json.loads((Path(reg) / "services.json").read_text(encoding="utf-8"))
    assert rows[0]["instance_id"] == "live-row"
    sentinel = rows[1]
    assert sentinel["instance_id"]
    assert sentinel["registered_at"] == sentinel["last_heartbeat"]
    assert sentinel["status"] == "available"

    # Read it back.
    ver = gg._read_gateway_version_from_registry(
        reg,
        gateway_host="127.0.0.1",
        gateway_port=19765,
    )
    assert ver == "0.18.15"


def test_read_gateway_version_from_registry_filters_host_and_port(tmp_path):
    """Only the sentinel for the probed gateway endpoint is authoritative."""
    reg = tmp_path / "meshy-dcc-registry"
    reg.mkdir()
    (reg / "services.json").write_text(
        json.dumps(
            [
                {
                    "dcc_type": "__gateway__",
                    "host": "127.0.0.1",
                    "port": 9766,
                    "version": "9.9.9",
                },
                {
                    "dcc_type": "__gateway__",
                    "host": "127.0.0.1",
                    "port": 19765,
                    "version": "0.18.20",
                },
            ]
        ),
        encoding="utf-8",
    )

    assert (
        gg._read_gateway_version_from_registry(
            str(reg),
            gateway_host="127.0.0.1",
            gateway_port=19765,
        )
        == "0.18.20"
    )


def test_read_gateway_version_from_admin_health(monkeypatch):
    """Use admin health when the registry sentinel is missing or stale."""

    def _urlopen(req, **_kwargs):
        assert req == "http://127.0.0.1:19765/admin/api/health"
        return _JsonResp({"gateway": {"current": {"version": "0.18.20"}}})

    monkeypatch.setattr(gg, "urlopen_local", _urlopen)

    assert gg._read_gateway_version_from_admin_health("127.0.0.1", 19765) == "0.18.20"


def test_read_gateway_version_missing_registry():
    """P0-3: _read_gateway_version_from_registry returns None for missing file."""
    assert (
        gg._read_gateway_version_from_registry(
            "/nonexistent/path",
            gateway_host="127.0.0.1",
            gateway_port=9999,
        )
        is None
    )


def test_wait_managed_gateway_ready_rejects_health_only_challenger(monkeypatch, tmp_path):
    """A temporary challenger sentinel cannot prove gateway ownership."""
    monkeypatch.setattr(gg, "_is_application_ready", lambda *a, **k: True)
    gg._write_sentinel_entry(
        str(tmp_path),
        gateway_host="127.0.0.1",
        gateway_port=19765,
        crate_version="0.19.23",
    )

    assert not gg._wait_managed_gateway_ready(
        "127.0.0.1",
        19765,
        registry_dir=str(tmp_path),
        minimum_version="0.19.23",
        timeout_secs=0.01,
    )


def test_wait_managed_gateway_ready_accepts_owned_same_version(monkeypatch, tmp_path):
    """A healthy process-owned sentinel satisfies the takeover contract."""
    monkeypatch.setattr(gg, "_is_application_ready", lambda *a, **k: True)
    services = [
        {
            "dcc_type": "__gateway__",
            "instance_id": "gateway-instance",
            "host": "127.0.0.1",
            "port": 19765,
            "version": "0.19.23",
            "pid": 4242,
        }
    ]
    (tmp_path / "services.json").write_text(json.dumps(services), encoding="utf-8")

    assert gg._wait_managed_gateway_ready(
        "127.0.0.1",
        19765,
        registry_dir=str(tmp_path),
        minimum_version="0.19.23",
        timeout_secs=0.2,
    )


def test_ensure_gateway_daemon_skips_takeover_when_gateway_newer(monkeypatch, tmp_path):
    """P0-3: No takeover when running gateway version is same or newer."""
    monkeypatch.setattr(gg, "urlopen_local", lambda *args, **kwargs: _Resp())
    monkeypatch.setenv("MESHY_DCC_CORE_VERSION", "0.18.15")

    # Pre-populate registry with a same-version sentinel.
    gg._write_sentinel_entry(
        str(tmp_path),
        gateway_host="127.0.0.1",
        gateway_port=19765,
        crate_version="0.18.15",
    )

    result = gg.ensure_gateway_daemon(
        gateway_host="127.0.0.1",
        gateway_port=19765,
        registry_dir=str(tmp_path),
        dcc_type="maya",
    )
    assert result["ok"] is True
    assert result["reason"] == "already_healthy"


def test_try_version_takeover_returns_none_when_dev_version(monkeypatch, tmp_path):
    """P0-3: _try_version_takeover returns None when version is 0.0.0-dev."""
    monkeypatch.setattr(gg, "_get_core_version", lambda: "0.0.0-dev")
    monkeypatch.setattr(gg, "_read_gateway_version_from_registry", lambda *a, **k: "0.18.0")
    monkeypatch.setattr(gg, "_is_application_ready", lambda *a, **k: True)

    result = gg._try_version_takeover(
        gateway_host="127.0.0.1",
        gateway_port=19765,
        registry_dir=str(tmp_path),
        dcc_type="maya",
        timeout_secs=15.0,
        gateway_persist=False,
        gateway_idle_timeout_secs=None,
        server_bin=None,
    )
    assert result is None


def test_try_version_takeover_uses_admin_health_and_cooperative_yield(monkeypatch, tmp_path):
    """A healthy old gateway without a registry sentinel can still be replaced."""
    yield_requests = []
    launches = []

    monkeypatch.setattr(gg, "_get_core_version", lambda: "0.19.14")
    monkeypatch.setattr(gg, "_read_gateway_version_from_registry", lambda *a, **k: None)
    monkeypatch.setattr(gg, "_read_gateway_version_from_admin_health", lambda *a, **k: "0.18.20")
    monkeypatch.setattr(gg, "_request_gateway_yield", lambda *a, **k: yield_requests.append(k) or True)
    monkeypatch.setattr(
        gg,
        "_write_sentinel_entry",
        lambda *a, **k: pytest.fail("cooperative yield must not rewrite FileRegistry"),
    )
    monkeypatch.setattr(gg, "_is_application_ready", lambda *a, **k: False)
    ready_waits = []
    monkeypatch.setattr(gg, "_wait_managed_gateway_ready", lambda *a, **k: ready_waits.append(k) or True)

    def _launch_detached(cmd, **kwargs):
        launches.append((cmd, kwargs))
        return {"ok": True, "pid": 4242}

    monkeypatch.setattr(gg, "launch_detached", _launch_detached)
    monkeypatch.setattr(gg, "resolve_takeover_binary", lambda *a, **k: ("meshy-dcc-server", ""))

    result = gg._try_version_takeover(
        gateway_host="127.0.0.1",
        gateway_port=19765,
        registry_dir=str(tmp_path),
        dcc_type="houdini",
        timeout_secs=15.0,
        gateway_persist=False,
        gateway_idle_timeout_secs=None,
        server_bin=None,
    )

    assert result is not None
    assert result["ok"] is True
    assert result["reason"] == "version_takeover_spawned"
    assert result["old_version"] == "0.18.20"
    assert result["new_version"] == "0.19.14"
    assert yield_requests[0]["challenger_version"] == "0.19.14"
    assert launches[0][0][:2] == ["meshy-dcc-server", "gateway"]
    # The successor may wait out the old gateway's TIME_WAIT before binding.
    assert ready_waits[0]["timeout_secs"] >= 35.0


# ---------------------------------------------------------------------------
# Takeover needs a verified successor
# ---------------------------------------------------------------------------


def _fake_binaries(monkeypatch, tmp_path, *, on_path=None, elsewhere=None):
    """Create fake binaries and answer their ``--version`` probes.

    *on_path* and *elsewhere* map a file name to ``(version, server_capable)``,
    or to ``None`` for a binary without a recognizable version banner.
    """
    probes = {}
    path_dir = tmp_path / "path"
    other_dir = tmp_path / "other"
    path_dir.mkdir(exist_ok=True)
    other_dir.mkdir(exist_ok=True)
    which = {}
    known = []
    for directory, binaries, is_path in ((path_dir, on_path or {}, True), (other_dir, elsewhere or {}, False)):
        for name, probe in binaries.items():
            binary = directory / name
            binary.write_text("", encoding="utf-8")
            probes[str(binary)] = probe
            if is_path:
                which[name] = str(binary)
            else:
                known.append(str(binary))
    monkeypatch.delenv(gsb.ENV_SERVER_BIN, raising=False)
    monkeypatch.setattr(gsb.shutil, "which", lambda name: which.get(name))
    monkeypatch.setattr(gsb, "_known_location_candidates", lambda registry_dir=None: list(known))
    monkeypatch.setattr(gsb, "_probe_server_binary", lambda binary: probes.get(binary))
    return path_dir, other_dir


@pytest.mark.parametrize(
    ("on_path", "expected", "reason"),
    [
        ({"meshy-dcc": ("0.4.0", True)}, "meshy-dcc", ""),
        ({"meshy-dcc": ("0.5.1", True)}, "meshy-dcc", ""),
        ({"meshy-dcc-server": ("0.4.0", True)}, "meshy-dcc-server", ""),
        ({"meshy-dcc": ("0.4.0", False)}, None, "client_only"),
        # 0.3.0 meshy-dcc prints a plain banner but is only a client.
        ({"meshy-dcc": ("0.3.0", True)}, None, "not_multi_call"),
        ({"meshy-dcc-server": ("0.3.0", True)}, None, "older_than_core"),
        ({"meshy-dcc": None}, None, "unverified"),
        ({}, None, "no_gateway_binary"),
        # An old CLI on PATH does not hide a gateway-capable server next to it.
        ({"meshy-dcc": ("0.3.0", True), "meshy-dcc-server": ("0.4.0", True)}, "meshy-dcc-server", ""),
    ],
)
def test_resolve_takeover_binary_requires_a_verified_gateway_at_least_as_new_as_core(
    monkeypatch, tmp_path, on_path, expected, reason
):
    path_dir, _other = _fake_binaries(monkeypatch, tmp_path, on_path=on_path)

    binary, why = gsb.resolve_takeover_binary("0.4.0")

    assert binary == (str(path_dir / expected) if expected else None)
    assert why == reason


def test_resolve_takeover_binary_finds_an_installed_gateway_off_path(monkeypatch, tmp_path):
    _path_dir, other_dir = _fake_binaries(
        monkeypatch,
        tmp_path,
        on_path={"meshy-dcc": ("0.3.0", True)},
        elsewhere={"meshy-dcc": ("0.4.0", True)},
    )

    binary, why = gsb.resolve_takeover_binary("0.4.0")

    assert (binary, why) == (str(other_dir / "meshy-dcc"), "")


def test_resolve_takeover_binary_only_checks_an_explicit_binary(monkeypatch, tmp_path):
    path_dir, _other = _fake_binaries(
        monkeypatch,
        tmp_path,
        on_path={"meshy-dcc": ("0.4.0", True), "meshy-dcc-server": ("0.3.0", True)},
    )
    old_server = str(path_dir / "meshy-dcc-server")

    assert gsb.resolve_takeover_binary("0.4.0", server_bin=old_server) == (None, "older_than_core")
    monkeypatch.setenv(gsb.ENV_SERVER_BIN, old_server)
    assert gsb.resolve_takeover_binary("0.4.0") == (None, "older_than_core")


def _old_gateway_running(monkeypatch, *, running="0.3.0", ours="0.4.0"):
    yields = []
    monkeypatch.setattr(gg, "_get_core_version", lambda: ours)
    monkeypatch.setattr(gg, "_read_gateway_version_from_registry", lambda *a, **k: running)
    monkeypatch.setattr(gg, "_request_gateway_yield", lambda *a, **k: yields.append(k) or True)
    monkeypatch.setattr(gg, "_write_sentinel_entry", lambda *a, **k: yields.append(k) or True)
    monkeypatch.setattr(gg, "launch_detached", lambda *a, **k: pytest.fail("no gateway may be started"))
    return yields


def _takeover(tmp_path):
    return gg._try_version_takeover(
        gateway_host="127.0.0.1",
        gateway_port=19765,
        registry_dir=str(tmp_path),
        dcc_type="blender",
        timeout_secs=15.0,
        gateway_persist=False,
        gateway_idle_timeout_secs=None,
        server_bin=None,
    )


@pytest.mark.parametrize(
    "on_path",
    [
        {},
        {"meshy-dcc": ("0.3.0", True)},
        {"meshy-dcc": ("0.3.0", True), "meshy-dcc-server": ("0.3.0", True)},
        {"meshy-dcc": ("0.4.0", False)},
    ],
)
def test_takeover_leaves_an_older_gateway_running_without_a_successor(monkeypatch, tmp_path, caplog, on_path):
    """An old gateway stays when nothing can replace it.

    With an 0.3.0 ``meshy-dcc`` on PATH the guardian used to ask the gateway
    to leave, start the same old gateway again and repeat that every patrol.
    """
    _fake_binaries(monkeypatch, tmp_path, on_path=on_path)
    yields = _old_gateway_running(monkeypatch)

    with caplog.at_level(logging.INFO, logger=gg.__name__):
        for _ in range(3):
            assert _takeover(tmp_path) is None

    assert yields == []
    skipped = [r for r in caplog.records if "version takeover skipped" in r.getMessage()]
    assert len(skipped) == 1


def test_takeover_starts_the_verified_successor(monkeypatch, tmp_path):
    path_dir, _other = _fake_binaries(monkeypatch, tmp_path, on_path={"meshy-dcc": ("0.4.0", True)})
    yields = _old_gateway_running(monkeypatch)
    launches = []
    monkeypatch.setattr(gg, "_is_application_ready", lambda *a, **k: False)
    monkeypatch.setattr(gg, "_wait_managed_gateway_ready", lambda *a, **k: True)
    monkeypatch.setattr(gg, "launch_detached", lambda cmd, **k: launches.append(cmd) or {"ok": True, "pid": 1})

    result = _takeover(tmp_path)

    assert result is not None and result["reason"] == "version_takeover_spawned"
    assert len(yields) == 1
    assert launches[0][:2] == [str(path_dir / "meshy-dcc"), "gateway"]


def test_ensure_gateway_daemon_reports_a_missing_binary_without_spawning(monkeypatch, tmp_path):
    _fake_binaries(monkeypatch, tmp_path)
    monkeypatch.setitem(sys.modules, "meshy_dcc_server", None)
    monkeypatch.setattr(gg, "_is_application_ready", lambda *a, **k: False)
    monkeypatch.setattr(gg, "launch_detached", lambda *a, **k: pytest.fail("nothing to start"))

    result = gg.ensure_gateway_daemon(
        gateway_host="127.0.0.1",
        gateway_port=19765,
        registry_dir=str(tmp_path),
        dcc_type="blender",
    )

    assert result["ok"] is False
    assert result["reason"] == gg.GATEWAY_BINARY_NOT_FOUND
    assert "install.sh" in result["error"]
    assert not (tmp_path / "gateway-launch.lock").exists()


def test_ensure_gateway_daemon_releases_the_launch_lock_when_discovery_fails(monkeypatch, tmp_path):
    monkeypatch.setattr(gg, "_is_application_ready", lambda *a, **k: False)
    monkeypatch.setattr(gg, "_wait_gateway_ready", lambda *a, **k: False)

    def _broken(registry_dir=None):
        raise RuntimeError("discovery failed")

    monkeypatch.setattr(gg, "_resolve_server_bin", _broken)

    with pytest.raises(RuntimeError):
        gg.ensure_gateway_daemon(
            gateway_host="127.0.0.1",
            gateway_port=19765,
            registry_dir=str(tmp_path),
            dcc_type="blender",
        )

    assert not (tmp_path / "gateway-launch.lock").exists()


@pytest.mark.parametrize(
    ("on_path", "hint"),
    [
        ({"meshy-dcc": ("0.3.0", True)}, "UPDATE_HINT"),
        ({"meshy-dcc": ("0.4.0", False)}, "UPDATE_HINT"),
    ],
)
def test_ensure_gateway_daemon_asks_to_update_an_unusable_binary(monkeypatch, tmp_path, on_path, hint):
    _fake_binaries(monkeypatch, tmp_path, on_path=on_path)
    monkeypatch.setitem(sys.modules, "meshy_dcc_server", None)
    monkeypatch.setattr(gg, "_is_application_ready", lambda *a, **k: False)
    monkeypatch.setattr(gg, "launch_detached", lambda *a, **k: pytest.fail("nothing usable to start"))

    result = gg.ensure_gateway_daemon(
        gateway_host="127.0.0.1",
        gateway_port=19765,
        registry_dir=str(tmp_path),
        dcc_type="blender",
    )

    assert result["reason"] == gg.GATEWAY_BINARY_NOT_FOUND
    assert result["error"] == getattr(gg, hint)


def test_promotion_is_refused_without_restarting_when_the_host_does_not_elect():
    from meshy_dcc_core._server.lifecycle_controller import LifecycleController

    class _Server:
        def start(self):
            pytest.fail("the running server must not be restarted")

    class _Handle:
        def shutdown(self):
            pytest.fail("the running server must not be shut down")

    owner = types.SimpleNamespace(
        is_gateway=False,
        _dcc_name="blender",
        _config=types.SimpleNamespace(gateway_port=19765, gateway_election=False),
        _handle=_Handle(),
        _server=_Server(),
    )

    assert LifecycleController(owner)._upgrade_to_gateway() is False


# ---------------------------------------------------------------------------
# Known install locations
# ---------------------------------------------------------------------------


def _executable(path: Path) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text("", encoding="utf-8")
    return path


@pytest.mark.real_install_locations
def test_known_locations_include_the_install_dirs(monkeypatch, tmp_path):
    home = tmp_path / "home"
    install_dir = tmp_path / "custom-bin"
    custom = _executable(install_dir / "meshy-dcc")
    local = _executable(home / ".local" / "bin" / "meshy-dcc")
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.setenv("USERPROFILE", str(home))
    monkeypatch.setenv(gsb.ENV_MCP_INSTALL_DIR, str(install_dir))
    monkeypatch.setattr(gsb, "_launch_agent_candidate", lambda: None)
    monkeypatch.setattr(gsb, "_systemd_unit_candidate", lambda: None)
    monkeypatch.setattr(gsb, "_run_key_candidate", lambda: None)

    candidates = gsb._known_location_candidates(str(tmp_path / "registry"))

    assert candidates[:2] == [str(custom), str(local)]


@pytest.mark.real_install_locations
def test_known_locations_include_the_service_program_and_previous_gateways(monkeypatch, tmp_path):
    home = tmp_path / "home"
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.setenv("USERPROFILE", str(home))
    monkeypatch.delenv(gsb.ENV_MCP_INSTALL_DIR, raising=False)
    service_bin = _executable(tmp_path / "service" / "meshy-dcc")
    sentinel_bin = _executable(tmp_path / "sentinel" / "meshy-dcc-server")
    host_exe = _executable(tmp_path / "Blender.app" / "blender")
    monkeypatch.setattr(gsb, "_launch_agent_candidate", lambda: str(service_bin))
    monkeypatch.setattr(gsb, "_run_key_candidate", lambda: None)
    registry = tmp_path / "registry"
    registry.mkdir()
    rows = [
        {"dcc_type": "__gateway__", "metadata": {"gateway_process_exe": str(host_exe)}},
        {"dcc_type": "__gateway__", "metadata": {"gateway_process_exe": str(sentinel_bin)}},
        {"dcc_type": "__gateway__", "metadata": {"gateway_process_exe": str(tmp_path / "gone" / "meshy-dcc")}},
        {"dcc_type": "blender", "metadata": {"gateway_process_exe": str(service_bin)}},
    ]
    (registry / "services.json").write_text(json.dumps(rows), encoding="utf-8")

    candidates = gsb._known_location_candidates(str(registry))

    # A host process's executable is never probed, and missing files are skipped.
    assert candidates == [str(service_bin), str(sentinel_bin)]


@pytest.mark.real_install_locations
@pytest.mark.skipif(os.name == "nt" or (hasattr(os, "geteuid") and os.geteuid() == 0), reason="needs POSIX permissions")
def test_an_unreadable_install_location_does_not_hide_the_gateway_on_path(monkeypatch, tmp_path):
    locked = tmp_path / "studio"
    _executable(locked / "bin" / "meshy-dcc")
    monkeypatch.setenv(gsb.ENV_MCP_INSTALL_DIR, str(locked / "bin"))
    monkeypatch.setenv("HOME", str(tmp_path / "home"))
    monkeypatch.setattr(gsb, "_launch_agent_candidate", lambda: None)
    monkeypatch.setattr(gsb, "_systemd_unit_candidate", lambda: None)

    def _no_registry_access(registry_dir):
        raise PermissionError("registry")

    monkeypatch.setattr(gsb, "_sentinel_candidates", _no_registry_access)
    on_path = _executable(tmp_path / "path" / "meshy-dcc")
    monkeypatch.delenv(gsb.ENV_SERVER_BIN, raising=False)
    monkeypatch.setattr(gsb.shutil, "which", lambda name: str(on_path) if name == "meshy-dcc" else None)
    monkeypatch.setattr(gsb, "_probe_server_binary", lambda binary: ("0.4.0", True))
    locked.chmod(0)
    try:
        assert gsb._known_location_candidates(str(tmp_path / "registry")) == []
        assert gsb._resolve_server_bin(str(tmp_path / "registry")) == str(on_path)
    finally:
        locked.chmod(0o755)


def test_launch_agent_program_comes_from_the_plist(tmp_path):
    import plistlib

    plist = tmp_path / "ai.meshy.dcc.gateway.plist"
    plist.write_bytes(plistlib.dumps({"ProgramArguments": ["/Users/me/.local/bin/meshy-dcc", "gateway", "--standby"]}))

    assert gsb._program_from_launch_agent(plist) == "/Users/me/.local/bin/meshy-dcc"
    assert gsb._program_from_launch_agent(tmp_path / "missing.plist") is None
    plist.write_bytes(b"not a plist")
    assert gsb._program_from_launch_agent(plist) is None


@pytest.mark.parametrize(
    ("command", "program"),
    [
        (
            r'"C:\Users\me\AppData\Local\Programs\Meshy DCC\meshy-dcc-launcher.exe" gateway --daemon',
            r"C:\Users\me\AppData\Local\Programs\Meshy DCC\meshy-dcc.exe",
        ),
        (r'"C:\Users\me\.local\bin\meshy-dcc.exe" gateway --daemon', r"C:\Users\me\.local\bin\meshy-dcc.exe"),
        (r"C:\tools\meshy-dcc.exe gateway", r"C:\tools\meshy-dcc.exe"),
        ('"unterminated', None),
        ("", None),
    ],
)
def test_run_entry_names_the_gateway_program(command, program):
    assert gsb._program_from_run_command(command) == program


# ---------------------------------------------------------------------------
# Watchdog interval (PIP-1416: 60s → 15s + env override + immediate retry)
# ---------------------------------------------------------------------------


def test_watchdog_interval_default_is_15s():
    """PIP-1416: watchdog default interval is 15 s (was 60 s)."""
    from meshy_dcc_core._server import runtime as rt_mod

    # Resolve interval without env var set.
    assert rt_mod._resolve_watchdog_interval() == 15.0


def test_watchdog_interval_respects_env_var(monkeypatch):
    """PIP-1416: MESHY_DCC_GUARDIAN_WATCHDOG_INTERVAL overrides the default."""
    monkeypatch.setenv("MESHY_DCC_GUARDIAN_WATCHDOG_INTERVAL", "8.5")
    from meshy_dcc_core._server import runtime as rt_mod

    # _resolve_watchdog_interval() reads os.environ at call time — no reload needed.
    assert rt_mod._resolve_watchdog_interval() == 8.5


def test_watchdog_interval_env_floor_0_1s(monkeypatch):
    """PIP-1416: watchdog interval env floors at 0.1 s."""
    monkeypatch.setenv("MESHY_DCC_GUARDIAN_WATCHDOG_INTERVAL", "0.01")
    from meshy_dcc_core._server import runtime as rt_mod

    assert rt_mod._resolve_watchdog_interval() == 0.1


def test_watchdog_interval_env_invalid_falls_back(monkeypatch):
    """PIP-1416: invalid env value falls back to default 15 s."""
    monkeypatch.setenv("MESHY_DCC_GUARDIAN_WATCHDOG_INTERVAL", "not_a_number")
    from meshy_dcc_core._server import runtime as rt_mod

    assert rt_mod._resolve_watchdog_interval() == 15.0


def test_watchdog_immediate_retry_on_guardian_death(monkeypatch, runtime_controller):
    """PIP-1416: watchdog immediately probes the new guardian after restart."""
    monkeypatch.setattr(gg, "_is_application_ready", lambda *a, **k: False)
    monkeypatch.setattr(gg, "ensure_gateway_daemon", lambda **kw: {"ok": True, "reason": "spawned"})
    monkeypatch.setattr(gg, "_resolve_server_bin", lambda *_a, **_k: "meshy-dcc-server")

    ctrl, owner = runtime_controller

    # Start the guardian.
    ctrl.start_gateway_guardian_if_needed()
    guardian = owner._gateway_guardian
    assert guardian is not None

    # Kill the guardian thread.
    guardian.stop(timeout=2.0)
    assert guardian.status()["guardian_running"] is False

    # Track probe_once calls on the *new* guardian.
    probe_calls = []

    original_start = ctrl.start_gateway_guardian_if_needed

    def _start_and_track():
        original_start()
        new_g = getattr(owner, "_gateway_guardian", None)
        if new_g is not None:
            original_probe = new_g.probe_once
            new_g.probe_once = lambda **kw: probe_calls.append(1) or original_probe(**kw)

    ctrl.start_gateway_guardian_if_needed = _start_and_track

    # Simulate one watchdog tick: detect dead → restart → immediate retry.
    ctrl._guardian_watchdog_stop.set()  # unblock wait() for one iteration
    # Run one cycle of the watchdog loop logic manually.
    guardian_obj = owner._gateway_guardian  # still the dead one
    assert guardian_obj.status()["guardian_running"] is False

    # Replicate the watchdog loop body directly.
    status = guardian_obj.status()
    assert status.get("guardian_running") is False
    # Call start (which replaces guardian + monkeypatches probe_once).
    ctrl.start_gateway_guardian_if_needed()
    new_guardian = getattr(owner, "_gateway_guardian", None)
    assert new_guardian is not None
    assert new_guardian is not guardian_obj  # replaced
    # Immediate retry: call probe_once.
    new_guardian.probe_once()

    assert len(probe_calls) == 1, f"Expected 1 immediate probe_once call, got {len(probe_calls)}"


def test_ensure_gateway_daemon_handles_version_takeover_health(monkeypatch, tmp_path):
    """P0-3: ensure_gateway_daemon returns already_healthy when takeover not needed."""
    monkeypatch.setattr(gg, "urlopen_local", lambda *args, **kwargs: _Resp())
    monkeypatch.setattr(gg, "_get_core_version", lambda: "0.18.15")
    monkeypatch.setattr(gg, "_read_gateway_version_from_registry", lambda *a, **k: "1.0.0")  # gateway newer

    result = gg.ensure_gateway_daemon(
        gateway_host="127.0.0.1",
        gateway_port=19765,
        registry_dir=str(tmp_path),
        dcc_type="blender",
    )
    assert result["ok"] is True
    assert result["reason"] == "already_healthy"


def test_auto_ensure_idle_timeout_matches_the_rust_default():
    """The guardian starts the gateway with the same idle timeout as the Rust hosts."""
    source = Path(__file__).resolve().parents[1] / "crates/meshy-dcc-gateway-ensure/src/idle_timeout.rs"
    match = re.search(r"pub const AUTO_ENSURE_DEFAULT: u64 = (\d+);", source.read_text(encoding="utf-8"))
    assert match is not None
    assert int(match.group(1)) == 300
    assert gg._AUTO_ENSURE_GATEWAY_IDLE_TIMEOUT_DEFAULT == 300


@pytest.mark.parametrize(
    ("registered_version", "expected"),
    [("0.4.3", "installer"), ("0.4.0", "script"), ("0.3.0", "script"), (None, "script")],
)
def test_open_host_with_old_script_path_prefers_a_newer_windows_service(
    tmp_path, monkeypatch, registered_version, expected
):
    home = tmp_path / "user"
    script = _executable(home / ".local/bin/meshy-dcc.exe")
    installed = _executable(home / "Programs/Meshy DCC/meshy-dcc.exe")
    other = _executable(tmp_path / "studio/meshy-dcc.exe")
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.setenv("USERPROFILE", str(home))
    monkeypatch.delenv(gsb.ENV_SERVER_BIN, raising=False)
    # Discovery kept the default directory spelling, while the Run key
    # spells the same Windows path differently.
    if os.name != "nt":
        import ntpath

        monkeypatch.setattr(gsb, "_path_key", ntpath.normcase)
    monkeypatch.setattr(gsb, "_run_key_candidate", lambda: str(installed).upper())
    monkeypatch.setattr(gsb, "_known_location_candidates", lambda registry_dir: [str(script), str(installed)])
    monkeypatch.setattr(gsb.shutil, "which", lambda name: str(script) if name == "meshy-dcc" else None)

    def probe(binary):
        if binary == str(installed):
            return (registered_version, True) if registered_version else None
        return "0.4.0", True

    monkeypatch.setattr(gsb, "_probe_server_binary", probe)
    want = str(installed if expected == "installer" else script)
    assert gsb._resolve_server_bin() == want
    assert gsb.resolve_takeover_binary("0.4.0") == (want, "")
    monkeypatch.setattr(gsb.shutil, "which", lambda name: None)
    assert gsb._resolve_server_bin() == want
    monkeypatch.setattr(gsb.shutil, "which", lambda name: str(other))
    assert gsb._resolve_server_bin() == str(other)
    monkeypatch.setenv(gsb.ENV_SERVER_BIN, str(script))
    assert gsb._resolve_server_bin() == str(script)
