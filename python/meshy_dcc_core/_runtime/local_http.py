"""HTTP requests to this computer, never through a proxy.

``urllib`` sends a request for ``127.0.0.1`` to ``HTTP_PROXY`` too when
``NO_PROXY`` does not list it. Requests to the gateway and to DCC instances use
:func:`urlopen_local` instead of ``urllib.request.urlopen``: a request for this
computer goes straight there, one for another host (a gateway configured on
another machine) uses the proxy settings as before.
"""

from __future__ import annotations

import ipaddress
import json
from typing import Any
from urllib.parse import urlsplit
import urllib.request

_OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def is_this_computer(url: str) -> bool:
    """Whether ``url`` names a loopback address or ``localhost``."""
    host = (urlsplit(url).hostname or "").rstrip(".")
    if host == "localhost" or host.endswith(".localhost"):
        return True
    try:
        return ipaddress.ip_address(host).is_loopback
    except ValueError:
        return False


def urlopen_local(request: str | urllib.request.Request, timeout: float) -> Any:
    """Open ``request`` like ``urllib.request.urlopen``, without a proxy for this computer."""
    url = request.full_url if isinstance(request, urllib.request.Request) else request
    if is_this_computer(url):
        return _OPENER.open(request, timeout=timeout)
    return urllib.request.urlopen(request, timeout=timeout)


def is_gateway_health(raw: bytes) -> bool:
    """Whether *raw* is a Meshy DCC gateway's ``/health`` answer.

    A 200 alone proves only that some HTTP server is there.
    """
    payload = json.loads(raw.decode("utf-8")) if raw else None
    return isinstance(payload, dict) and payload.get("service") == "meshy-dcc-gateway"


def is_gateway_ready(raw: bytes) -> bool:
    """Whether *raw* is the ``/v1/readyz`` answer of a gateway that is ready."""
    payload = json.loads(raw.decode("utf-8")) if raw else None
    if not isinstance(payload, dict) or payload.get("ok") is not True:
        return False
    checks = payload.get("checks")
    return isinstance(checks, list) and any(
        isinstance(check, dict) and check.get("name") == "gateway" for check in checks
    )
