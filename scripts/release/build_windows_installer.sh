#!/usr/bin/env bash
# Build the Windows Meshy DCC installer with NSIS (makensis 3.x).
#
#   scripts/release/build_windows_installer.sh --bin-dir <dir> [--out-dir dist/installer]
#       [--version <x.y.z>]
#
# <dir> holds the release Multi-Call meshy-dcc.exe and meshy-dcc-launcher.exe.
# Runs on Windows (Git Bash) or on macOS/Linux with makensis installed;
# --version defaults to the workspace version in Cargo.toml (the .exe cannot
# run on a non-Windows build host).
#
# The installer is not code signed yet: Windows SmartScreen warns on first
# download until a signing route exists (see docs/desktop-installer-plan.md).
#
# Output: <out-dir>/meshy-dcc-installer-windows-x86_64.exe (and its .sha256).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
BIN_DIR=""
OUT_DIR="$ROOT/dist/installer"
VERSION=""
OUT_NAME="meshy-dcc-installer-windows-x86_64.exe"

fail() {
    echo "build_windows_installer: $*" >&2
    exit 1
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --bin-dir) BIN_DIR="${2:?--bin-dir needs a value}"; shift 2 ;;
        --out-dir) OUT_DIR="${2:?--out-dir needs a value}"; shift 2 ;;
        --version) VERSION="${2:?--version needs a value}"; shift 2 ;;
        -h|--help) sed -n '2,15p' "$0"; exit 0 ;;
        *) fail "unknown argument: $1" ;;
    esac
done

[ -n "$BIN_DIR" ] || fail "--bin-dir is required"
for bin in meshy-dcc.exe meshy-dcc-launcher.exe; do
    [ -f "$BIN_DIR/$bin" ] || fail "$BIN_DIR/$bin is missing"
done
command -v makensis >/dev/null 2>&1 || fail "makensis (NSIS 3) is not on PATH"

if [ -z "$VERSION" ]; then
    VERSION="$(awk -F'"' '/^\[workspace.package\]/ { ws = 1; next } /^\[/ { ws = 0 } ws && $1 ~ /^version *= */ { print $2; exit }' "$ROOT/Cargo.toml")"
fi
printf '%s' "$VERSION" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+([-+][0-9A-Za-z.-]+)?$' \
    || fail "invalid version: '$VERSION'"
# The file version resource takes four numbers.
VI_VERSION="$(printf '%s' "$VERSION" | sed -E 's/^([0-9]+\.[0-9]+\.[0-9]+).*/\1.0/')"

# makensis on Windows wants Windows paths; Git Bash provides cygpath.
native() {
    if command -v cygpath >/dev/null 2>&1; then cygpath -w "$1"; else printf '%s' "$1"; fi
}

mkdir -p "$OUT_DIR"
BIN_DIR="$(cd "$BIN_DIR" && pwd)"
OUT_DIR="$(cd "$OUT_DIR" && pwd)"
rm -f "$OUT_DIR/$OUT_NAME"

makensis -V2 -INPUTCHARSET UTF8 \
    "-DVERSION=$VERSION" \
    "-DVI_VERSION=$VI_VERSION" \
    "-DBIN_DIR=$(native "$BIN_DIR")" \
    "-DICON=$(native "$ROOT/packaging/windows/meshy-dcc.ico")" \
    "-DLOGO_DIR=$(native "$ROOT/packaging/windows")" \
    "-DOUT_FILE=$(native "$OUT_DIR/$OUT_NAME")" \
    "$(native "$ROOT/packaging/windows/meshy-dcc.nsi")"

[ -f "$OUT_DIR/$OUT_NAME" ] || fail "makensis did not write $OUT_DIR/$OUT_NAME"
if command -v sha256sum >/dev/null 2>&1; then
    (cd "$OUT_DIR" && sha256sum "$OUT_NAME" > "$OUT_NAME.sha256")
else
    (cd "$OUT_DIR" && shasum -a 256 "$OUT_NAME" > "$OUT_NAME.sha256")
fi
echo "Built $OUT_DIR/$OUT_NAME ($VERSION, not code signed)"
