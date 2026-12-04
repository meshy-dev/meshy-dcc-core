#!/usr/bin/env bash
# Build the macOS Meshy DCC app and its disk image.
#
#   scripts/release/build_macos_app.sh --bin-dir <dir> [--out-dir dist/installer]
#       [--sign <identity>] [--notary-profile <keychain profile>]
#
# <dir> holds the release meshy-dcc and meshy-dcc-server. The app is an
# AppleScript applet (packaging/macos/MeshyDCC.applescript) that carries both
# binaries in Contents/MacOS; see the script for what it does when opened.
#
# Signing: --sign (or MESHY_DCC_SIGN_IDENTITY) is a "Developer ID Application"
# identity in the keychain; without one the app is signed ad hoc, which runs
# only on the Mac that built it or after the user allows it. Every binary gets
# the hardened runtime, as notarization requires.
#
# Notarization (Developer ID only): --notary-profile (or
# MESHY_DCC_NOTARY_PROFILE) names a `xcrun notarytool store-credentials`
# profile; or set MESHY_DCC_NOTARY_KEY (path to an App Store Connect .p8),
# MESHY_DCC_NOTARY_KEY_ID and MESHY_DCC_NOTARY_ISSUER. The app and the disk
# image are each notarized and stapled, so neither needs a network check.
#
# Output: <out-dir>/meshy-dcc-installer-macos-arm64.dmg (and its .sha256).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
BIN_DIR=""
OUT_DIR="$ROOT/dist/installer"
IDENTITY="${MESHY_DCC_SIGN_IDENTITY:--}"
NOTARY_PROFILE="${MESHY_DCC_NOTARY_PROFILE:-}"
APP_NAME="Meshy DCC"
BUNDLE_ID="ai.meshy.dcc.desktop"
DMG_NAME="meshy-dcc-installer-macos-arm64.dmg"

fail() {
    echo "build_macos_app: $*" >&2
    exit 1
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --bin-dir) BIN_DIR="${2:?--bin-dir needs a value}"; shift 2 ;;
        --out-dir) OUT_DIR="${2:?--out-dir needs a value}"; shift 2 ;;
        --sign) IDENTITY="${2:?--sign needs a value}"; shift 2 ;;
        --notary-profile) NOTARY_PROFILE="${2:?--notary-profile needs a value}"; shift 2 ;;
        -h|--help) sed -n '2,24p' "$0"; exit 0 ;;
        *) fail "unknown argument: $1" ;;
    esac
done

[ "$(uname -s)" = "Darwin" ] || fail "run this on macOS"
[ -n "$BIN_DIR" ] || fail "--bin-dir is required"
for bin in meshy-dcc meshy-dcc-server; do
    [ -x "$BIN_DIR/$bin" ] || fail "$BIN_DIR/$bin is missing or not executable"
done
for tool in /usr/bin/osacompile /usr/libexec/PlistBuddy /usr/bin/codesign /usr/bin/hdiutil /usr/bin/ditto; do
    [ -x "$tool" ] || fail "$tool is missing"
done

VERSION="$("$BIN_DIR/meshy-dcc" --version | awk 'NR == 1 && $1 == "meshy-dcc" { print $2 }')"
[ -n "$VERSION" ] || fail "could not read the version from $BIN_DIR/meshy-dcc --version"
for bin in meshy-dcc meshy-dcc-server; do
    archs="$(/usr/bin/lipo -archs "$BIN_DIR/$bin")"
    [ "$archs" = "arm64" ] || fail "$bin is built for '$archs'; the app ships arm64"
done

NOTARIZE=0
NOTARY_ARGS=()
if [ "$IDENTITY" != "-" ]; then
    if [ -n "$NOTARY_PROFILE" ]; then
        NOTARY_ARGS=(--keychain-profile "$NOTARY_PROFILE")
        NOTARIZE=1
    elif [ -n "${MESHY_DCC_NOTARY_KEY:-}" ]; then
        NOTARY_ARGS=(--key "$MESHY_DCC_NOTARY_KEY" --key-id "${MESHY_DCC_NOTARY_KEY_ID:?set MESHY_DCC_NOTARY_KEY_ID}" --issuer "${MESHY_DCC_NOTARY_ISSUER:?set MESHY_DCC_NOTARY_ISSUER}")
        NOTARIZE=1
    fi
fi

WORK="$(mktemp -d "${TMPDIR:-/tmp}/meshy-dcc-app.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT
APP="$WORK/$APP_NAME.app"
CONTENTS="$APP/Contents"
PLIST="$CONTENTS/Info.plist"

echo "Building $APP_NAME $VERSION"
/usr/bin/osacompile -o "$APP" "$ROOT/packaging/macos/MeshyDCC.applescript"

# Replace the applet's own metadata and icon. `Set` fails on a missing key and
# `Add` on an existing one, so each key is deleted first.
plist_put() {
    /usr/libexec/PlistBuddy -c "Delete :$1" "$PLIST" >/dev/null 2>&1 || true
    /usr/libexec/PlistBuddy -c "Add :$1 $2 $3" "$PLIST"
}
plist_put CFBundleIdentifier string "$BUNDLE_ID"
plist_put CFBundleName string "$APP_NAME"
plist_put CFBundleDisplayName string "$APP_NAME"
plist_put CFBundleShortVersionString string "$VERSION"
plist_put CFBundleVersion string "$VERSION"
plist_put LSMinimumSystemVersion string "11.0"
plist_put LSUIElement bool true
plist_put NSHumanReadableCopyright string "Meshy"
plist_put CFBundleIconFile string "AppIcon"
/usr/libexec/PlistBuddy -c "Delete :CFBundleIconName" "$PLIST" >/dev/null 2>&1 || true
/usr/libexec/PlistBuddy -c "Delete :CFBundleURLTypes" "$PLIST" >/dev/null 2>&1 || true
/usr/libexec/PlistBuddy \
    -c "Add :CFBundleURLTypes array" \
    -c "Add :CFBundleURLTypes:0 dict" \
    -c "Add :CFBundleURLTypes:0:CFBundleURLName string $BUNDLE_ID" \
    -c "Add :CFBundleURLTypes:0:CFBundleURLSchemes array" \
    -c "Add :CFBundleURLTypes:0:CFBundleURLSchemes:0 string meshy-dcc" \
    "$PLIST"
rm -f "$CONTENTS/Resources/applet.icns" "$CONTENTS/Resources/Assets.car"
cp "$ROOT/packaging/macos/AppIcon.icns" "$CONTENTS/Resources/AppIcon.icns"
/usr/bin/plutil -lint "$PLIST" >/dev/null

for bin in meshy-dcc-server meshy-dcc; do
    /usr/bin/ditto "$BIN_DIR/$bin" "$CONTENTS/MacOS/$bin"
    chmod 0755 "$CONTENTS/MacOS/$bin"
done

if [ "$IDENTITY" = "-" ]; then
    echo "Signing ad hoc (no Developer ID identity given)"
    TIMESTAMP=(--timestamp=none)
else
    echo "Signing with: $IDENTITY"
    TIMESTAMP=(--timestamp)
fi
# Inside out: the nested binaries, then the bundle (which seals them). The
# binaries keep their identifiers when the app copies them to ~/.local/bin.
/usr/bin/codesign --force --options runtime "${TIMESTAMP[@]}" --identifier ai.meshy.dcc.server \
    --sign "$IDENTITY" "$CONTENTS/MacOS/meshy-dcc-server"
/usr/bin/codesign --force --options runtime "${TIMESTAMP[@]}" --identifier ai.meshy.dcc.cli \
    --sign "$IDENTITY" "$CONTENTS/MacOS/meshy-dcc"
/usr/bin/codesign --force --options runtime "${TIMESTAMP[@]}" --sign "$IDENTITY" "$APP"
/usr/bin/codesign --verify --strict --deep --verbose=2 "$APP"

notarize() {
    echo "Notarizing $(basename "$1")"
    xcrun notarytool submit "$1" "${NOTARY_ARGS[@]}" --wait
}

if [ "$NOTARIZE" = 1 ]; then
    /usr/bin/ditto -c -k --keepParent "$APP" "$WORK/app.zip"
    notarize "$WORK/app.zip"
    xcrun stapler staple "$APP"
fi

mkdir -p "$OUT_DIR"
DMG="$OUT_DIR/$DMG_NAME"
STAGE="$WORK/dmg"
mkdir -p "$STAGE"
/usr/bin/ditto "$APP" "$STAGE/$APP_NAME.app"
ln -s /Applications "$STAGE/Applications"
rm -f "$DMG"
# hdiutil now and then fails with "Resource busy" on CI runners; retry.
for attempt in 1 2 3; do
    if /usr/bin/hdiutil create -volname "$APP_NAME" -srcfolder "$STAGE" -fs HFS+ -format UDZO -ov "$DMG" >/dev/null; then
        break
    fi
    if [ "$attempt" = 3 ]; then
        echo "error: hdiutil could not create $DMG" >&2
        exit 1
    fi
    sleep 5
done

if [ "$IDENTITY" != "-" ]; then
    /usr/bin/codesign --force --timestamp --sign "$IDENTITY" "$DMG"
fi
if [ "$NOTARIZE" = 1 ]; then
    notarize "$DMG"
    xcrun stapler staple "$DMG"
    /usr/sbin/spctl --assess --type open --context context:primary-signature --verbose=2 "$DMG"
fi

(cd "$OUT_DIR" && shasum -a 256 "$DMG_NAME" > "$DMG_NAME.sha256")
echo "Built $DMG"
if [ "$IDENTITY" = "-" ]; then
    echo "Note: signed ad hoc and not notarized; other Macs will block it until the user allows it."
elif [ "$NOTARIZE" = 0 ]; then
    echo "Note: not notarized; set --notary-profile or MESHY_DCC_NOTARY_KEY* to notarize."
fi
