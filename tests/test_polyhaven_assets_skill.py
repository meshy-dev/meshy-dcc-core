"""Tests for the bundled polyhaven-assets skill.

The tests never open the network. ``urllib.request.HTTPSHandler.https_open``
is replaced by an in-memory Poly Haven stand-in, so the skill's own opener,
redirect checks, size limits and streaming writes run unchanged. Set
``MESHY_DCC_LIVE_POLYHAVEN=1`` to also run one small search and download
against the real service.
"""

from __future__ import annotations

from contextlib import contextmanager
import email.message
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import time
from types import SimpleNamespace
from typing import Any
import urllib.parse
import urllib.request
import urllib.response

import pytest

from conftest import McpClient
import meshy_dcc_core
from meshy_dcc_core._server.execution_bridge import ExecutionBridgeBinder
from meshy_dcc_core._server.inprocess_executor import run_skill_script
from meshy_dcc_core.asset_import import AssetDescriptor
from meshy_dcc_core.cancellation import CancelToken
from meshy_dcc_core.cancellation import reset_cancel_token
from meshy_dcc_core.cancellation import set_cancel_token
from meshy_dcc_core.constants import ENV_START_PROJECT

SKILLS_ROOT = Path(__file__).resolve().parents[1] / "python" / "meshy_dcc_core" / "skills"
SKILL_DIR = SKILLS_ROOT / "polyhaven-assets"
SCRIPTS = SKILL_DIR / "scripts"
REPO_ROOT = SKILLS_ROOT.parents[2]

API = "https://api.polyhaven.com"
DOWNLOAD_TOOL = "polyhaven_assets__download_polyhaven_asset"
DL = "https://dl.polyhaven.org/file/ph-assets"
HDR_URL = f"{DL}/HDRIs/hdr/1k/studio_small_09_1k.hdr"
HDR_BYTES = b"#?RADIANCE\n" + bytes(range(256)) * 40
GLTF_URL = f"{DL}/Models/gltf/1k/Barrel_01/Barrel_01_1k.gltf"
BIN_URL = f"{DL}/Models/gltf/8k/Barrel_01/Barrel_01.bin"
DIFF_URL = f"{DL}/Models/jpg/1k/Barrel_01/Barrel_01_diff_1k.jpg"


@contextmanager
def _sibling_imports(scripts_dir: Path):
    """Let a script import its sibling helpers by bare name, without leaking them."""
    siblings = {path.stem for path in scripts_dir.glob("*.py")}
    saved = {name: sys.modules.pop(name) for name in siblings if name in sys.modules}
    sys.path.insert(0, str(scripts_dir))
    try:
        yield
    finally:
        sys.path.remove(str(scripts_dir))
        for name in siblings:
            sys.modules.pop(name, None)
        sys.modules.update(saved)


def load_script(name: str):
    path = SCRIPTS / f"{name}.py"
    spec = importlib.util.spec_from_file_location(f"_polyhaven_assets_{name}_under_test", path)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    with _sibling_imports(SCRIPTS):
        spec.loader.exec_module(module)
    return module


class _Body:
    """A response body that can stop short or fail partway through."""

    def __init__(self, data: bytes, *, fail_after: int | None = None, exc: BaseException | None = None) -> None:
        self._data = data
        self._pos = 0
        self._fail_after = fail_after
        self._exc = exc
        self.reads = 0
        self.closed = False

    def read(self, size: int = -1) -> bytes:
        self.reads += 1
        if self._fail_after is not None and self._pos >= self._fail_after:
            raise self._exc or OSError("connection reset")
        end = len(self._data) if size is None or size < 0 else self._pos + size
        if self._fail_after is not None:
            end = min(end, self._fail_after)
        chunk = self._data[self._pos : end]
        self._pos += len(chunk)
        return chunk

    def readline(self, size: int = -1) -> bytes:
        return self.read(size)

    def close(self) -> None:
        self.closed = True

    def rewind(self) -> _Body:
        """Serve the same body again; ``reads`` keeps counting across requests."""
        self._pos = 0
        self.closed = False
        return self


class FakePolyHaven:
    """In-memory stand-in for the Poly Haven API and file CDN."""

    def __init__(self) -> None:
        self.routes: dict[str, dict[str, Any]] = {}
        self.requests: list[str] = []
        self.user_agents: list[str] = []
        self.loopback_mcp_url: str | None = None

    def add(
        self,
        url: str,
        body: bytes = b"",
        *,
        status: int = 200,
        content_length: int | bool | None = True,
        fail_after: int | None = None,
        exc: BaseException | None = None,
    ) -> _Body:
        stream = _Body(body, fail_after=fail_after, exc=exc)
        headers = {}
        if content_length is True:
            headers["Content-Length"] = str(len(body))
        elif content_length is not None and content_length is not False:
            headers["Content-Length"] = str(content_length)
        self.routes[url] = {"status": status, "headers": headers, "body": stream}
        return stream

    def add_json(self, url: str, payload: Any) -> None:
        self.add(url, json.dumps(payload).encode("utf-8"))

    def redirect(self, url: str, location: str, status: int = 302) -> None:
        self.routes[url] = {"status": status, "headers": {"Location": location}, "body": _Body(b"")}

    def https_open(self, req: urllib.request.Request):
        url = req.full_url
        self.requests.append(url)
        self.user_agents.append(req.get_header("User-agent") or "")
        route = self.routes.get(url) or {"status": 404, "headers": {}, "body": _Body(b"not found")}
        headers = email.message.Message()
        for key, value in route["headers"].items():
            headers[key] = value
        response = urllib.response.addinfourl(route["body"].rewind(), headers, url, route["status"])
        response.msg = "OK" if route["status"] < 300 else "Redirect" if route["status"] < 400 else "Error"
        return response


@pytest.fixture
def polyhaven(monkeypatch) -> FakePolyHaven:
    fake = FakePolyHaven()
    http_open = urllib.request.HTTPHandler.http_open

    def plain_http(handler, req):
        if req.full_url == fake.loopback_mcp_url:
            return http_open(handler, req)
        fake.requests.append(req.full_url)
        raise AssertionError(f"plain HTTP request escaped the skill: {req.full_url}")

    monkeypatch.setattr(urllib.request.HTTPSHandler, "https_open", lambda _handler, req: fake.https_open(req))
    monkeypatch.setattr(urllib.request.HTTPHandler, "http_open", plain_http)
    # urlopen() caches its opener, with the handler methods bound when it was built.
    monkeypatch.setattr(urllib.request, "_opener", None)
    return fake


@pytest.fixture(autouse=True)
def bind_test_project(tmp_path, monkeypatch) -> None:
    monkeypatch.setenv(ENV_START_PROJECT, str(tmp_path))


def _hdri_files(url: str = HDR_URL, size: int | None = None) -> dict[str, Any]:
    entry: dict[str, Any] = {"url": url, "md5": "0" * 32}
    entry["size"] = len(HDR_BYTES) if size is None else size
    return {
        "hdri": {"1k": {"hdr": entry, "exr": {"url": f"{DL}/HDRIs/exr/1k/studio_small_09_1k.exr", "size": 9}}},
        "tonemapped": {"url": f"{DL}/HDRIs/tonemapped/studio_small_09.jpg", "size": 9},
    }


def _model_files(include: dict[str, Any] | None = None, main_url: str = GLTF_URL) -> dict[str, Any]:
    if include is None:
        include = {
            "Barrel_01.bin": {"url": BIN_URL, "size": 6},
            "textures/Barrel_01_diff_1k.jpg": {"url": DIFF_URL, "size": 4},
        }
    return {
        "gltf": {"1k": {"gltf": {"url": main_url, "size": 7, "include": include}}},
        "blend": {"1k": {"blend": {"url": f"{DL}/Models/blend/1k/Barrel_01/Barrel_01_1k.blend", "size": 9}}},
    }


def _serve_model(polyhaven: FakePolyHaven, asset_id: str = "Barrel_01") -> None:
    polyhaven.add_json(f"{API}/files/{asset_id}", _model_files())
    polyhaven.add(GLTF_URL, b'{"a":1}')
    polyhaven.add(BIN_URL, b"\x00\x01\x02\x03\x04\x05")
    polyhaven.add(DIFF_URL, b"\xff\xd8\xff\xd9")


def _tree(root: Path) -> list[str]:
    return sorted(str(path.relative_to(root)) for path in root.rglob("*")) if root.exists() else []


def _assert_failed(result: dict[str, Any]) -> None:
    assert result["success"] is False, result


# ---------------------------------------------------------------------------
# Contract
# ---------------------------------------------------------------------------


def test_skill_validates_clean_and_registers_its_three_tools() -> None:
    report = meshy_dcc_core.validate_skill(str(SKILL_DIR))
    assert report.is_clean, [(issue.severity, issue.message) for issue in report.issues]

    registry = meshy_dcc_core.ToolRegistry()
    catalog = meshy_dcc_core.SkillCatalog(registry)
    catalog.set_in_process_executor(meshy_dcc_core.HostExecutionBridge().as_inprocess_executor())
    catalog.discover(extra_paths=[str(SKILL_DIR)])
    catalog.load_skill("polyhaven-assets")
    registered = {action["name"] for action in registry.list_actions()}

    assert {
        "polyhaven_assets__search_polyhaven_assets",
        "polyhaven_assets__list_polyhaven_files",
        "polyhaven_assets__download_polyhaven_asset",
    } <= registered


def test_host_without_in_process_executor_cannot_load_polyhaven_download() -> None:
    server = meshy_dcc_core.create_skill_server("python", meshy_dcc_core.McpHttpConfig(port=0))
    server.discover(extra_paths=[str(SKILL_DIR)])

    with pytest.raises(ValueError, match=r"download_polyhaven_asset.*requires a persistent in-process executor"):
        server.load_skill("polyhaven-assets")


def test_search_defaults_to_hdris_in_the_schema_and_the_script(polyhaven) -> None:
    meta = meshy_dcc_core.parse_skill_md(str(SKILL_DIR))
    tool = next(item for item in meta.tools if item.name == "search_polyhaven_assets")
    schema = json.loads(tool.input_schema) if isinstance(tool.input_schema, str) else tool.input_schema
    assert schema["properties"]["asset_type"]["default"] == "hdris"

    polyhaven.add_json(f"{API}/assets?t=hdris", {"studio_small_09": {"name": "Studio Small 09", "type": 0}})
    result = load_script("search_polyhaven_assets").main()

    assert result["success"] is True, result
    assert polyhaven.requests == [f"{API}/assets?t=hdris"]
    assert result["context"]["assets"][0]["type"] == "hdris"


def test_search_filters_by_query_and_limit(polyhaven) -> None:
    polyhaven.add_json(
        f"{API}/assets?t=models",
        {
            "Barrel_01": {"name": "Barrel 01", "type": 2, "tags": ["metal"], "categories": ["containers"]},
            "Barrel_02": {"name": "Barrel 02", "type": 2, "tags": ["wood"], "categories": ["containers"]},
            "ArmChair_01": {"name": "Arm Chair", "type": 2, "tags": ["seat"], "categories": ["furniture"]},
        },
    )
    search = load_script("search_polyhaven_assets")

    result = search.main(query="CONTAINERS", asset_type="models", limit=1)

    assert result["success"] is True, result
    assert result["context"]["count"] == 1
    assert result["context"]["assets"][0]["id"] == "Barrel_01"
    assert result["context"]["assets"][0]["type"] == "models"
    assert polyhaven.user_agents == ["meshy-dcc-polyhaven/0.1"]


def test_search_text_is_never_sent_to_the_public_api(polyhaven) -> None:
    polyhaven.add_json(f"{API}/assets?t=textures", {"example": {"name": "Stone & Moss", "type": 1}})

    result = load_script("search_polyhaven_assets").main(query="Stone & Moss", asset_type="textures")

    assert result["success"] is True, result
    assert [asset["id"] for asset in result["context"]["assets"]] == ["example"]
    assert polyhaven.requests == [f"{API}/assets?t=textures"]


def test_search_tolerates_malformed_entries(polyhaven) -> None:
    polyhaven.add_json(
        f"{API}/assets",
        {"odd": {"name": "Odd", "type": [1], "tags": "not-a-list"}, "skip": "not-a-dict", "ok": {"type": 1}},
    )

    result = load_script("search_polyhaven_assets").main(asset_type="all")

    assert result["success"] is True, result
    assert [(item["id"], item["type"]) for item in result["context"]["assets"]] == [("odd", [1]), ("ok", "textures")]


@pytest.mark.parametrize(
    "kwargs", [{"asset_type": "scripts"}, {"limit": 0}, {"limit": 51}, {"limit": True}, {"query": 7}]
)
def test_search_rejects_bad_arguments_without_a_request(polyhaven, kwargs) -> None:
    _assert_failed(load_script("search_polyhaven_assets").main(**kwargs))
    assert polyhaven.requests == []


def test_list_files_reports_each_type_and_resolution(polyhaven) -> None:
    polyhaven.add_json(f"{API}/files/studio_small_09", _hdri_files())
    lister = load_script("list_polyhaven_files")

    result = lister.main(asset_id="studio_small_09")

    assert result["success"] is True, result
    assert result["context"]["files"] == {"exr": ["1k"], "hdr": ["1k"]}
    assert "raw" not in result["context"]
    raw = lister.main(asset_id="studio_small_09", include_raw=True)
    assert raw["context"]["raw"]["hdri"]["1k"]["hdr"]["url"] == HDR_URL


def test_every_listed_file_type_can_be_downloaded(polyhaven, tmp_path) -> None:
    files = _model_files()
    files["Diffuse"] = {"1k": {"jpg": {"url": DIFF_URL, "size": 4}}, "16k": {"png": {"url": DIFF_URL, "size": 4}}}
    files["gltf"]["16k"] = {"gltf": {"url": GLTF_URL, "size": 7}}
    _serve_model(polyhaven)
    polyhaven.add_json(f"{API}/files/Barrel_01", files)

    listed = load_script("list_polyhaven_files").main(asset_id="Barrel_01")["context"]["files"]

    assert listed == {"blend": ["1k"], "gltf": ["1k", "16k"]}
    result = load_script("download_polyhaven_asset").main(
        asset_id="Barrel_01", output_dir=str(tmp_path), file_type="gltf", resolution=listed["gltf"][0]
    )
    assert result["success"] is True, result


def test_descriptor_carries_cc0_attribution_and_dependencies() -> None:
    downloader = load_script("download_polyhaven_asset")

    descriptor = downloader.asset_descriptor("ArmChair_01", "/assets/chair.gltf", ["/assets/chair.bin"])

    assert descriptor["asset_id"] == "polyhaven:ArmChair_01"
    assert descriptor["variants"][0]["local_path"] == "/assets/chair.gltf"
    assert descriptor["variants"][0]["format"] == "gltf"
    assert descriptor["attribution"]["license_spdx"] == "CC0-1.0"
    assert descriptor["attribution"]["source_url"] == "https://polyhaven.com/a/ArmChair_01"
    assert descriptor["extra"]["dependencies"] == ["/assets/chair.bin"]


@pytest.mark.parametrize("suffix", ["usd", "usda", "usdc"])
def test_usd_descriptor_uses_the_stable_format_hint(suffix) -> None:
    path = f"/assets/chair.{suffix}"
    descriptor = load_script("download_polyhaven_asset").asset_descriptor("ArmChair_01", path, [])

    assert descriptor["variants"][0] == {"local_path": path, "format": "usd", "preferred": True}


def test_download_hdri_writes_the_file_and_returns_a_valid_descriptor(polyhaven, tmp_path) -> None:
    polyhaven.add_json(f"{API}/files/studio_small_09", _hdri_files())
    polyhaven.add(HDR_URL, HDR_BYTES)
    out = tmp_path / "assets"

    result = load_script("download_polyhaven_asset").main(
        asset_id="studio_small_09", output_dir=str(out), file_type="hdr", resolution="1k"
    )

    assert result["success"] is True, result
    target = out / "studio_small_09_1k.hdr"
    assert target.read_bytes() == HDR_BYTES
    descriptor = result["context"]["asset_descriptor"]
    AssetDescriptor.from_dict(descriptor).validate()
    assert descriptor["variants"][0] == {"local_path": str(target.resolve()), "format": "hdr", "preferred": True}
    assert result["context"]["files"] == [str(target.resolve())]
    assert _tree(out) == ["studio_small_09_1k.hdr"]


def test_download_model_places_dependencies_beside_the_main_file(polyhaven, tmp_path) -> None:
    _serve_model(polyhaven)

    result = load_script("download_polyhaven_asset").main(
        asset_id="Barrel_01", output_dir=str(tmp_path), file_type="gltf", resolution="1k"
    )

    assert result["success"] is True, result
    assert _tree(tmp_path) == ["Barrel_01.bin", "Barrel_01_1k.gltf", "textures", "textures/Barrel_01_diff_1k.jpg"]
    descriptor = result["context"]["asset_descriptor"]
    AssetDescriptor.from_dict(descriptor).validate()
    assert descriptor["variants"][0]["local_path"] == str((tmp_path / "Barrel_01_1k.gltf").resolve())
    assert descriptor["extra"]["dependencies"] == [
        str((tmp_path / "Barrel_01.bin").resolve()),
        str((tmp_path / "textures" / "Barrel_01_diff_1k.jpg").resolve()),
    ]


def test_download_can_skip_dependencies(polyhaven, tmp_path) -> None:
    _serve_model(polyhaven)

    result = load_script("download_polyhaven_asset").main(
        asset_id="Barrel_01", output_dir=str(tmp_path), resolution="1k", include_dependencies=False
    )

    assert result["success"] is True, result
    assert _tree(tmp_path) == ["Barrel_01_1k.gltf"]
    assert polyhaven.requests == [f"{API}/files/Barrel_01", GLTF_URL]


def test_missing_variant_lists_what_is_available(polyhaven, tmp_path) -> None:
    polyhaven.add_json(f"{API}/files/studio_small_09", _hdri_files())

    result = load_script("download_polyhaven_asset").main(
        asset_id="studio_small_09", output_dir=str(tmp_path), file_type="hdr", resolution="16k"
    )

    _assert_failed(result)
    assert result["context"]["available_resolutions"] == ["1k"]
    assert "hdr" in result["context"]["available_file_types"]
    assert _tree(tmp_path) == []


def test_unknown_asset_is_reported_as_not_found(polyhaven, tmp_path) -> None:
    result = load_script("list_polyhaven_files").main(asset_id="no_such_asset")

    _assert_failed(result)
    assert result["error"] == "asset-not-found"


# ---------------------------------------------------------------------------
# HTTPS, host allowlist and redirects
# ---------------------------------------------------------------------------


@pytest.mark.parametrize(
    "url",
    [
        "http://dl.polyhaven.org/a.hdr",
        "file:///etc/passwd",
        "ftp://dl.polyhaven.org/a.hdr",
        "data:text/plain,hello",
        "https://evil.example/a.hdr",
        "https://dl.polyhaven.org@evil.example/a.hdr",
        "https://user:pw@dl.polyhaven.org/a.hdr",
        "https://dl.polyhaven.org:8443/a.hdr",
        "https://dl.polyhaven.org:notaport/a.hdr",
        "https://evil-dl.polyhaven.org/a.hdr",
        "https://dl.polyhaven.org.evil.example/a.hdr",
        "https://polyhaven.org/a.hdr",
        "https://api.polyhaven.com/a.hdr",
        "https://dl.polyhaven.org/a b.hdr",
        "https://dl.polyhaven.org/a\r\nHost: evil.example",
        "//dl.polyhaven.org/a.hdr",
        "",
        None,
    ],
)
def test_download_urls_must_be_https_on_an_allowed_host(url) -> None:
    polyhaven = load_script("_polyhaven")

    with pytest.raises(polyhaven.RefusedRequest):
        polyhaven.validate_url(url, polyhaven.ALLOWED_DOWNLOAD_HOSTS)


@pytest.mark.parametrize(
    "url",
    [
        "https://dl.polyhaven.org/file/a.hdr",
        "HTTPS://DL.POLYHAVEN.ORG/file/a.hdr",
        "https://dl.polyhaven.org:443/file/a.hdr",
        "https://dl.polyhaven.org./file/a.hdr",
        "https://cdn.polyhaven.org/file/a.hdr",
    ],
)
def test_download_urls_on_the_official_hosts_are_accepted(url) -> None:
    polyhaven = load_script("_polyhaven")

    assert polyhaven.validate_url(url, polyhaven.ALLOWED_DOWNLOAD_HOSTS) == url


def test_api_requests_only_go_to_the_api_host() -> None:
    polyhaven = load_script("_polyhaven")

    assert {"api.polyhaven.com"} == polyhaven.ALLOWED_API_HOSTS
    assert polyhaven.BASE_URL == "https://api.polyhaven.com"
    with pytest.raises(polyhaven.RefusedRequest):
        polyhaven.validate_url("https://dl.polyhaven.org/assets", polyhaven.ALLOWED_API_HOSTS)


def test_a_variant_url_off_the_allowlist_is_never_requested(polyhaven, tmp_path) -> None:
    polyhaven.add_json(f"{API}/files/studio_small_09", _hdri_files(url="https://evil.example/studio.hdr"))

    result = load_script("download_polyhaven_asset").main(
        asset_id="studio_small_09", output_dir=str(tmp_path / "out"), file_type="hdr", resolution="1k"
    )

    _assert_failed(result)
    assert result["error"] == "download-refused"
    assert polyhaven.requests == [f"{API}/files/studio_small_09"]
    assert not (tmp_path / "out").exists()


def test_a_dependency_url_off_the_allowlist_stops_before_any_download(polyhaven, tmp_path) -> None:
    include = {"Barrel_01.bin": {"url": "http://dl.polyhaven.org/Barrel_01.bin", "size": 6}}
    polyhaven.add_json(f"{API}/files/Barrel_01", _model_files(include))
    polyhaven.add(GLTF_URL, b'{"a":1}')

    result = load_script("download_polyhaven_asset").main(
        asset_id="Barrel_01", output_dir=str(tmp_path), resolution="1k"
    )

    _assert_failed(result)
    assert polyhaven.requests == [f"{API}/files/Barrel_01"]
    assert _tree(tmp_path) == []


@pytest.mark.parametrize(
    "location",
    [
        "http://127.0.0.1/steal",
        "https://evil.example/a.hdr",
        "https://dl.polyhaven.org@evil.example/a.hdr",
        "https://api.polyhaven.com/a.hdr",
        "file:///etc/passwd",
    ],
)
def test_redirects_are_checked_at_every_hop(polyhaven, tmp_path, location) -> None:
    polyhaven.add_json(f"{API}/files/studio_small_09", _hdri_files())
    polyhaven.redirect(HDR_URL, f"{DL}/HDRIs/hop.hdr")
    polyhaven.redirect(f"{DL}/HDRIs/hop.hdr", location)

    result = load_script("download_polyhaven_asset").main(
        asset_id="studio_small_09", output_dir=str(tmp_path), file_type="hdr", resolution="1k"
    )

    _assert_failed(result)
    assert polyhaven.requests == [f"{API}/files/studio_small_09", HDR_URL, f"{DL}/HDRIs/hop.hdr"]
    assert _tree(tmp_path) == []
    if not location.startswith("file:"):
        assert polyhaven.routes[f"{DL}/HDRIs/hop.hdr"]["body"].closed


def test_redirects_within_the_allowlist_are_followed(polyhaven, tmp_path) -> None:
    moved = "https://cdn.polyhaven.org/file/ph-assets/HDRIs/hdr/1k/studio_small_09_1k.hdr"
    polyhaven.add_json(f"{API}/files/studio_small_09", _hdri_files())
    polyhaven.redirect(HDR_URL, moved, status=301)
    polyhaven.add(moved, HDR_BYTES)

    result = load_script("download_polyhaven_asset").main(
        asset_id="studio_small_09", output_dir=str(tmp_path), file_type="hdr", resolution="1k"
    )

    assert result["success"] is True, result
    assert (tmp_path / "studio_small_09_1k.hdr").read_bytes() == HDR_BYTES


def test_more_than_three_redirects_are_refused(polyhaven, tmp_path) -> None:
    polyhaven.add_json(f"{API}/files/studio_small_09", _hdri_files())
    hops = [HDR_URL] + [f"{DL}/hop{index}.hdr" for index in range(1, 5)]
    for current, following in zip(hops, hops[1:]):
        polyhaven.redirect(current, following)
    polyhaven.add(hops[-1], HDR_BYTES)

    result = load_script("download_polyhaven_asset").main(
        asset_id="studio_small_09", output_dir=str(tmp_path), file_type="hdr", resolution="1k"
    )

    _assert_failed(result)
    assert hops[-1] not in polyhaven.requests
    assert _tree(tmp_path) == []


def test_api_redirects_may_not_leave_the_api_host(polyhaven) -> None:
    polyhaven.redirect(f"{API}/files/studio_small_09", "https://dl.polyhaven.org/files/studio_small_09")

    result = load_script("list_polyhaven_files").main(asset_id="studio_small_09")

    _assert_failed(result)
    assert polyhaven.requests == [f"{API}/files/studio_small_09"]


@pytest.mark.parametrize(
    "asset_id",
    ["../admin", "foo?bar=1", "foo/bar", "", "foo#frag", "foo%2e%2e", "foo bar", "a" * 129, None, 7, ["x"]],
)
def test_asset_ids_that_could_change_the_request_path_are_refused(polyhaven, tmp_path, asset_id) -> None:
    for name, kwargs in (
        ("list_polyhaven_files", {}),
        ("download_polyhaven_asset", {"output_dir": str(tmp_path / "out")}),
    ):
        _assert_failed(load_script(name).main(asset_id=asset_id, **kwargs))
    assert polyhaven.requests == []
    assert not (tmp_path / "out").exists()


# ---------------------------------------------------------------------------
# Paths
# ---------------------------------------------------------------------------


@pytest.mark.parametrize(
    "relative_name",
    [
        "../escape.hdr",
        "a/../../escape.hdr",
        "textures/../../escape.hdr",
        "/etc/passwd",
        "C:\\evil.hdr",
        "C:evil.hdr",
        "sub\\..\\evil.hdr",
        "//server/share/evil.hdr",
        "bad\x00name.hdr",
        "bad\nname.hdr",
        "./hidden/../x.hdr",
        "textures//double.jpg",
        ".polyhaven-x.part",
        "",
        "a" * 257,
    ],
)
def test_dependency_names_cannot_escape_the_output_dir(polyhaven, tmp_path, relative_name) -> None:
    out = tmp_path / "out"
    polyhaven.add_json(f"{API}/files/Barrel_01", _model_files({relative_name: {"url": BIN_URL, "size": 6}}))
    polyhaven.add(GLTF_URL, b'{"a":1}')
    polyhaven.add(BIN_URL, b"\x00\x01\x02\x03\x04\x05")

    result = load_script("download_polyhaven_asset").main(asset_id="Barrel_01", output_dir=str(out), resolution="1k")

    _assert_failed(result)
    assert result["error"] == "download-refused"
    assert polyhaven.requests == [f"{API}/files/Barrel_01"]
    assert _tree(tmp_path) == []


@pytest.mark.parametrize(
    "file_name", ["%2e%2e%2fescape.hdr", "..%2Fescape.hdr", "a%5c..%5cescape.hdr", "%2e%2e", "x%00.hdr", ""]
)
def test_file_names_taken_from_urls_are_decoded_then_checked(polyhaven, tmp_path, file_name) -> None:
    polyhaven.add_json(f"{API}/files/studio_small_09", _hdri_files(url=f"{DL}/HDRIs/{file_name}"))

    result = load_script("download_polyhaven_asset").main(
        asset_id="studio_small_09", output_dir=str(tmp_path / "out"), file_type="hdr", resolution="1k"
    )

    _assert_failed(result)
    assert polyhaven.requests == [f"{API}/files/studio_small_09"]
    assert _tree(tmp_path) == []


def test_query_strings_do_not_reach_the_file_name(polyhaven, tmp_path) -> None:
    url = HDR_URL + "?token=abc#frag"
    polyhaven.add_json(f"{API}/files/studio_small_09", _hdri_files(url=url))
    polyhaven.add(HDR_URL + "?token=abc", HDR_BYTES)

    result = load_script("download_polyhaven_asset").main(
        asset_id="studio_small_09", output_dir=str(tmp_path), file_type="hdr", resolution="1k"
    )

    assert result["success"] is True, result
    assert _tree(tmp_path) == ["studio_small_09_1k.hdr"]


def test_duplicate_targets_are_refused(polyhaven, tmp_path) -> None:
    include = {"Barrel_01_1k.gltf": {"url": BIN_URL, "size": 6}}
    polyhaven.add_json(f"{API}/files/Barrel_01", _model_files(include))

    result = load_script("download_polyhaven_asset").main(
        asset_id="Barrel_01", output_dir=str(tmp_path), resolution="1k"
    )

    _assert_failed(result)
    assert polyhaven.requests == [f"{API}/files/Barrel_01"]


@pytest.mark.parametrize("output_dir", ["relative/out", "", "   ", None, 5, "/abs/new/../out", "/abs/out/.."])
def test_output_dir_must_be_an_absolute_path(polyhaven, output_dir) -> None:
    result = load_script("download_polyhaven_asset").main(asset_id="Barrel_01", output_dir=output_dir)

    _assert_failed(result)
    assert result["error"] == "download-refused"
    assert polyhaven.requests == []


@pytest.mark.parametrize("below", ["", "deeper"])
def test_output_dir_under_a_regular_file_is_refused(polyhaven, tmp_path, below) -> None:
    _serve_model(polyhaven)
    blocker = tmp_path / "assets.txt"
    blocker.write_text("not a directory", encoding="utf-8")

    result = load_script("download_polyhaven_asset").main(
        asset_id="Barrel_01", output_dir=str(blocker / below if below else blocker), resolution="1k"
    )

    _assert_failed(result)
    assert result["error"] == "download-refused"
    assert _tree(tmp_path) == ["assets.txt"]


def test_output_dir_that_is_a_symlink_is_refused(polyhaven, tmp_path) -> None:
    _serve_model(polyhaven)
    real = tmp_path / "real"
    real.mkdir()
    link = tmp_path / "link"
    link.symlink_to(real, target_is_directory=True)

    result = load_script("download_polyhaven_asset").main(asset_id="Barrel_01", output_dir=str(link), resolution="1k")

    _assert_failed(result)
    assert _tree(real) == []


def test_output_dir_ancestor_cannot_redirect_outside_the_bound_project(polyhaven, tmp_path, monkeypatch) -> None:
    project = tmp_path / "project"
    outside = tmp_path / "outside"
    project.mkdir()
    outside.mkdir()
    (project / "linked").symlink_to(outside, target_is_directory=True)
    monkeypatch.setenv(ENV_START_PROJECT, str(project))
    _serve_model(polyhaven)

    result = load_script("download_polyhaven_asset").main(
        asset_id="Barrel_01", output_dir=str(project / "linked" / "assets"), resolution="1k"
    )

    _assert_failed(result)
    assert result["error"] == "download-refused"
    assert polyhaven.requests == []
    assert _tree(outside) == []


def test_download_requires_a_process_bound_to_a_project(polyhaven, tmp_path, monkeypatch) -> None:
    monkeypatch.delenv(ENV_START_PROJECT)

    result = load_script("download_polyhaven_asset").main(asset_id="Barrel_01", output_dir=str(tmp_path))

    _assert_failed(result)
    assert result["error"] == "download-refused"
    assert polyhaven.requests == []


def test_a_symlinked_intermediate_directory_is_refused(polyhaven, tmp_path) -> None:
    _serve_model(polyhaven)
    out = tmp_path / "out"
    outside = tmp_path / "outside"
    out.mkdir()
    outside.mkdir()
    (out / "textures").symlink_to(outside, target_is_directory=True)

    result = load_script("download_polyhaven_asset").main(asset_id="Barrel_01", output_dir=str(out), resolution="1k")

    _assert_failed(result)
    assert _tree(outside) == []
    assert _tree(out) == ["textures"]


def test_a_symlinked_target_file_is_refused_even_with_overwrite(polyhaven, tmp_path) -> None:
    polyhaven.add_json(f"{API}/files/studio_small_09", _hdri_files())
    polyhaven.add(HDR_URL, HDR_BYTES)
    victim = tmp_path / "victim.txt"
    victim.write_text("keep me", encoding="utf-8")
    out = tmp_path / "out"
    out.mkdir()
    (out / "studio_small_09_1k.hdr").symlink_to(victim)

    result = load_script("download_polyhaven_asset").main(
        asset_id="studio_small_09", output_dir=str(out), file_type="hdr", resolution="1k", overwrite=True
    )

    _assert_failed(result)
    assert victim.read_text(encoding="utf-8") == "keep me"
    assert (out / "studio_small_09_1k.hdr").is_symlink()


def test_existing_files_are_kept_unless_overwrite_is_requested(polyhaven, tmp_path) -> None:
    polyhaven.add_json(f"{API}/files/studio_small_09", _hdri_files())
    polyhaven.add(HDR_URL, HDR_BYTES)
    existing = tmp_path / "studio_small_09_1k.hdr"
    existing.write_bytes(b"user data")
    downloader = load_script("download_polyhaven_asset")
    kwargs = {"asset_id": "studio_small_09", "output_dir": str(tmp_path), "file_type": "hdr", "resolution": "1k"}

    refused = downloader.main(**kwargs)
    _assert_failed(refused)
    assert existing.read_bytes() == b"user data"
    assert HDR_URL not in polyhaven.requests

    replaced = downloader.main(overwrite=True, **kwargs)
    assert replaced["success"] is True, replaced
    assert existing.read_bytes() == HDR_BYTES
    assert _tree(tmp_path) == ["studio_small_09_1k.hdr"]


def test_a_failed_overwrite_restores_every_replaced_file(polyhaven, tmp_path, monkeypatch) -> None:
    _serve_model(polyhaven)
    originals = {
        "Barrel_01_1k.gltf": b"old gltf",
        "Barrel_01.bin": b"old bin",
        "textures/Barrel_01_diff_1k.jpg": b"old jpg",
    }
    for name, data in originals.items():
        (tmp_path / name).parent.mkdir(parents=True, exist_ok=True)
        (tmp_path / name).write_bytes(data)
    real_replace = Path.replace

    def failing_replace(self, target):
        if Path(target).name == "Barrel_01.bin" and self.name.endswith(".part"):
            raise OSError("file is locked")
        return real_replace(self, target)

    monkeypatch.setattr(Path, "replace", failing_replace)

    result = load_script("download_polyhaven_asset").main(
        asset_id="Barrel_01", output_dir=str(tmp_path), resolution="1k", overwrite=True
    )

    _assert_failed(result)
    assert {name: (tmp_path / name).read_bytes() for name in originals} == originals
    assert _tree(tmp_path) == ["Barrel_01.bin", "Barrel_01_1k.gltf", "textures", "textures/Barrel_01_diff_1k.jpg"]


@pytest.mark.parametrize("after", ["backup", "install"])
def test_interrupt_after_rename_rolls_download_back(polyhaven, tmp_path, monkeypatch, after) -> None:
    polyhaven.add_json(f"{API}/files/studio_small_09", _hdri_files())
    polyhaven.add(HDR_URL, HDR_BYTES)
    target = tmp_path / "studio_small_09_1k.hdr"
    overwrite = after == "backup"
    if overwrite:
        target.write_bytes(b"original")
    real_replace = Path.replace

    def interrupted_replace(self, destination):
        result = real_replace(self, destination)
        if (after == "backup" and result.suffix == ".bak") or (after == "install" and self.suffix == ".part"):
            raise KeyboardInterrupt
        return result

    monkeypatch.setattr(Path, "replace", interrupted_replace)
    result = load_script("download_polyhaven_asset").main(
        asset_id="studio_small_09", output_dir=str(tmp_path), file_type="hdr", resolution="1k", overwrite=overwrite
    )

    _assert_failed(result)
    assert _tree(tmp_path) == ([target.name] if overwrite else [])
    if overwrite:
        assert target.read_bytes() == b"original"


def test_backup_cleanup_failure_keeps_download_successful(polyhaven, tmp_path, monkeypatch, caplog) -> None:
    polyhaven.add_json(f"{API}/files/studio_small_09", _hdri_files())
    polyhaven.add(HDR_URL, HDR_BYTES)
    target = tmp_path / "studio_small_09_1k.hdr"
    target.write_bytes(b"original")
    real_unlink = Path.unlink

    def deny_backup_unlink(self, *args, **kwargs):
        if self.suffix == ".bak":
            raise PermissionError("backup is read-only")
        return real_unlink(self, *args, **kwargs)

    monkeypatch.setattr(Path, "unlink", deny_backup_unlink)
    result = load_script("download_polyhaven_asset").main(
        asset_id="studio_small_09", output_dir=str(tmp_path), file_type="hdr", resolution="1k", overwrite=True
    )

    assert result["success"] is True, result
    assert result["context"]["files"] == [str(target.resolve())]
    assert target.read_bytes() == HDR_BYTES
    (backup,) = tmp_path.glob(".polyhaven-*.bak")
    assert backup.read_bytes() == b"original"
    assert "Could not remove obsolete Poly Haven backup" in caplog.text


def test_stale_partial_files_from_a_killed_call_are_swept(polyhaven, tmp_path) -> None:
    _serve_model(polyhaven)
    (tmp_path / "textures").mkdir()
    prefix = load_script("_polyhaven")._partial_prefix
    model = tmp_path / "Barrel_01_1k.gltf"
    texture = tmp_path / "textures" / "Barrel_01_diff_1k.jpg"
    stale = [target.with_name(f"{prefix(target)}0123456789abcdef.part") for target in (model, texture)]
    fresh = model.with_name(f"{prefix(model)}aaaaaaaaaaaaaaaa.part")
    unrelated = [
        tmp_path / ".polyhaven-notes.part",
        tmp_path / ".polyhaven-0123456789abcdef.part",
        tmp_path / f"{prefix(model)}not-a-random-id.part",
        tmp_path / f"{prefix(tmp_path / 'other.gltf')}0123456789abcdef.part",
    ]
    for path in [*stale, fresh, *unrelated]:
        path.write_bytes(b"partial")
    old = time.time() - 3600
    for path in [*stale, *unrelated]:
        os.utime(path, (old, old))

    result = load_script("download_polyhaven_asset").main(
        asset_id="Barrel_01", output_dir=str(tmp_path), resolution="1k"
    )

    assert result["success"] is True, result
    assert not any(path.exists() for path in stale)
    assert fresh.exists()
    assert all(path.read_bytes() == b"partial" for path in unrelated)


# ---------------------------------------------------------------------------
# Size limits and interrupted downloads
# ---------------------------------------------------------------------------


def test_documented_size_limits() -> None:
    polyhaven = load_script("_polyhaven")

    assert polyhaven.MAX_FILE_BYTES == 256 * 1024 * 1024
    assert polyhaven.MAX_TOTAL_DOWNLOAD_BYTES == 512 * 1024 * 1024
    assert polyhaven.MAX_API_JSON_BYTES == 16 * 1024 * 1024
    assert polyhaven.MAX_REDIRECTS == 3


def _limited_downloader(monkeypatch, **limits):
    downloader = load_script("download_polyhaven_asset")
    for name, value in limits.items():
        monkeypatch.setattr(downloader.polyhaven, name, value)
    monkeypatch.setattr(downloader.polyhaven, "DOWNLOAD_CHUNK_BYTES", 16)
    return downloader


def test_a_declared_content_length_over_the_limit_is_refused_before_reading(polyhaven, tmp_path, monkeypatch) -> None:
    downloader = _limited_downloader(monkeypatch, MAX_FILE_BYTES=100)
    polyhaven.add_json(f"{API}/files/studio_small_09", _hdri_files(size=50))
    body = polyhaven.add(HDR_URL, b"x" * 50, content_length=10_000)

    result = downloader.main(asset_id="studio_small_09", output_dir=str(tmp_path), file_type="hdr", resolution="1k")

    _assert_failed(result)
    assert result["error"] == "download-refused"
    assert body.reads == 0
    assert _tree(tmp_path) == []


def test_a_stream_without_length_is_cut_off_at_the_limit(polyhaven, tmp_path, monkeypatch) -> None:
    downloader = _limited_downloader(monkeypatch, MAX_FILE_BYTES=100)
    polyhaven.add_json(f"{API}/files/studio_small_09", _hdri_files(size=50))
    body = polyhaven.add(HDR_URL, b"x" * 10_000, content_length=None)

    result = downloader.main(asset_id="studio_small_09", output_dir=str(tmp_path), file_type="hdr", resolution="1k")

    _assert_failed(result)
    assert result["error"] == "download-refused"
    assert body.reads <= 100 // 16 + 2
    assert _tree(tmp_path) == []


def test_a_size_reported_by_the_api_over_the_limit_is_refused_before_downloading(
    polyhaven, tmp_path, monkeypatch
) -> None:
    downloader = _limited_downloader(monkeypatch, MAX_FILE_BYTES=100)
    polyhaven.add_json(f"{API}/files/studio_small_09", _hdri_files(size=101))
    polyhaven.add(HDR_URL, b"x" * 50)

    result = downloader.main(asset_id="studio_small_09", output_dir=str(tmp_path), file_type="hdr", resolution="1k")

    _assert_failed(result)
    assert polyhaven.requests == [f"{API}/files/studio_small_09"]


def test_dependencies_together_may_not_exceed_the_per_call_limit(polyhaven, tmp_path, monkeypatch) -> None:
    downloader = _limited_downloader(monkeypatch, MAX_FILE_BYTES=100, MAX_TOTAL_DOWNLOAD_BYTES=150)
    include = {
        "a.bin": {"url": f"{DL}/a.bin"},
        "textures/b.jpg": {"url": f"{DL}/b.jpg"},
    }
    polyhaven.add_json(f"{API}/files/Barrel_01", _model_files(include))
    polyhaven.add(GLTF_URL, b"g" * 60, content_length=None)
    polyhaven.add(f"{DL}/a.bin", b"a" * 60, content_length=None)
    polyhaven.add(f"{DL}/b.jpg", b"b" * 60, content_length=None)

    result = downloader.main(asset_id="Barrel_01", output_dir=str(tmp_path), resolution="1k")

    _assert_failed(result)
    assert result["error"] == "download-refused"
    assert _tree(tmp_path) == []


def test_declared_sizes_over_the_per_call_limit_are_refused_up_front(polyhaven, tmp_path, monkeypatch) -> None:
    downloader = _limited_downloader(monkeypatch, MAX_FILE_BYTES=100, MAX_TOTAL_DOWNLOAD_BYTES=150)
    include = {"a.bin": {"url": f"{DL}/a.bin", "size": 90}, "b.bin": {"url": f"{DL}/b.bin", "size": 90}}
    polyhaven.add_json(f"{API}/files/Barrel_01", _model_files(include))

    result = downloader.main(asset_id="Barrel_01", output_dir=str(tmp_path), resolution="1k")

    _assert_failed(result)
    assert polyhaven.requests == [f"{API}/files/Barrel_01"]


def test_api_responses_over_the_json_limit_are_refused(polyhaven, monkeypatch) -> None:
    search = load_script("search_polyhaven_assets")
    monkeypatch.setattr(search.polyhaven, "MAX_API_JSON_BYTES", 64)
    monkeypatch.setattr(search.polyhaven, "DOWNLOAD_CHUNK_BYTES", 16)
    payload = json.dumps({f"asset_{index}": {"name": "x"} for index in range(20)}).encode("utf-8")
    polyhaven.add(f"{API}/assets?t=hdris", payload, content_length=None)

    _assert_failed(search.main())

    polyhaven.add(f"{API}/assets?t=hdris", payload)
    _assert_failed(search.main())


@pytest.mark.parametrize(
    "failure",
    [
        {"fail_after": 100, "exc": TimeoutError("timed out")},
        {"fail_after": 100, "exc": OSError("connection reset")},
        {"fail_after": 100, "exc": None, "short": True},
    ],
    ids=["timeout", "reset", "short-read"],
)
def test_an_interrupted_download_leaves_no_partial_files(polyhaven, tmp_path, failure) -> None:
    polyhaven.add_json(f"{API}/files/studio_small_09", _hdri_files())
    if failure.get("short"):
        polyhaven.add(HDR_URL, HDR_BYTES[:100], content_length=len(HDR_BYTES))
    else:
        polyhaven.add(HDR_URL, HDR_BYTES, fail_after=failure["fail_after"], exc=failure["exc"])
    out = tmp_path / "new" / "assets"

    result = load_script("download_polyhaven_asset").main(
        asset_id="studio_small_09", output_dir=str(out), file_type="hdr", resolution="1k"
    )

    _assert_failed(result)
    assert _tree(tmp_path) == []


def test_a_failed_dependency_removes_the_files_already_fetched(polyhaven, tmp_path) -> None:
    polyhaven.add_json(f"{API}/files/Barrel_01", _model_files())
    polyhaven.add(GLTF_URL, b'{"a":1}')
    polyhaven.add(BIN_URL, b"\x00\x01\x02\x03\x04\x05")
    polyhaven.add(DIFF_URL, b"\xff\xd8\xff\xd9", fail_after=2, exc=TimeoutError("timed out"))
    (tmp_path / "keep.txt").write_text("user file", encoding="utf-8")

    result = load_script("download_polyhaven_asset").main(
        asset_id="Barrel_01", output_dir=str(tmp_path), resolution="1k"
    )

    _assert_failed(result)
    assert polyhaven.requests[-1] == DIFF_URL
    assert _tree(tmp_path) == ["keep.txt"]


def test_an_interrupt_mid_stream_still_cleans_up(polyhaven, tmp_path) -> None:
    polyhaven.add_json(f"{API}/files/studio_small_09", _hdri_files())
    polyhaven.add(HDR_URL, HDR_BYTES, fail_after=100, exc=KeyboardInterrupt())

    result = load_script("download_polyhaven_asset").main(
        asset_id="studio_small_09", output_dir=str(tmp_path), file_type="hdr", resolution="1k"
    )

    _assert_failed(result)
    assert _tree(tmp_path) == []


def test_parent_replacement_aborts_commit_and_preserves_replacement_directory(polyhaven, tmp_path, monkeypatch) -> None:
    _serve_model(polyhaven)
    textures = tmp_path / "textures"
    textures.mkdir()
    original_parent = tmp_path / "moved-textures"
    stream = polyhaven.routes[DIFF_URL]["body"]
    read = stream.read

    def read_after_move(size):
        if stream.reads == 0:
            textures.rename(original_parent)
            textures.mkdir()
            (textures / "keep.txt").write_bytes(b"unrelated")
        return read(size)

    monkeypatch.setattr(stream, "read", read_after_move)
    result = load_script("download_polyhaven_asset").main(
        asset_id="Barrel_01", output_dir=str(tmp_path), resolution="1k"
    )

    _assert_failed(result)
    assert result["error"] == "download-refused"
    assert "changed before writing" in result["context"]["reason"]
    assert _tree(textures) == ["keep.txt"]
    assert not (tmp_path / "Barrel_01_1k.gltf").exists()
    assert not (tmp_path / "Barrel_01.bin").exists()
    assert list(tmp_path.glob(".polyhaven-*.part")) == []
    if {os.rename, os.stat, os.unlink} <= os.supports_dir_fd:
        assert _tree(original_parent) == []


@pytest.mark.parametrize("stop", ["cancel", "deadline"])
def test_download_checks_for_stop_after_a_blocking_read(polyhaven, tmp_path, monkeypatch, stop) -> None:
    polyhaven.add_json(f"{API}/files/studio_small_09", _hdri_files())
    stream = polyhaven.add(HDR_URL, HDR_BYTES)
    downloader = load_script("download_polyhaven_asset")
    clock = 0.0
    monkeypatch.setattr(downloader.polyhaven, "monotonic", lambda: clock)
    token = CancelToken()
    read = stream.read

    def interrupted_read(size):
        nonlocal clock
        chunk = read(min(size, 1024))
        if stream.reads == 2:
            if stop == "cancel":
                token.cancel()
            else:
                clock = 121.0
        return chunk

    monkeypatch.setattr(stream, "read", interrupted_read)
    reset = set_cancel_token(token)
    try:
        result = downloader.main(
            asset_id="studio_small_09", output_dir=str(tmp_path / "new"), file_type="hdr", resolution="1k"
        )
    finally:
        reset_cancel_token(reset)

    _assert_failed(result)
    assert stream.reads == 2
    assert _tree(tmp_path) == []


# ---------------------------------------------------------------------------
# Dispatch
# ---------------------------------------------------------------------------


def test_run_skill_script_downloads_through_the_same_checks(polyhaven, tmp_path) -> None:
    polyhaven.add_json(f"{API}/files/studio_small_09", _hdri_files())
    polyhaven.add(HDR_URL, HDR_BYTES)
    script = str(SCRIPTS / "download_polyhaven_asset.py")
    params = {"asset_id": "studio_small_09", "output_dir": str(tmp_path), "file_type": "hdr", "resolution": "1k"}

    result = run_skill_script(script, params)
    assert result["success"] is True, result
    assert (tmp_path / "studio_small_09_1k.hdr").read_bytes() == HDR_BYTES

    refused = run_skill_script(script, {**params, "asset_id": "../admin"})
    assert refused["success"] is False


def _mcp_call(client: McpClient, name: str, **arguments: Any) -> dict[str, Any]:
    _, reply = client.post(
        {"jsonrpc": "2.0", "id": name, "method": "tools/call", "params": {"name": name, "arguments": arguments}}
    )
    assert not reply["result"]["isError"], reply
    return reply["result"]["structuredContent"]


def _download_job_result(client: McpClient, **arguments: Any) -> dict[str, Any]:
    job_id = _mcp_call(client, DOWNLOAD_TOOL, **arguments)["job_id"]
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline:
        job = _mcp_call(client, "jobs_get_status", job_id=job_id, include_result=True)
        if job["status"] in {"completed", "failed", "cancelled", "interrupted"}:
            assert job["status"] == "completed", job
            return job["result"]
        time.sleep(0.01)
    pytest.fail("Poly Haven download job did not finish")


def test_reused_instance_download_uses_only_its_registered_project(polyhaven, tmp_path, monkeypatch) -> None:
    monkeypatch.delenv(ENV_START_PROJECT)
    polyhaven.add_json(f"{API}/files/studio_small_09", _hdri_files())
    polyhaven.add(HDR_URL, HDR_BYTES)
    registry = tmp_path / "registry"
    registry.mkdir()
    project = tmp_path / "project"
    project.mkdir()
    other_project = tmp_path / "other"
    other_project.mkdir()
    owner = SimpleNamespace(
        instance_id="existing-test-instance",
        _config=SimpleNamespace(registry_dir=str(registry)),
        _dcc_name="python",
        _dcc_pid=os.getpid(),
        _dcc_window_handle=None,
        _dcc_window_title=None,
    )
    (registry / "services.json").write_text(
        json.dumps(
            [
                {"instance_id": "neighbour", "metadata": {"meshy_dcc_project": str(other_project)}},
                {"instance_id": owner.instance_id, "metadata": {"meshy_dcc_project": str(project)}},
            ]
        ),
        encoding="utf-8",
    )
    config = meshy_dcc_core.McpHttpConfig(port=0)
    config.gateway_port = 0
    server = meshy_dcc_core.create_skill_server("python", config)
    executor = ExecutionBridgeBinder(owner)._with_adapter_context(
        meshy_dcc_core.HostExecutionBridge().as_inprocess_executor()
    )
    server.set_in_process_executor(executor)
    server.discover(extra_paths=[str(SKILL_DIR)])
    server.load_skill("polyhaven-assets")

    with server.start() as handle:
        polyhaven.loopback_mcp_url = handle.mcp_url()
        client = McpClient(polyhaven.loopback_mcp_url)
        args = {"asset_id": "studio_small_09", "file_type": "hdr", "resolution": "1k"}
        result = _download_job_result(client, output_dir=str(project / "assets"), **args)
        assert result["success"] is True, result
        assert (project / "assets" / "studio_small_09_1k.hdr").read_bytes() == HDR_BYTES

        refused = _download_job_result(
            client,
            output_dir=str(other_project),
            registered_project=str(other_project),
            trusted_adapter_scope={"project_root": str(other_project)},
            **args,
        )
        assert refused["error"] == "download-refused", refused
        assert _tree(other_project) == []
        assert polyhaven.requests == [f"{API}/files/studio_small_09", HDR_URL]


def test_a_refused_call_run_as_a_program_exits_1_without_a_request(tmp_path) -> None:
    script = SCRIPTS / "download_polyhaven_asset.py"
    params = {"asset_id": "../admin", "output_dir": str(tmp_path / "out")}
    env = {
        **os.environ,
        "HOME": str(tmp_path),
        "PYTHONIOENCODING": "utf-8",
        "PYTHONPATH": os.pathsep.join(filter(None, [str(REPO_ROOT / "python"), os.environ.get("PYTHONPATH")])),
        # Nothing listens here, so a request that slipped past the checks fails locally.
        "HTTPS_PROXY": "http://127.0.0.1:9",
        "https_proxy": "http://127.0.0.1:9",
        "NO_PROXY": "",
        "no_proxy": "",
    }

    completed = subprocess.run(
        [sys.executable, str(script)],
        input=json.dumps(params),
        capture_output=True,
        text=True,
        env=env,
        timeout=120,
        check=False,
    )

    assert completed.returncode == 1, completed.stderr
    result = json.loads(completed.stdout)
    assert result["success"] is False
    assert not (tmp_path / "out").exists()


# ---------------------------------------------------------------------------
# Optional live check against the real service
# ---------------------------------------------------------------------------


@pytest.mark.skipif(os.environ.get("MESHY_DCC_LIVE_POLYHAVEN") != "1", reason="set MESHY_DCC_LIVE_POLYHAVEN=1")
def test_live_search_and_small_hdri_download(tmp_path) -> None:
    search = load_script("search_polyhaven_assets").main(query="studio", limit=3)
    assert search["success"] is True, search
    assert search["context"]["assets"], search

    files = load_script("list_polyhaven_files").main(asset_id="studio_small_09", include_raw=True)
    assert files["success"] is True, files
    assert "1k" in files["context"]["files"]["hdr"], files

    result = load_script("download_polyhaven_asset").main(
        asset_id="studio_small_09", output_dir=str(tmp_path), file_type="hdr", resolution="1k"
    )
    assert result["success"] is True, result
    hdr = Path(result["context"]["asset_descriptor"]["variants"][0]["local_path"])
    assert hdr.read_bytes().startswith(b"#?")
    assert urllib.parse.urlsplit(files["context"]["raw"]["hdri"]["1k"]["hdr"]["url"]).hostname == "dl.polyhaven.org"
