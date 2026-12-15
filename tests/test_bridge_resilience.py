"""Tests for bridge resilience, fallback, and reverse-session helpers."""

from __future__ import annotations

import asyncio
import concurrent.futures
import json
import logging
import sys
import threading
from types import SimpleNamespace

import pytest

import meshy_dcc_core
from meshy_dcc_core import BridgeConnectionError
from meshy_dcc_core import BridgeFallbackClient
from meshy_dcc_core import BridgeRetryPolicy
from meshy_dcc_core import BridgeRpcError
from meshy_dcc_core import BridgeTransportStrategy
from meshy_dcc_core import DccBridge
from meshy_dcc_core import ReverseBridgeSession


class _Strategy(BridgeTransportStrategy):
    def __init__(
        self, name: str, *, connect_failures: int = 0, call_failure: bool = False, call_outcome: str = "not_dispatched"
    ) -> None:
        self.name = name
        self.call_outcome = call_outcome
        self.connect_failures = connect_failures
        self.call_failure = call_failure
        self.connect_attempts = 0
        self.connected = False
        self.calls: list[tuple[str, dict]] = []

    def connect(self) -> None:
        self.connect_attempts += 1
        if self.connect_failures > 0:
            self.connect_failures -= 1
            raise BridgeConnectionError(f"{self.name} unavailable")
        self.connected = True

    def disconnect(self) -> None:
        self.connected = False

    def is_connected(self) -> bool:
        return self.connected

    def call(self, method: str, **params):
        self.calls.append((method, params))
        if self.call_failure:
            self.connected = False
            self.call_failure = False
            raise BridgeConnectionError("lost connection", outcome=self.call_outcome)
        return {"strategy": self.name, "method": method, "params": params}


class _ServerContext:
    def __init__(self) -> None:
        self.closed = threading.Event()

    async def __aenter__(self):
        return self

    async def __aexit__(self, *_args):
        self.closed.set()


class _MemoryWebSocket:
    _CLOSED = object()

    def __init__(self) -> None:
        self.remote_address = ("memory", 0)
        self._incoming: asyncio.Queue = asyncio.Queue()
        self._outgoing: asyncio.Queue = asyncio.Queue()

    def __aiter__(self):
        return self

    async def __anext__(self):
        message = await self._incoming.get()
        if message is self._CLOSED:
            raise StopAsyncIteration
        return message

    async def send(self, message: str) -> None:
        await self._outgoing.put(message)

    async def client_send(self, message: dict) -> None:
        await self._incoming.put(json.dumps(message))

    async def client_recv(self) -> dict:
        return json.loads(await self._outgoing.get())

    async def close(self) -> None:
        await self._incoming.put(self._CLOSED)


def test_bridge_resilience_symbols_exported() -> None:
    for name in (
        "BridgeFallbackClient",
        "BridgeRetryPolicy",
        "BridgeTransportStrategy",
        "ReverseBridgeRequest",
        "ReverseBridgeSession",
    ):
        assert hasattr(meshy_dcc_core, name)
        assert name in meshy_dcc_core.__all__


def test_dcc_bridge_disconnect_closes_server_without_crashing_event_loop(monkeypatch, caplog) -> None:
    server = _ServerContext()
    monkeypatch.setitem(sys.modules, "websockets", SimpleNamespace(serve=lambda *_args, **_kwargs: server))
    bridge = DccBridge(host="127.0.0.1", port=0)

    with caplog.at_level(logging.ERROR, logger="meshy_dcc_core.bridge"):
        bridge.connect()
        loop = bridge._loop
        bridge.disconnect()

    assert server.closed.wait(timeout=1.0)
    assert loop is not None and loop.is_closed()
    assert "DccBridge event loop crashed" not in caplog.text


def test_dcc_bridge_falls_back_when_newer_plugin_disconnects() -> None:
    async def scenario() -> None:
        bridge = DccBridge(timeout=1.0)
        bridge._loop = asyncio.get_running_loop()
        primary = _MemoryWebSocket()
        secondary = _MemoryWebSocket()
        primary_task = asyncio.create_task(bridge._handle_dcc(primary))
        secondary_task = None
        try:
            await primary.client_send({"type": "hello", "client": "primary", "version": "1"})
            assert (await primary.client_recv())["type"] == "hello_ack"

            secondary_task = asyncio.create_task(bridge._handle_dcc(secondary))
            await secondary.client_send({"type": "hello", "client": "temporary", "version": "1"})
            assert (await secondary.client_recv())["type"] == "hello_ack"
            await secondary.close()
            await secondary_task

            assert bridge.is_connected()
            call = asyncio.get_running_loop().run_in_executor(None, bridge.call, "project.inspect")
            request = await asyncio.wait_for(primary.client_recv(), timeout=1.0)
            await primary.client_send({"type": "response", "id": request["id"], "result": "primary"})
            assert await call == "primary"
        finally:
            if secondary_task is not None and not secondary_task.done():
                await secondary.close()
            await primary.close()
            await primary_task
            bridge.disconnect()

    asyncio.run(scenario())


def test_retry_policy_retries_operation() -> None:
    attempts = {"count": 0}
    policy = BridgeRetryPolicy(attempts=3, initial_delay_secs=0)

    def operation():
        attempts["count"] += 1
        if attempts["count"] < 3:
            raise BridgeConnectionError("not yet")
        return "ok"

    assert policy.run(operation) == "ok"
    assert attempts["count"] == 3


def test_fallback_client_uses_next_strategy_after_failure() -> None:
    primary = _Strategy("primary", connect_failures=1)
    secondary = _Strategy("secondary")
    client = BridgeFallbackClient([primary, secondary], retry_policy=BridgeRetryPolicy(attempts=1))

    active = client.connect()

    assert active is secondary
    assert client.call("scene.info")["strategy"] == "secondary"


def test_fallback_client_reconnects_when_active_call_loses_connection() -> None:
    primary = _Strategy("primary", call_failure=True)
    secondary = _Strategy("secondary")
    client = BridgeFallbackClient([primary, secondary], retry_policy=BridgeRetryPolicy(attempts=1))
    client.connect()

    result = client.call("scene.info", verbose=True)

    assert result["strategy"] == "secondary"
    assert result["params"] == {"verbose": True}


def test_fallback_client_does_not_replay_unknown_outcome() -> None:
    primary = _Strategy("primary", call_failure=True, call_outcome="unknown")
    secondary = _Strategy("secondary")
    client = BridgeFallbackClient([primary, secondary], retry_policy=BridgeRetryPolicy(attempts=1))
    client.connect()

    with pytest.raises(BridgeConnectionError) as info:
        client.call("scene.delete", name="cube")

    assert info.value.outcome == "unknown"
    assert secondary.calls == []


def test_reverse_bridge_session_drops_expired_queued_request() -> None:
    session = ReverseBridgeSession(timeout=0.05)

    with pytest.raises(meshy_dcc_core.BridgeTimeoutError):
        session.call("scene.delete", name="cube")

    assert session.next_request(timeout=0.05) is None


def test_reverse_bridge_session_round_trips_request() -> None:
    session = ReverseBridgeSession(timeout=1.0)
    results: list[object] = []

    def host_call() -> None:
        results.append(session.call("ps.document.info", include_layers=True))

    thread = threading.Thread(target=host_call)
    thread.start()

    request = session.next_request(timeout=1.0)
    assert request is not None
    assert request.to_jsonrpc()["method"] == "ps.document.info"
    assert request.to_jsonrpc()["params"] == {"include_layers": True}
    assert session.submit_response(request.id, result={"name": "hero.psd"}) is True

    thread.join(timeout=1.0)
    assert results == [{"name": "hero.psd"}]


def test_reverse_bridge_session_maps_rpc_errors() -> None:
    session = ReverseBridgeSession(timeout=1.0)
    errors: list[BaseException] = []

    def host_call() -> None:
        try:
            session.call("danger")
        except BaseException as exc:
            errors.append(exc)

    thread = threading.Thread(target=host_call)
    thread.start()
    request = session.next_request(timeout=1.0)
    assert request is not None
    assert session.submit_response(request.id, error={"code": -32000, "message": "blocked"})
    thread.join(timeout=1.0)

    assert isinstance(errors[0], BridgeRpcError)
    assert str(errors[0]) == "[-32000] blocked"


def test_reverse_bridge_session_close_fails_pending_calls() -> None:
    session = ReverseBridgeSession(timeout=1.0)
    errors: list[BaseException] = []

    def host_call() -> None:
        try:
            session.call("long.running")
        except BaseException as exc:
            errors.append(exc)

    thread = threading.Thread(target=host_call)
    thread.start()
    assert session.next_request(timeout=1.0) is not None
    session.close("shutdown")
    thread.join(timeout=1.0)

    assert isinstance(errors[0], BridgeConnectionError)


def test_retry_policy_validates_config() -> None:
    with pytest.raises(ValueError, match="attempts"):
        BridgeRetryPolicy(attempts=0)


class _Py310FuturesTimeoutError(Exception):
    """``concurrent.futures.TimeoutError`` as Python 3.7-3.10 define it.

    Before 3.11 it is not the builtin ``TimeoutError``, so ``except
    TimeoutError`` does not catch it.
    """


def _time_out_like_python_310(monkeypatch) -> None:
    from meshy_dcc_core import bridge as bridge_module

    class _TimingOutFuture(concurrent.futures.Future):
        def result(self, timeout=None):
            raise _Py310FuturesTimeoutError()

    monkeypatch.setattr(concurrent.futures, "TimeoutError", _Py310FuturesTimeoutError)
    monkeypatch.setattr(bridge_module, "Future", _TimingOutFuture)


def test_reverse_bridge_session_wraps_python_310_futures_timeout(monkeypatch) -> None:
    _time_out_like_python_310(monkeypatch)
    session = ReverseBridgeSession(timeout=0.01)

    with pytest.raises(meshy_dcc_core.BridgeTimeoutError) as info:
        session.call("scene.delete", name="cube")

    assert info.value.outcome == "unknown"
    assert session._pending == {}
    # The plugin never receives a request whose caller has stopped waiting.
    assert session.next_request(timeout=0.01) is None


def test_dcc_bridge_wraps_python_310_futures_timeout(monkeypatch) -> None:
    _time_out_like_python_310(monkeypatch)
    bridge = DccBridge(timeout=0.01)

    async def scenario() -> None:
        bridge._loop = asyncio.get_running_loop()
        bridge._ws = _MemoryWebSocket()
        bridge._connected = True
        await bridge._loop.run_in_executor(None, lambda: bridge.call("scene.delete", name="cube"))

    with pytest.raises(meshy_dcc_core.BridgeTimeoutError) as info:
        asyncio.run(scenario())

    assert info.value.outcome == "unknown"
    assert bridge._pending == {}
    assert bridge._send_started == set()


@pytest.mark.parametrize(
    ("wire_id", "matches"),
    [
        (5, True),
        # A host whose JSON parser reads numbers as floats echoes 5 as 5.0.
        (5.0, True),
        (5.5, False),
        ("5", False),
        (True, False),
        (None, False),
        ([5], False),
    ],
)
def test_dcc_bridge_matches_responses_by_integral_id(wire_id, matches) -> None:
    bridge = DccBridge(timeout=0.01)
    future: concurrent.futures.Future = concurrent.futures.Future()
    bridge._pending[5] = future

    bridge._handle_response({"type": "response", "id": wire_id, "result": {"ok": 1}})

    assert future.done() is matches
    assert (5 in bridge._pending) is not matches
    if matches:
        assert future.result() == {"ok": 1}


def test_dcc_bridge_matches_string_ids_exactly() -> None:
    bridge = DccBridge(timeout=0.01)
    future: concurrent.futures.Future = concurrent.futures.Future()
    bridge._pending["req-1"] = future

    bridge._handle_response({"type": "response", "id": "req-1", "result": None})

    assert future.done()
    assert bridge._pending == {}


def test_dcc_bridge_does_not_read_true_as_request_one() -> None:
    bridge = DccBridge(timeout=0.01)
    future: concurrent.futures.Future = concurrent.futures.Future()
    bridge._pending[1] = future

    bridge._handle_response({"type": "response", "id": True, "result": None})

    assert not future.done()
    assert 1 in bridge._pending


@pytest.mark.parametrize(("wire_id", "matches"), [(1, True), (1.0, True), (1.5, False), (True, False)])
def test_reverse_bridge_session_matches_integral_ids(wire_id, matches) -> None:
    session = ReverseBridgeSession(timeout=1.0)
    session._next_id = 1
    result: dict = {}
    caller = threading.Thread(target=lambda: result.setdefault("value", session.call("scene.info")))
    caller.start()
    request = session.next_request(timeout=1.0)
    assert request is not None and request.id == 1

    assert session.submit_response(wire_id, result={"ok": True}) is matches
    if not matches:
        assert session.submit_response(1, result={"ok": True})
    caller.join(timeout=2.0)

    assert result["value"] == {"ok": True}
