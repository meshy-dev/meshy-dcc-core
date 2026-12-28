"""npm packaging: a launcher package plus one binary package per platform."""

from __future__ import annotations

import json
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tarfile

import pytest

SCRIPT = Path(__file__).resolve().parents[1] / "scripts" / "release" / "build_npm_packages.py"


def _members(tarball: Path) -> dict[str, tarfile.TarInfo]:
    with tarfile.open(tarball) as archive:
        return {member.name: member for member in archive.getmembers()}


def _json(tarball: Path, name: str) -> dict:
    with tarfile.open(tarball) as archive:
        return json.load(archive.extractfile(f"package/{name}"))


@pytest.mark.skipif(shutil.which("npm") is None, reason="npm is unavailable")
def test_packages_pin_platform_binaries_and_leave_upgrades_to_npm(tmp_path: Path) -> None:
    mac, win, linux = tmp_path / "mac", tmp_path / "win", tmp_path / "linux"
    for directory, binary in ((mac, "meshy-dcc"), (win, "meshy-dcc.exe"), (linux, "meshy-dcc")):
        directory.mkdir()
        (directory / binary).write_bytes(directory.name.encode())
    out = tmp_path / "out"
    subprocess.run(
        [sys.executable, str(SCRIPT), "--version", "1.2.3", "--out", str(out),
         "--macos-arm64", str(mac), "--windows-x86_64", str(win), "--linux-x86_64", str(linux)],
        check=True,
        capture_output=True,
    )

    main = out / "meshy-dcc-1.2.3.tgz"
    manifest = _json(main, "package.json")
    assert manifest["bin"] == {"meshy-dcc": "bin/meshy-dcc.js"}
    assert manifest["optionalDependencies"] == {
        "@meshy-ai/meshy-dcc-darwin-arm64": "1.2.3",
        "@meshy-ai/meshy-dcc-win32-x64": "1.2.3",
        "@meshy-ai/meshy-dcc-linux-x64": "1.2.3",
    }
    # The launcher looks for exactly the packages npm installs with it.
    with tarfile.open(main) as archive:
        launcher = archive.extractfile("package/bin/meshy-dcc.js").read().decode()
    table = dict(re.findall(r'"(\w+ \w+)": "(@meshy-ai/[\w-]+)"', launcher))
    assert set(table.values()) == set(manifest["optionalDependencies"])
    for tarball in out.glob("meshy-ai-*.tgz"):
        package = _json(tarball, "package.json")
        assert table[f"{package['os'][0]} {package['cpu'][0]}"] == package["name"]

    darwin = out / "meshy-ai-meshy-dcc-darwin-arm64-1.2.3.tgz"
    assert _json(darwin, "package.json")["os"] == ["darwin"]
    assert _json(darwin, "package.json")["cpu"] == ["arm64"]
    assert _json(darwin, "bin/meshy-dcc.package-manager.json")["manager"] == "npm"
    members = _members(darwin)
    assert members["package/bin/meshy-dcc"].mode & 0o111
    assert "package/bin/meshy-dcc-server" not in members
    assert "package/NOTICE" in members

    linux_members = _members(out / "meshy-ai-meshy-dcc-linux-x64-1.2.3.tgz")
    assert linux_members["package/bin/meshy-dcc"].mode & 0o111

    win32 = out / "meshy-ai-meshy-dcc-win32-x64-1.2.3.tgz"
    win_members = _members(win32)
    assert "package/bin/meshy-dcc.exe" in win_members
    assert "package/bin/meshy-dcc-server.exe" not in win_members
