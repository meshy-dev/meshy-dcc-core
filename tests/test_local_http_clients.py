"""Clients for this computer never go through a proxy.

`HTTP_PROXY` and `HTTPS_PROXY` apply to every reqwest client that does not
opt out, `127.0.0.1` included when `NO_PROXY` does not list it. Requests to
the gateway, DCC instances and their health endpoints therefore use
`meshy_dcc_gateway_ensure::local_client_builder()` (or `local_client()`),
which never sends a request for this computer to a proxy. Only clients for
remote services build their own.
The Python package does the same with `meshy_dcc_core._runtime.local_http.urlopen_local`.
"""

from __future__ import annotations

from pathlib import Path
import re

_ROOT = Path(__file__).resolve().parents[1]
_CONSTRUCTION = re.compile(
    r"\b(?:reqwest::)?(?:blocking::)?Client::(?:builder|new)\(\)|\breqwest::(?:blocking::)?get\("
)
# An inline test module; by convention it ends the file.
_TEST_MODULE = re.compile(
    r"^#\[cfg\(test\)\]\s*\n(?:#\[[^\n]*\]\s*\n)*(?:pub(?:\([^)]*\))?\s+)?mod\s+\w+\s*\{",
    re.MULTILINE,
)
# Production files that build reqwest clients themselves, and how many.
_OWN_CLIENTS = {
    # The builder every client for this computer starts from.
    "crates/meshy-dcc-gateway-ensure/src/lib.rs": 1,
    # Meshy's OAuth, Hosted MCP and CDN, with the user's proxy settings.
    "crates/meshy-dcc-cloud/src/asset.rs": 1,
    "crates/meshy-dcc-cloud/src/oauth.rs": 1,
    # Release, catalog and component downloads.
    "crates/meshy-dcc-updater/src/lib.rs": 1,
    "crates/meshy-dcc-lifecycle/src/application/install.rs": 1,
    "crates/meshy-dcc-lifecycle/src/application/install/catalog.rs": 1,
    "crates/meshy-dcc-gateway/src/gateway/update_manifest.rs": 1,
    "crates/meshy-dcc/src/application/components.rs": 1,
    # Marketplace sources and their catalog.
    "crates/meshy-dcc-marketplace/src/service.rs": 1,
    "crates/meshy-dcc-gateway/src/gateway/native_resources/catalog.rs": 1,
    # Usage telemetry and bug reports.
    "crates/meshy-dcc-gateway/src/gateway/telemetry.rs": 1,
    "crates/meshy-dcc/src/application/report.rs": 1,
    # Webhooks and capture replays go where the user configures them.
    "crates/meshy-dcc-server/src/event_webhooks.rs": 1,
    "crates/meshy-dcc-server/src/capture.rs": 1,
}


def _production_text(path: Path) -> str:
    text = path.read_text(encoding="utf-8")
    test_module = _TEST_MODULE.search(text)
    return text[: test_module.start()] if test_module else text


def _client_constructions() -> dict[str, int]:
    counts: dict[str, int] = {}
    for path in sorted(_ROOT.glob("crates/*/src/**/*.rs")):
        rel = path.relative_to(_ROOT).as_posix()
        if path.name.endswith("tests.rs") or path.name == "testing.rs" or "/tests/" in rel:
            continue
        found = len(_CONSTRUCTION.findall(_production_text(path)))
        if found:
            counts[rel] = found
    return counts


def test_only_remote_clients_are_built_without_the_local_builder() -> None:
    found = _client_constructions()
    unexpected = {path: n for path, n in found.items() if _OWN_CLIENTS.get(path) != n}
    missing = sorted(set(_OWN_CLIENTS) - set(found))
    assert not unexpected and not missing, (
        "Build clients for this computer (the gateway, DCC instances) with "
        "meshy_dcc_gateway_ensure::local_client_builder(), which never uses a proxy. "
        "A client for a remote service goes in _OWN_CLIENTS with the reason. "
        f"Unexpected: {unexpected}; listed but gone: {missing}"
    )


def test_the_local_builder_never_proxies_this_computer() -> None:
    # The behavior is tested in the crate: requests_for_this_computer_skip_the_proxy_and_others_keep_it.
    source = (_ROOT / "crates/meshy-dcc-gateway-ensure/src/lib.rs").read_text(encoding="utf-8")
    assert 'const THIS_COMPUTER: &str = "127.0.0.0/8,::1,localhost";' in source
    assert "fn requests_for_this_computer_skip_the_proxy_and_others_keep_it()" in source


_PY_OPEN = re.compile(r"\burlopen\(|\bbuild_opener\(|\bOpenerDirector\(")
_PY_DIRECT_OPENER = re.compile(r"\bbuild_opener\((?:urllib\.request\.)?ProxyHandler\(\{\}\)\)")
# Python files that open URLs without ``urlopen_local``, and how many times.
_PY_OWN_OPENERS = {
    # ``urlopen_local``: a proxy-less opener for this computer, ``urlopen`` for other hosts.
    "python/meshy_dcc_core/_runtime/local_http.py": 2,
    # Released artifacts are downloaded with the user's proxy settings.
    "python/meshy_dcc_core/verification/acceptance.py": 1,
    # The Poly Haven API and CDN, with the user's proxy settings.
    "python/meshy_dcc_core/skills/polyhaven-assets/scripts/_polyhaven.py": 1,
    # Standalone skill script: a proxy-less opener for a browser's DevTools endpoint.
    "python/meshy_dcc_core/skills/ui-control/scripts/_cdp_runtime.py": 1,
}
# Of those, the ones for this computer, whose opener must skip the proxy.
_PY_DIRECT = (
    "python/meshy_dcc_core/_runtime/local_http.py",
    "python/meshy_dcc_core/skills/ui-control/scripts/_cdp_runtime.py",
)


def test_python_requests_to_this_computer_skip_the_proxy() -> None:
    found: dict[str, int] = {}
    for path in sorted(_ROOT.glob("python/meshy_dcc_core/**/*.py")):
        rel = path.relative_to(_ROOT).as_posix()
        count = len(_PY_OPEN.findall(path.read_text(encoding="utf-8")))
        if count:
            found[rel] = count
    unexpected = {path: n for path, n in found.items() if _PY_OWN_OPENERS.get(path) != n}
    missing = sorted(set(_PY_OWN_OPENERS) - set(found))
    assert not unexpected and not missing, (
        "Open URLs on this computer (the gateway, DCC instances) with "
        "meshy_dcc_core._runtime.local_http.urlopen_local, which never uses a proxy. "
        "An opener for a remote service goes in _PY_OWN_OPENERS with the reason. "
        f"Unexpected: {unexpected}; listed but gone: {missing}"
    )
    for rel in _PY_DIRECT:
        assert _PY_DIRECT_OPENER.search((_ROOT / rel).read_text(encoding="utf-8")), rel
