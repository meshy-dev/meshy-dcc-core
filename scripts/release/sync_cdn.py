#!/usr/bin/env python3
"""Copy a release to the Meshy CDN bucket (s3://meshy-cdn/meshy-dcc-core/).

  sync_cdn.py --version 0.2.0 --release-dir <dir> [--install-script <file> ...] [--files-only]
  sync_cdn.py --version 0.2.0 --release-dir <dir> --verify-installer

Uses the AWS CLI with the credentials of the release role (the workflow
assumes it through GitHub OIDC). cdn.meshy.ai and cdn.meshy.cn both serve
this bucket.

- Files in --release-dir go to ``<version dir>/`` (``v0-2-0`` for 0.2.0) with
  a conditional write, so a release file is never overwritten; a rerun that
  finds the same bytes already there moves on.
- Install scripts go to ``meshy-dcc-core/<name>`` with ``no-cache``.
- The Windows installer also goes to ``meshy-dcc-core/<name>`` with
  ``no-cache``: a download link that always serves the latest release.
- ``latest.txt`` is written last, ``no-cache``. It and the installer link
  change only for a stable version at least as new as the one it names.
- ``--files-only`` uploads the release files and stops: install scripts, the
  installer link and ``latest.txt`` stay as they are, so the upgrade smoke test
  can fetch the new manifest while installers still get the previous release.
- ``--verify-installer`` uploads nothing. It downloads the installer link from
  both hosts and fails unless each serves the bytes in --release-dir. Run it
  when the upload wrote ``installer_updated=true`` to ``$GITHUB_OUTPUT``.

Every name is checked against the CDN naming rules (lowercase letters,
digits, hyphens, one extension) before anything is uploaded.
"""

from __future__ import annotations

import argparse
import hashlib
import http.client
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time
import urllib.request

BUCKET = "meshy-cdn"
ROOT = "meshy-dcc-core"
CDN_HOSTS = ("https://cdn.meshy.ai", "https://cdn.meshy.cn")
INSTALLER = "meshy-dcc-installer-windows-x64.exe"
VERIFY_ATTEMPTS = 6
VERIFY_DELAY = 10
VERIFY_TIMEOUT = 30
KEY_NAME = re.compile(r"^[a-z0-9-]+(\.[a-z0-9]+)?$")
CONTENT_TYPES = {
    ".json": "application/json",
    ".sh": "text/plain",
    ".ps1": "text/plain",
    ".txt": "text/plain",
    ".dmg": "application/x-apple-diskimage",
}
STABLE = re.compile(r"^(\d+)\.(\d+)\.(\d+)$")


def cdn_version_dir(version: str) -> str:
    return "v" + re.sub(r"[^0-9a-z]+", "-", version.lower())


def aws(*args: str, check: bool = True) -> subprocess.CompletedProcess[str]:
    return subprocess.run(["aws", *args], capture_output=True, text=True, check=check)


def content_type(path: Path) -> str:
    return CONTENT_TYPES.get(path.suffix, "application/octet-stream")


def put_once(path: Path, key: str) -> None:
    """Upload unless the key exists; an existing key must hold the same bytes."""
    result = aws(
        "s3api", "put-object", "--bucket", BUCKET, "--key", key, "--body", str(path),
        "--content-type", content_type(path), "--if-none-match", "*", check=False,
    )
    if result.returncode == 0:
        print(f"uploaded s3://{BUCKET}/{key}")
        return
    if "PreconditionFailed" not in result.stderr:
        sys.exit(f"upload of {key} failed: {result.stderr.strip()}")
    with tempfile.TemporaryDirectory() as temp:
        existing = Path(temp) / "existing"
        aws("s3api", "get-object", "--bucket", BUCKET, "--key", key, str(existing))
        if hashlib.sha256(existing.read_bytes()).digest() != hashlib.sha256(path.read_bytes()).digest():
            sys.exit(f"s3://{BUCKET}/{key} already exists with different bytes; release files are never overwritten")
    print(f"already there s3://{BUCKET}/{key}")


def put_uncached(path: Path, key: str) -> None:
    aws("s3", "cp", str(path), f"s3://{BUCKET}/{key}", "--content-type", content_type(path),
        "--cache-control", "no-cache")
    print(f"uploaded s3://{BUCKET}/{key} (no-cache)")


def current_latest() -> tuple[int, ...] | None:
    result = aws("s3", "cp", f"s3://{BUCKET}/{ROOT}/latest.txt", "-", check=False)
    match = STABLE.match(result.stdout.strip()) if result.returncode == 0 else None
    return tuple(map(int, match.groups())) if match else None


def host_problem(url: str, expected: str) -> str | None:
    """Return what is wrong with the bytes at ``url``, after a few tries, or None."""
    problem = None
    for attempt in range(VERIFY_ATTEMPTS):
        if attempt:
            time.sleep(VERIFY_DELAY)
        try:
            with urllib.request.urlopen(url, timeout=VERIFY_TIMEOUT) as response:
                served = hashlib.sha256(response.read()).hexdigest()
        except (OSError, http.client.HTTPException) as error:
            problem = f"{url} could not be downloaded: {error}"
        else:
            if served == expected:
                print(f"verified {url} (sha256 {served})", flush=True)
                return None
            problem = f"{url} serves sha256 {served}, not this release's {expected}"
        print(f"attempt {attempt + 1}/{VERIFY_ATTEMPTS}: {problem}", flush=True)
    return problem


def verify_installer(installer: Path) -> None:
    expected = hashlib.sha256(installer.read_bytes()).hexdigest()
    problems = [problem for host in CDN_HOSTS if (problem := host_problem(f"{host}/{ROOT}/{INSTALLER}", expected))]
    if problems:
        sys.exit("\n".join(problems))


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--version", required=True)
    parser.add_argument("--release-dir", type=Path, required=True)
    parser.add_argument("--install-script", type=Path, action="append", default=[])
    parser.add_argument("--files-only", action="store_true")
    parser.add_argument("--verify-installer", action="store_true")
    args = parser.parse_args()

    installer = args.release_dir / INSTALLER
    stable = STABLE.match(args.version)
    if stable and not args.files_only and not installer.is_file():
        sys.exit(f"{INSTALLER} is missing from {args.release_dir}; a stable release must update its download link")
    if args.verify_installer:
        verify_installer(installer)
        return 0

    files = sorted(p for p in args.release_dir.iterdir() if p.is_file())
    for path in files + args.install_script:
        if not KEY_NAME.match(path.name):
            sys.exit(f"{path.name} does not follow the CDN naming rules (lowercase letters, digits, hyphens)")

    prefix = f"{ROOT}/{cdn_version_dir(args.version)}"
    for path in files:
        put_once(path, f"{prefix}/{path.name}")
    if args.files_only:
        return 0
    for path in args.install_script:
        put_uncached(path, f"{ROOT}/{path.name}")

    if not stable:
        print(f"{args.version} is a prerelease; the installer link and latest.txt are left as they are")
        return 0
    version = tuple(map(int, stable.groups()))
    latest = current_latest()
    if latest is not None and latest > version:
        newer = ".".join(map(str, latest))
        print(f"latest.txt names a newer release ({newer}); it and the installer link are left as they are")
        return 0
    put_uncached(installer, f"{ROOT}/{INSTALLER}")
    if output := os.environ.get("GITHUB_OUTPUT"):
        with Path(output).open("a", encoding="utf-8") as stream:
            stream.write("installer_updated=true\n")
    with tempfile.TemporaryDirectory() as temp:
        latest_file = Path(temp) / "latest.txt"
        latest_file.write_text(args.version + "\n")
        put_uncached(latest_file, f"{ROOT}/latest.txt")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
