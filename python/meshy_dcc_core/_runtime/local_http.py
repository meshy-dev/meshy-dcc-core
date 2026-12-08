"""HTTP requests to this computer, never through a proxy.

``urllib`` sends a request for ``127.0.0.1`` to ``HTTP_PROXY`` too when
``NO_PROXY`` does not list it. Requests to the gateway and to DCC instances on
this computer use :func:`urlopen_local` instead of ``urllib.request.urlopen``.
"""

from __future__ import annotations

from typing import Any
import urllib.request

_OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def urlopen_local(request: str | urllib.request.Request, timeout: float) -> Any:
    """Open ``request`` like ``urllib.request.urlopen``, without a proxy."""
    return _OPENER.open(request, timeout=timeout)
