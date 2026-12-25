"""Release update-manifest component contracts."""

from __future__ import annotations

import hashlib
import json
from pathlib import Path
import re
import subprocess
import sys

import pytest

SCRIPT = Path(__file__).resolve().parents[1] / "scripts" / "release" / "generate_update_manifest.py"


def _run(tmp_path: Path, platform: str, *extra: str, include_server: bool = False) -> subprocess.CompletedProcess[str]:
    (tmp_path / "cli").write_bytes(b"cli")
    command = [
        sys.executable,
        str(SCRIPT),
        "--version",
        "1.2.3",
        "--platform",
        platform,
        "--cli-bin",
        str(tmp_path / "cli"),
        "--out-dir",
        str(tmp_path / "dist"),
    ]
    if include_server:
        (tmp_path / "server").write_bytes(b"server")
        command.extend(["--server-bin", str(tmp_path / "server")])
    command.extend(extra)
    return subprocess.run(command, capture_output=True, text=True, check=False)


@pytest.mark.parametrize(
    ("platform", "label", "ext"),
    [
        ("macos-arm64", "macos-arm64", ""),
        ("windows-x86_64", "windows-x64", ".exe"),
        ("linux-x86_64", "linux-x64", ""),
    ],
)
def test_cdn_manifest_uses_cdn_names_in_a_version_dir(tmp_path: Path, platform: str, label: str, ext: str) -> None:
    result = _run(tmp_path, platform)
    assert result.returncode == 0, result.stderr
    dist = tmp_path / "dist"
    manifest = json.loads((dist / f"meshy-dcc-update-manifest-{label}.json").read_text())
    assert set(manifest) == {"meshy-dcc", "meshy-dcc-server"}
    asset = f"meshy-dcc-{label}{ext}"
    assert manifest["meshy-dcc"]["url"] == f"https://cdn.meshy.ai/meshy-dcc-core/v1-2-3/{asset}"
    assert manifest["meshy-dcc"]["mirrors"] == [
        f"https://cdn.meshy.cn/meshy-dcc-core/v1-2-3/{asset}",
        f"https://github.com/meshy-dev/meshy-dcc-core/releases/download/v1.2.3/meshy-dcc-{platform}{ext}",
    ]
    assert re.fullmatch(r"[a-z0-9-]+(\.[a-z0-9]+)?", asset)
    assert manifest["meshy-dcc"]["sha256"] == hashlib.sha256(b"cli").hexdigest()
    assert (dist / asset).read_bytes() == b"cli"
    # Transitional compatibility alias points at the exact same Multi-Call
    # binary without writing a duplicate server asset file.
    assert manifest["meshy-dcc-server"] == manifest["meshy-dcc"]
    assert not (dist / f"meshy-dcc-server-{label}{ext}").exists()


def test_no_server_compat_alias_omits_legacy_server_entry(tmp_path: Path) -> None:
    result = _run(tmp_path, "macos-arm64", "--no-server-compat-alias")
    assert result.returncode == 0, result.stderr
    manifest = json.loads((tmp_path / "dist" / "meshy-dcc-update-manifest-macos-arm64.json").read_text())
    assert set(manifest) == {"meshy-dcc"}


def test_optional_legacy_server_bin_is_still_supported(tmp_path: Path) -> None:
    result = _run(tmp_path, "macos-arm64", include_server=True)
    assert result.returncode == 0, result.stderr
    manifest = json.loads((tmp_path / "dist" / "meshy-dcc-update-manifest-macos-arm64.json").read_text())
    assert set(manifest) == {"meshy-dcc", "meshy-dcc-server"}
    assert manifest["meshy-dcc-server"]["sha256"] == hashlib.sha256(b"server").hexdigest()


def test_unpublished_platforms_are_refused(tmp_path: Path) -> None:
    result = _run(tmp_path, "macos-universal2")
    assert result.returncode != 0


def test_github_manifest_points_at_the_github_release(tmp_path: Path) -> None:
    result = _run(tmp_path, "macos-arm64", "--source", "github")
    assert result.returncode == 0, result.stderr
    manifest = json.loads((tmp_path / "dist" / "meshy-dcc-update-manifest-macos-arm64.json").read_text())
    assert manifest["meshy-dcc"]["url"] == (
        "https://github.com/meshy-dev/meshy-dcc-core/releases/download/v1.2.3/meshy-dcc-macos-arm64"
    )


@pytest.mark.parametrize(
    ("platform", "asset"),
    [("windows-x86_64", "meshy-dcc-windows-x86_64.exe"), ("linux-x86_64", "meshy-dcc-linux-x86_64")],
)
def test_github_keeps_the_release_platform_name(tmp_path: Path, platform: str, asset: str) -> None:
    result = _run(tmp_path, platform, "--source", "github")
    assert result.returncode == 0, result.stderr
    manifest = json.loads((tmp_path / "dist" / f"meshy-dcc-update-manifest-{platform}.json").read_text())
    assert manifest["meshy-dcc"]["url"].endswith(f"/v1.2.3/{asset}")


@pytest.mark.parametrize(("source", "url_end"), [
    ("cdn", "/v1-2-3/meshy-dcc-launcher-windows-x64.exe"),
    ("github", "/v1.2.3/meshy-dcc-launcher-windows-x86_64.exe"),
])
def test_windows_lists_the_launcher_when_given(tmp_path: Path, source: str, url_end: str) -> None:
    (tmp_path / "launcher").write_bytes(b"launcher")
    result = _run(tmp_path, "windows-x86_64", "--source", source, "--launcher-bin", str(tmp_path / "launcher"))
    assert result.returncode == 0, result.stderr
    label = "windows-x64" if source == "cdn" else "windows-x86_64"
    manifest = json.loads((tmp_path / "dist" / f"meshy-dcc-update-manifest-{label}.json").read_text())
    assert set(manifest) == {"meshy-dcc", "meshy-dcc-server", "meshy-dcc-launcher"}
    assert manifest["meshy-dcc-server"] == manifest["meshy-dcc"]
    assert manifest["meshy-dcc-launcher"]["url"].endswith(url_end)
    assert manifest["meshy-dcc-launcher"]["sha256"] == hashlib.sha256(b"launcher").hexdigest()


@pytest.mark.parametrize("platform", ["macos-arm64", "linux-x86_64"])
def test_the_launcher_is_for_windows_only(tmp_path: Path, platform: str) -> None:
    (tmp_path / "launcher").write_bytes(b"launcher")
    result = _run(tmp_path, platform, "--launcher-bin", str(tmp_path / "launcher"))
    assert result.returncode != 0
