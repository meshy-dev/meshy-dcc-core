"""Requests to this computer skip `HTTP_PROXY`, even when `NO_PROXY` is unset.

Requests for another host keep the proxy.
"""

from __future__ import annotations

from http.server import BaseHTTPRequestHandler
from http.server import HTTPServer
import threading
from typing import Any
import urllib.error
import urllib.request

import pytest

from meshy_dcc_core._runtime.local_http import is_this_computer
from meshy_dcc_core._runtime.local_http import urlopen_local
from meshy_dcc_core.gateway_election import DccGatewayElection


def _serve(handler: type[BaseHTTPRequestHandler]) -> HTTPServer:
    server = HTTPServer(("127.0.0.1", 0), handler)
    server.seen = []  # type: ignore[attr-defined]
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server


class _Proxy(BaseHTTPRequestHandler):
    def do_GET(self) -> None:
        self.server.seen.append(self.requestline)  # type: ignore[attr-defined]
        self.send_response(502)
        self.send_header("Content-Length", "0")
        self.end_headers()

    def log_message(self, *_args: Any) -> None:
        pass


class _Gateway(BaseHTTPRequestHandler):
    def do_GET(self) -> None:
        self.server.seen.append(self.path)  # type: ignore[attr-defined]
        body = b'{"ok":true,"service":"meshy-dcc-gateway","checks":[{"name":"gateway"}]}'
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_args: Any) -> None:
        pass


@pytest.fixture
def proxied(monkeypatch: pytest.MonkeyPatch):
    proxy = _serve(_Proxy)
    gateway = _serve(_Gateway)
    proxy_url = f"http://127.0.0.1:{proxy.server_port}"
    for name in ("HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"):
        monkeypatch.setenv(name, proxy_url)
        monkeypatch.setenv(name.lower(), proxy_url)
    monkeypatch.delenv("NO_PROXY", raising=False)
    monkeypatch.delenv("no_proxy", raising=False)
    # ``urlopen`` keeps the proxies it read on first use; read them again.
    monkeypatch.setattr(urllib.request, "_opener", None)
    yield proxy, gateway
    for server in (proxy, gateway):
        server.shutdown()
        server.server_close()


def test_requests_to_this_computer_skip_the_proxy(proxied) -> None:
    proxy, gateway = proxied
    url = f"http://127.0.0.1:{gateway.server_port}/v1/readyz"

    # The environment does send plain urllib requests for 127.0.0.1 to the proxy.
    with pytest.raises(urllib.error.HTTPError):
        urllib.request.urlopen(url, timeout=5)
    assert len(proxy.seen) == 1

    with urlopen_local(url, timeout=5) as response:
        assert response.status == 200
    election = DccGatewayElection("test", server=object(), gateway_host="127.0.0.1", gateway_port=gateway.server_port)
    assert election._probe_gateway() is True

    assert len(proxy.seen) == 1
    assert gateway.seen == ["/v1/readyz", "/v1/readyz"]


def test_requests_for_another_host_keep_the_proxy(proxied) -> None:
    proxy, _gateway = proxied
    remote = "http://gateway.example.invalid/v1/readyz"

    with pytest.raises(urllib.error.HTTPError) as refused:
        urlopen_local(remote, timeout=5)
    assert refused.value.code == 502
    assert proxy.seen == [f"GET {remote} HTTP/1.1"]


@pytest.mark.parametrize(
    ("url", "here"),
    [
        ("http://127.0.0.1:1/", True),
        ("http://127.8.0.1/", True),
        ("http://[::1]:1/", True),
        ("http://localhost:1/", True),
        ("http://LOCALHOST./", True),
        ("http://gateway.localhost/", True),
        ("http://10.0.0.5/", False),
        ("http://gateway.example.invalid/", False),
        ("http://localhost.example.invalid/", False),
    ],
)
def test_this_computer_is_loopback_or_localhost(url: str, here: bool) -> None:
    assert is_this_computer(url) is here
