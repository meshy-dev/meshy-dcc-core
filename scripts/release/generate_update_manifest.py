#!/usr/bin/env python3
"""Generate one platform's release files for the Meshy release channel.

Writes, into ``--out-dir``:

- ``meshy-dcc-<platform>[.exe]`` (the Multi-Call desktop binary; optional
  legacy ``meshy-dcc-server-<platform>[.exe]`` only when ``--server-bin`` is
  passed), and on Windows ``meshy-dcc-launcher-<platform>.exe``
  (``--launcher-bin``), which ``install.ps1`` installs so links and the startup
  entry open no console;
- ``meshy-dcc-update-manifest-<platform>.json``, mapping each binary to its
  version, download URL and SHA-256.

The same binaries go to two places, each with its own manifest (``--source``):

- the GitHub Release, under the names above;
- the Meshy CDN, under ``meshy-dcc-core/<version dir>/`` with names that follow
  the CDN naming rules (lowercase letters, digits and hyphens): the version dir
  is ``v0-2-0`` for 0.2.0, and ``windows-x86_64`` becomes ``windows-x64``,
  ``linux-x86_64`` ``linux-x64``.
  Nothing on the CDN is ever overwritten, so there is no ``latest/``; the
  uncached ``latest.txt`` names the latest version.

The installers try the CDN first and the GitHub Release when the CDN is
unreachable, and accept only the URLs written here for that source. Each CDN
manifest entry also lists ``mirrors`` (the same bytes on cdn.meshy.cn and the
GitHub Release), which the gateway self-update tries when cdn.meshy.ai cannot
be reached.
"""

from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path
import re
import shutil

CDN = "https://cdn.meshy.ai/meshy-dcc-core"
CDN_CN = "https://cdn.meshy.cn/meshy-dcc-core"
GITHUB = "https://github.com/meshy-dev/meshy-dcc-core/releases/download"
SOURCES = ("cdn", "github")
# Each release platform and its name on the CDN.
CDN_PLATFORM = {"macos-arm64": "macos-arm64", "windows-x86_64": "windows-x64", "linux-x86_64": "linux-x64"}
PLATFORMS = tuple(CDN_PLATFORM)


def cdn_version_dir(version: str) -> str:
    """``0.2.0`` -> ``v0-2-0``: CDN keys allow only lowercase letters, digits and hyphens."""
    return "v" + re.sub(r"[^0-9a-z]+", "-", version.lower())


def generate(
    *,
    version: str,
    platform: str,
    binaries: dict[str, Path],
    out_dir: Path,
    source: str = "cdn",
    server_compat_alias: bool = True,
) -> Path:
    if platform not in PLATFORMS:
        raise SystemExit(f"unsupported platform {platform!r}; expected one of {', '.join(PLATFORMS)}")
    ext = ".exe" if platform.startswith("windows") else ""
    if source == "cdn":
        label, base = CDN_PLATFORM[platform], f"{CDN}/{cdn_version_dir(version)}"
    else:
        label, base = platform, f"{GITHUB}/v{version}"
    out_dir.mkdir(parents=True, exist_ok=True)
    manifest = {}
    for name, path in binaries.items():
        if not path.is_file():
            raise SystemExit(f"binary not found for {name}: {path}")
        asset = f"{name}-{label}{ext}"
        shutil.copyfile(path, out_dir / asset)
        manifest[name] = {
            "version": version,
            "url": f"{base}/{asset}",
            "sha256": hashlib.sha256((out_dir / asset).read_bytes()).hexdigest(),
            "release_notes": None,
        }
        if source == "cdn":
            manifest[name]["mirrors"] = [
                f"{CDN_CN}{manifest[name]['url'][len(CDN):]}",
                f"{GITHUB}/v{version}/{name}-{platform}{ext}",
            ]
    # Transitional compatibility alias for older dual-binary clients (0.3.x):
    # `meshy-dcc-server` points at the exact same Multi-Call `meshy-dcc` asset
    # URL and SHA-256 (no duplicate binary is copied or uploaded). Because the
    # Multi-Call binary supports `argv[0] == "meshy-dcc-server"`, legacy
    # `update apply` upgrades both slots cleanly and restarts onto the new build.
    if server_compat_alias and "meshy-dcc-server" not in manifest and "meshy-dcc" in manifest:
        entry = dict(manifest["meshy-dcc"])
        if "mirrors" in entry:
            entry["mirrors"] = list(entry["mirrors"])
        manifest["meshy-dcc-server"] = entry
    manifest_path = out_dir / f"meshy-dcc-update-manifest-{label}.json"
    # Bytes, not text: Path.write_text() would write CRLF on Windows, and the
    # manifest is signed and compared as published bytes.
    manifest_path.write_bytes((json.dumps(manifest, indent=2) + "\n").encode("utf-8"))
    return manifest_path


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--version", required=True)
    parser.add_argument("--platform", required=True, choices=PLATFORMS)
    parser.add_argument("--cli-bin", type=Path, required=True)
    parser.add_argument(
        "--server-bin",
        type=Path,
        default=None,
        help="Optional legacy standalone meshy-dcc-server binary (omitted in Multi-Call releases)",
    )
    parser.add_argument(
        "--no-server-compat-alias",
        action="store_true",
        help="Omit the transitional meshy-dcc-server compatibility alias entry in single-binary manifests",
    )
    parser.add_argument("--out-dir", type=Path, required=True)
    parser.add_argument("--launcher-bin", type=Path, help="Windows only: meshy-dcc-launcher.exe")
    parser.add_argument("--source", choices=SOURCES, default="cdn")
    args = parser.parse_args()
    binaries = {"meshy-dcc": args.cli_bin}
    if args.server_bin is not None:
        binaries["meshy-dcc-server"] = args.server_bin
    if args.launcher_bin is not None:
        if not args.platform.startswith("windows"):
            parser.error("--launcher-bin is for Windows only")
        binaries["meshy-dcc-launcher"] = args.launcher_bin
    path = generate(
        version=args.version,
        platform=args.platform,
        binaries=binaries,
        out_dir=args.out_dir,
        source=args.source,
        server_compat_alias=not args.no_server_compat_alias,
    )
    print(path.as_posix())
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
