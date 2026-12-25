#!/usr/bin/env python3
"""Check that Linux binaries, and those inside wheels, load with glibc 2.28.

    check_glibc.py <binary or wheel> ...

A binary names the glibc versions it needs; one that names a newer version than
the system has does not start. Needs ``objdump``.
"""

from __future__ import annotations

from pathlib import Path
import re
import subprocess
import sys
import tempfile
import zipfile

BASELINE = (2, 28)


def too_new(objdump: str) -> list[str]:
    """Return the versions in ``objdump -p`` output that glibc 2.28 lacks."""
    needed = sorted(set(re.findall(r"\bGLIBC_\S+", objdump)))
    if not needed:
        raise ValueError("no glibc version references found")
    refused = []
    for name in needed:
        version = re.fullmatch(r"GLIBC_(\d+)\.(\d+)(?:\.\d+)?", name)
        if version is None or tuple(map(int, version.groups())) > BASELINE:
            refused.append(name)
    return refused


def check(name: str, path: Path) -> bool:
    output = subprocess.run(["objdump", "-p", str(path)], check=True, capture_output=True, text=True).stdout
    refused = too_new(output)
    print(f"{name}: {'needs ' + ', '.join(refused) if refused else 'loads with glibc 2.28'}")
    return not refused


def main(paths: list[str]) -> int:
    results = []
    for path in map(Path, paths):
        if path.suffix != ".whl":
            results.append(check(path.name, path))
            continue
        with zipfile.ZipFile(path) as wheel, tempfile.TemporaryDirectory() as temp:
            members = [name for name in wheel.namelist() if re.search(r"\.so(\.\d+)*$", name)]
            if not members:
                sys.exit(f"{path.name} has no native library")
            results += [check(f"{path.name}!{name}", Path(wheel.extract(name, temp))) for name in members]
    return 0 if results and all(results) else 1


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
