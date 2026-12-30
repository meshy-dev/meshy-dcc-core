#!/usr/bin/env sh
set -eu

# Tried in order: the Meshy CDN, its mainland-China host (cdn.meshy.cn serves
# the same bucket; cdn.meshy.ai does not resolve there), then the GitHub
# Release. A download that fails moves on to the next source; a manifest or
# file that fails its checks stops the install.
CDN="https://cdn.meshy.ai/meshy-dcc-core"
CDN_CN="https://cdn.meshy.cn/meshy-dcc-core"
GITHUB="https://github.com/meshy-dev/meshy-dcc-core/releases"
VERSION="${MESHY_DCC_VERSION:-latest}"
INSTALL_DIR="${MESHY_DCC_INSTALL_DIR:-$HOME/.local/bin}"
case "${MESHY_DCC_NO_MODIFY_PATH:-}" in
    "" | 0 | [Ff][Aa][Ll][Ss][Ee] | [Nn][Oo] | [Oo][Ff][Ff]) NO_MODIFY_PATH="" ;;
    *) NO_MODIFY_PATH=1 ;;
esac
NO_SERVICE="${MESHY_DCC_NO_SERVICE:-0}"

usage() {
    cat <<'EOF'
Install meshy-dcc and its gateway from the Meshy CDN, or from the GitHub
Release when the CDN cannot be reached.

Usage:
  install-cli.sh [--version 0.2.0] [--install-dir ~/.local/bin] [--no-modify-path] [--no-service]

Download this script first, inspect it, then run the local file.
The installer checks the release manifest's URLs and SHA-256 digests before
replacing an existing meshy-dcc, installs the meshy-dcc Skill for the agents
it finds (Claude Code, Codex), and registers the local background service and
meshy-dcc:// URL handler (unless --no-service or MESHY_DCC_NO_SERVICE=1).

When the install directory is not on PATH, the installer adds it in ~/.zshrc
($ZDOTDIR/.zshrc when set), or for bash in ~/.bash_profile on macOS and
~/.bashrc on Linux; --no-modify-path prints the line to add instead.

Environment:
  MESHY_DCC_VERSION         Release version, default latest
  MESHY_DCC_INSTALL_DIR     Install directory, default ~/.local/bin
  MESHY_DCC_NO_MODIFY_PATH  1 leaves shell profiles unchanged, as --no-modify-path
  MESHY_DCC_NO_SERVICE      1 skips `meshy-dcc service install`, as --no-service
EOF
}

fail() {
    printf 'Error: %s\n' "$*" >&2
    exit 1
}

# open_apps: the apps that would close together with the background service, as
# "Blender (PID 819), Maya (PID 900)". macOS ends the process group of a service
# with it, and releases up to 0.4.2 left the apps they opened in that group.
# The same rules as crates/meshy-dcc-gateway-ensure/src/open_apps.rs: Meshy DCC's
# own programs and ended processes do not count, nor do an app's own helpers
# while it runs.
open_apps() {
    service="$(launchctl print "gui/$(id -u)/ai.meshy.dcc.gateway" 2>/dev/null \
        | awk '$1 == "pid" && $2 == "=" { print $3; exit }')"
    [ -n "$service" ] || return 0
    processes="$(ps -axww -o pid=,ppid=,pgid=,stat=,comm=)" || return 1
    printf '%s\n' "$processes" | sort -n | awk -v service="$service" '
        $3 != service || $4 ~ /^Z/ { next }
        {
            pid = $1
            parent = $2
            sub(/^[[:space:]]*[0-9]+[[:space:]]+[0-9]+[[:space:]]+[0-9]+[[:space:]]+[^[:space:]]+[[:space:]]+/, "")
            name = $0
            sub(/^.*\//, "", name)
            if (name ~ /^meshy-dcc(-|$)/ || name == "dcc-cua") next
            if (match($0, /[^\/]+\.app\//)) name = substr($0, RSTART, RLENGTH - 5)
            pids[++count] = pid
            parents[pid] = parent
            names[pid] = name
        }
        END {
            for (i = 1; i <= count; i++) {
                pid = pids[i]
                if ((parents[pid] in names) && names[parents[pid]] == names[pid]) continue
                printf "%s%s (PID %s)", separator, names[pid], pid
                separator = ", "
            }
        }'
}

# Stop before anything is replaced: setting up the new version stops the running
# one.
keep_open_apps() {
    [ "$OS" = Darwin ] || return 0
    case "$NO_SERVICE" in 1 | true | TRUE | yes | YES) return 0 ;; esac
    APPS="$(open_apps)" || fail "could not check which apps would close with the Meshy DCC background service"
    [ -z "$APPS" ] || fail "these apps would close together with the Meshy DCC background service, so nothing was installed: $APPS
Save your work and quit them (in Activity Monitor if there is no window), then run this installer again."
}

download_to() {
    url="$1"
    output="$2"
    printf 'Downloading %s\n' "$url"
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL --connect-timeout 15 "$url" -o "$output"
    elif command -v wget >/dev/null 2>&1; then
        wget -q -T 15 -O "$output" "$url"
    else
        fail "curl or wget is required to download release assets"
    fi
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --version)
            [ "$#" -ge 2 ] || fail "--version requires a value"
            VERSION="$2"
            shift 2
            ;;
        --install-dir)
            [ "$#" -ge 2 ] || fail "--install-dir requires a value"
            INSTALL_DIR="$2"
            shift 2
            ;;
        --no-modify-path)
            NO_MODIFY_PATH=1
            shift
            ;;
        --no-service)
            NO_SERVICE=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            printf 'Unknown argument: %s\n' "$1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

OS="$(uname -s)"
ARCH="$(uname -m)"
case "$OS/$ARCH" in
    Darwin/arm64) PLATFORM="macos-arm64" CDN_PLATFORM="macos-arm64" ;;
    Darwin/*) fail "meshy-dcc supports Apple Silicon Macs only (this Mac is $ARCH)" ;;
    # CDN names allow no underscore.
    Linux/x86_64) PLATFORM="linux-x86_64" CDN_PLATFORM="linux-x64" ;;
    Linux/*) fail "meshy-dcc supports Linux on x86_64 only (this machine is $ARCH)" ;;
    *) fail "meshy-dcc is published for macOS (Apple Silicon), Linux (x86_64) and Windows; not for $OS/$ARCH" ;;
esac
if [ "$OS" = Linux ]; then
    # "glibc 2.35"; nothing, or some other text, on musl.
    LIBC="$(getconf GNU_LIBC_VERSION 2>/dev/null || true)"
    case "$(printf '%s\n' "$LIBC" | awk -F '[ .]' '
        $1 != "glibc" || $2 !~ /^[0-9]+$/ || $3 !~ /^[0-9]+$/ { print "unknown"; exit }
        { print ($2 > 2 || ($2 == 2 && $3 >= 28)) ? "ok" : "old"; exit }')" in
        ok) ;;
        old) fail "meshy-dcc needs glibc 2.28 or newer (this system has $LIBC)" ;;
        *) fail "could not read this system's glibc version (getconf reported: ${LIBC:-nothing}); meshy-dcc needs glibc 2.28 or newer and does not run on musl systems such as Alpine Linux" ;;
    esac
fi

keep_open_apps

# The latest version: latest.txt on either CDN host (served uncached), else the
# GitHub Release redirect releases/latest -> releases/tag/v<version>.
if [ "$VERSION" = "latest" ]; then
    LATEST_TMP="$(mktemp "${TMPDIR:-/tmp}/meshy-dcc-latest.XXXXXX")"
    for host in "$CDN" "$CDN_CN"; do
        if download_to "$host/latest.txt" "$LATEST_TMP" 2>/dev/null; then
            VERSION="$(tr -d ' \r\n' < "$LATEST_TMP")"
            break
        fi
    done
    rm -f "$LATEST_TMP"
fi
if [ "$VERSION" = "latest" ]; then
    if command -v curl >/dev/null 2>&1; then
        LATEST_URL="$(curl -fsSIL --connect-timeout 15 -o /dev/null -w '%{url_effective}' "$GITHUB/latest" || true)"
    else
        LATEST_URL="$(wget -q -S -T 15 --spider "$GITHUB/latest" 2>&1 | awk '/^ *Location: /{print $2}' | tail -1)"
    fi
    case "$LATEST_URL" in
        */releases/tag/v*) VERSION="${LATEST_URL##*/releases/tag/}" ;;
        *) fail "could not find the latest release on the Meshy CDN or GitHub; set MESHY_DCC_VERSION to install a given version" ;;
    esac
fi
REQUESTED_VERSION="${VERSION#v}"
printf '%s' "$REQUESTED_VERSION" \
    | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+([.+-][0-9A-Za-z.-]+)?$' \
    || fail "invalid release version: $VERSION"

# CDN names follow the CDN rules (lowercase letters, digits, hyphens): the
# version dir for 0.2.0 is v0-2-0. GitHub keeps the release names.
CDN_DIR="$CDN/v$(printf '%s' "$REQUESTED_VERSION" | tr 'A-Z' 'a-z' | sed 's/[^0-9a-z][^0-9a-z]*/-/g')"
GITHUB_DIR="$GITHUB/download/v$REQUESTED_VERSION"

# release_url <source> <name without platform>: where <name>-<platform> lives,
# as the manifest names it. Both CDN hosts use the cdn.meshy.ai URLs.
release_url() {
    case "$1" in
        cdn | cdn-cn) printf '%s\n' "$CDN_DIR/$2-$CDN_PLATFORM" ;;
        github) printf '%s\n' "$GITHUB_DIR/$2-$PLATFORM" ;;
    esac
}

# fetch_url <source> <url>: the same object on the host that source uses.
fetch_url() {
    case "$1" in
        cdn-cn) printf '%s\n' "$CDN_CN${2#"$CDN"}" ;;
        *) printf '%s\n' "$2" ;;
    esac
}

# The PATH line must work from any folder: a leading ~ (as when ~/.local/bin is
# passed in quotes) is the home folder, and a relative folder is made absolute.
# A folder with ':' (the PATH separator) or a line break can't go on PATH.
GIVEN_DIR=""
case "$INSTALL_DIR" in
    "") fail "the install directory can't be empty" ;;
    /*) GIVEN_DIR="$INSTALL_DIR" ;;
    \~ | \~/*) INSTALL_DIR="$HOME${INSTALL_DIR#?}" ;;
    *) INSTALL_DIR="${PWD%/}/$INSTALL_DIR" ;;
esac
check_install_dir() {
    case "$INSTALL_DIR" in
        *:* | *"
"*) fail "the install directory can't contain ':' or a line break: $INSTALL_DIR" ;;
    esac
}
check_install_dir
mkdir -p "$INSTALL_DIR"
# The folder mkdir made, without . or .. or a trailing /. It keeps the spelling
# given (a symlinked home stays as is) unless a .. through a symlink leads
# that spelling to another folder. Each pwd is captured with a . after it:
# command substitution drops trailing line breaks, and a folder name can end
# in one that the check below has to see.
INSTALL_DIR="$(
    real="$(cd -P -- "$INSTALL_DIR" && pwd -P && printf .)" || exit 1
    if cd -- "$INSTALL_DIR" 2>/dev/null && [ "$(pwd -P && printf .)" = "$real" ]; then
        pwd
    else
        printf '%s' "${real%.}"
    fi
    printf .
)"
INSTALL_DIR="${INSTALL_DIR%?.}"
check_install_dir
# Earlier installers wrote an absolute folder to PATH as given, any // or /./
# included (a HOME ending in / gave //.local/bin); that spelling still counts.
GIVEN_DIR="${GIVEN_DIR:-$INSTALL_DIR}"
MANIFEST_TMP="$(mktemp "$INSTALL_DIR/.meshy-dcc-manifest.XXXXXX")"
CLI_TMP="$(mktemp "$INSTALL_DIR/.meshy-dcc.XXXXXX")"
SERVER_TMP="$(mktemp "$INSTALL_DIR/.meshy-dcc-server.XXXXXX")"
cleanup() {
    rm -f "$MANIFEST_TMP" "$CLI_TMP" "$SERVER_TMP"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM


# manifest_field <binary> <field>: one string field of one binary's entry.
manifest_field() {
    awk -v binary="$1" -v field="$2" '
        $0 ~ "^[[:space:]]*\"" binary "\"[[:space:]]*:[[:space:]]*\\{[[:space:]]*$" {
            in_entry = 1
            next
        }
        in_entry && /^[[:space:]]*\}[,]?[[:space:]]*$/ { exit }
        in_entry && $0 ~ "^[[:space:]]*\"" field "\"[[:space:]]*:" {
            value = $0
            sub("^[^:]*:[[:space:]]*\"", "", value)
            sub("\"[[:space:]]*,?[[:space:]]*$", "", value)
            print value
        }
    ' "$MANIFEST_TMP"
}

calculate_sha256() {
    path="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum < "$path" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 < "$path" | awk '{print $1}'
    elif command -v openssl >/dev/null 2>&1; then
        openssl dgst -sha256 < "$path" | awk '{print $NF}'
    else
        fail "sha256sum, shasum, or openssl is required to verify meshy-dcc"
    fi
}

# manifest_has_binary <binary>: true when the manifest lists this binary entry.
manifest_has_binary() {
    grep -Eq "^[[:space:]]*\"$1\"[[:space:]]*:[[:space:]]*\\{" "$MANIFEST_TMP"
}

# fetch_verified <source> <binary> <output>: download one binary the manifest
# names and check its version, URL and SHA-256. Returns 1 when the download
# fails; exits when a check fails.
fetch_verified() {
    source="$1"
    binary="$2"
    output="$3"
    count="$(grep -Ec "^[[:space:]]*\"$binary\"[[:space:]]*:[[:space:]]*\\{" "$MANIFEST_TMP" || true)"
    [ "$count" = "1" ] || fail "official release manifest must contain one $binary entry"

    version="$(manifest_field "$binary" version)"
    url="$(manifest_field "$binary" url)"
    expected="$(manifest_field "$binary" sha256)"
    printf '%s' "$version" \
        | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+([.+-][0-9A-Za-z.-]+)?$' \
        || fail "official release manifest contains an invalid $binary version"
    [ "$version" = "$REQUESTED_VERSION" ] \
        || fail "official release manifest version does not match requested version $REQUESTED_VERSION"
    [ "$url" = "$(release_url "$source" "$binary")" ] \
        || fail "official release manifest contains a non-official $binary URL"
    [ "${#expected}" -eq 64 ] \
        && ! printf '%s' "$expected" | grep -Eq '[^0-9A-Fa-f]' \
        || fail "official release manifest contains an invalid SHA-256"

    download_to "$(fetch_url "$source" "$url")" "$output" || return 1
    actual="$(calculate_sha256 "$output")"
    [ "$(printf '%s' "$actual" | tr 'A-F' 'a-f')" = "$(printf '%s' "$expected" | tr 'A-F' 'a-f')" ] \
        || fail "$binary SHA-256 does not match the official release manifest"
    chmod 0755 "$output"
}

# is_multicall_server_alias <source>: true when the manifest's meshy-dcc-server
# entry is a transitional compatibility alias pointing at the exact same
# Multi-Call meshy-dcc asset (same version, URL, and SHA-256).
is_multicall_server_alias() {
    source="$1"
    srv_count="$(grep -Ec "^[[:space:]]*\"meshy-dcc-server\"[[:space:]]*:[[:space:]]*\\{" "$MANIFEST_TMP" || true)"
    [ "$srv_count" = "1" ] || return 1
    srv_version="$(manifest_field meshy-dcc-server version)"
    srv_url="$(manifest_field meshy-dcc-server url)"
    srv_sha="$(manifest_field meshy-dcc-server sha256 | tr 'A-F' 'a-f')"
    cli_url="$(release_url "$source" meshy-dcc)"
    cli_sha="$(manifest_field meshy-dcc sha256 | tr 'A-F' 'a-f')"
    [ "$srv_version" = "$REQUESTED_VERSION" ] \
        && [ "$srv_url" = "$cli_url" ] \
        && [ "$srv_sha" = "$cli_sha" ]
}

# Verify all listed binaries before replacing any installed file.
# Releases >= 0.4.0 ship the single Multi-Call `meshy-dcc` binary (either
# omitting `meshy-dcc-server` or aliasing it to the same `meshy-dcc` asset for
# legacy 0.3.x upgraders); older releases ship a distinct `meshy-dcc-server`.
FETCHED=""
HAS_SERVER=0
for SOURCE in cdn cdn-cn github; do
    HAS_SERVER=0
    if download_to "$(fetch_url "$SOURCE" "$(release_url "$SOURCE" meshy-dcc-update-manifest).json")" "$MANIFEST_TMP" \
        && fetch_verified "$SOURCE" meshy-dcc "$CLI_TMP"; then
        if manifest_has_binary meshy-dcc-server; then
            if is_multicall_server_alias "$SOURCE"; then
                FETCHED="$SOURCE"
                break
            elif fetch_verified "$SOURCE" meshy-dcc-server "$SERVER_TMP"; then
                HAS_SERVER=1
                FETCHED="$SOURCE"
                break
            fi
        else
            FETCHED="$SOURCE"
            break
        fi
    fi
    printf 'Could not download from %s; trying the next source.\n' "$SOURCE" >&2
done
[ -n "$FETCHED" ] || fail "meshy-dcc could not be downloaded from the Meshy CDN (cdn.meshy.ai, cdn.meshy.cn) or GitHub"
SERVER="$INSTALL_DIR/meshy-dcc-server"
TARGET="$INSTALL_DIR/meshy-dcc"
[ ! -d "$SERVER" ] || fail "cannot replace directory $SERVER"
[ ! -d "$TARGET" ] || fail "cannot replace directory $TARGET"
if [ "$HAS_SERVER" = "0" ]; then
    # Keep argv[0] for sidecar callers. A relative link follows both moves
    # of the installation and atomic replacements of the Multi-Call CLI.
    rm -f "$SERVER_TMP"
    ln -s meshy-dcc "$SERVER_TMP"
fi
# Again: an app may have been opened during the download.
keep_open_apps
mv -f "$SERVER_TMP" "$SERVER"
mv -f "$CLI_TMP" "$TARGET"
printf 'Installed verified meshy-dcc %s to %s\n' "$REQUESTED_VERSION" "$INSTALL_DIR"

echo "Installing the meshy-dcc Skill for the agents on this computer:"
"$TARGET" --output human agent-skill --execute \
    || echo "The meshy-dcc Skill was not installed for every agent; run: meshy-dcc agent-skill" >&2

case "$NO_SERVICE" in
    1|true|TRUE|yes|YES)
        echo "Skipping background service and meshy-dcc:// registration (--no-service / MESHY_DCC_NO_SERVICE=1)."
        ;;
    *)
        SERVICE_STATUS=0
        "$TARGET" --output human service install || SERVICE_STATUS=$?
        # 7: an app was opened just now, and the message above says what to do.
        case "$OS/$SERVICE_STATUS" in
            */0) ;;
            Darwin/7) exit 1 ;;
            *) echo "Could not finish background service setup. Run: meshy-dcc service install" >&2 ;;
        esac
        ;;
esac

# Like the Windows installer, which adds it to the user PATH. A new terminal
# starts bash as a login shell on macOS, but not on Linux.
case "$OS:${SHELL:-}" in
    *:*/zsh) PROFILE="${ZDOTDIR:-$HOME}/.zshrc" ;;
    Linux:*/bash) PROFILE="$HOME/.bashrc" ;;
    *:*/bash) PROFILE="$HOME/.bash_profile" ;;
    *) PROFILE="" ;;
esac

# Earlier installers wrote the folder as given. A relative entry is looked up
# from whatever folder the shell is in, so point it out; the user removes it.
if [ -n "$PROFILE" ] && [ -f "$PROFILE" ]; then
    RELATIVE_LINES="$(awk '
        { line = $0; sub(/^[[:space:]]+/, "", line); sub(/[[:space:]]+$/, "", line) }
        previous == "# meshy-dcc" && line ~ /^export PATH="[^\/$"][^"]*:\$PATH"$/ { print "  " line }
        { previous = line }
    ' "$PROFILE" 2>/dev/null || true)"
    if [ -n "$RELATIVE_LINES" ]; then
        printf 'Warning: %s puts a relative folder on PATH, from an earlier install:\n%s\n' \
            "$PROFILE" "$RELATIVE_LINES" >&2
        printf 'Remove that line: programs look up a PATH entry that does not start with / from whatever folder they run in.\n' >&2
    fi
fi

# path_line <folder>: the profile line that adds it to PATH. Inside double
# quotes only \ " $ and ` are special.
path_line() {
    escaped="$(printf '%s\n' "$1" | sed 's/[\\"$`]/\\&/g')"
    printf '%s\n' "export PATH=\"$escaped:\$PATH\""
}

# Earlier installers wrote the folder as given, so a trailing / or the given
# spelling counts as already added too.
case ":$PATH:" in
    *":$INSTALL_DIR:"* | *":$INSTALL_DIR/:"* | *":$GIVEN_DIR:"*) ;;
    *)
        LINE="$(path_line "$INSTALL_DIR")"
        echo
        if [ -n "$NO_MODIFY_PATH" ] || [ -z "$PROFILE" ]; then
            printf 'Add %s to PATH to run meshy-dcc from any terminal:\n  %s\n' "$INSTALL_DIR" "$LINE"
        elif [ -f "$PROFILE" ] && LINE="$LINE" SLASH_LINE="$(path_line "$INSTALL_DIR/")" \
            GIVEN_LINE="$(path_line "$GIVEN_DIR")" awk '
            { sub(/^[[:space:]]+/, ""); sub(/[[:space:]]+$/, "") }
            $0 == ENVIRON["LINE"] || $0 == ENVIRON["SLASH_LINE"] || $0 == ENVIRON["GIVEN_LINE"] { found = 1; exit }
            END { exit !found }
        ' "$PROFILE" 2>/dev/null; then
            printf '%s is already added to PATH in %s.\n' "$INSTALL_DIR" "$PROFILE"
        elif { printf '\n# meshy-dcc\n%s\n' "$LINE" >> "$PROFILE"; } 2>/dev/null; then
            printf 'Added %s to PATH in %s.\n' "$INSTALL_DIR" "$PROFILE"
            echo "Open a new terminal to run meshy-dcc by name."
        else
            # A read-only or missing profile folder: meshy-dcc is installed all the same.
            printf 'Could not write to %s. Add this line to it to run meshy-dcc from any terminal:\n  %s\n' \
                "$PROFILE" "$LINE"
        fi
        ;;
esac
# The name alone only when it runs the file just installed. An earlier
# meshy-dcc ahead on PATH, or a folder not on PATH yet, gets the full path.
RUN="$TARGET"
FOUND="$(command -v meshy-dcc 2>/dev/null || true)"
case "$FOUND" in
    /*) if [ "$FOUND" -ef "$TARGET" ]; then RUN="meshy-dcc"; fi ;;
esac
echo
printf "Next: run '%s ui' to pick the apps to connect.\n" "$RUN"
echo "Sign in to your Meshy account in the dashboard, then open a model on meshy.ai and click Send to."
