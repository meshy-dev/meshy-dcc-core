#!/usr/bin/env bash
# Release build for this machine's platform: the CLI, the gateway (and on
# Windows the launcher) and the core wheel, with the `dist` profile and no
# paths of the build machine inside.
#
#   scripts/release/build_release.sh [out_dir]      (default: dist/release)
#
# On Linux (x86_64, needs Docker and Node) the Rust code is built in the
# manylinux_2_28 container, so that it runs with glibc 2.28 and newer.
set -euo pipefail

manylinux=quay.io/pypa/manylinux_2_28_x86_64:2026.12.19-1@sha256:70ef1f19865cfe172f19bc340a8937d119f29a00822803ae3f1880a6e5ae4de7

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$repo"
# Isolate release builds so --remap-path-prefix RUSTFLAGS never invalidate dev caches.
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-target/release-build}"
out="${1:-dist/release}"
mkdir -p "$out"

linux=0
if [[ "$(uname -s)" == Linux ]]; then linux=1; fi
if [[ "$linux" == 1 && "${AUDITWHEEL_POLICY:-}" != manylinux_2_28 ]]; then
    # The container has no Node: build the management page here.
    npm --prefix admin-ui ci --ignore-scripts
    npm --prefix admin-ui run build
    # Everything keeps its path, so the check for this machine's paths at the
    # end looks for the right ones. The Rust toolchain itself needs only glibc
    # 2.17.
    rustup show active-toolchain
    cargo_home="${CARGO_HOME:-$HOME/.cargo}"
    rustup_home="${RUSTUP_HOME:-$HOME/.rustup}"
    out="$(cd "$out" && pwd)"
    exec docker run --rm --user "$(id -u):$(id -g)" --workdir "$repo" \
        --volume "$repo:$repo" --volume "$out:$out" \
        --volume "$cargo_home:$cargo_home" --volume "$rustup_home:$rustup_home" \
        --env HOME="$HOME" --env CARGO_HOME="$cargo_home" --env RUSTUP_HOME="$rustup_home" \
        --env XDG_CACHE_HOME=/tmp/cache --env XDG_DATA_HOME=/tmp/data \
        --env MESHY_DCC_ADMIN_UI_PREBUILT=1 \
        "$manylinux" bash -c 'PATH="$CARGO_HOME/bin:/opt/python/cp311-cp311/bin:$PATH" exec "$@"' - \
        "$repo/scripts/release/build_release.sh" "$out"
fi

# Panic locations and file!() keep absolute paths of dependencies and of this
# checkout; map them to fixed prefixes. With the rust-src component installed,
# std's own paths point into the toolchain directory too.
cargo_home="${CARGO_HOME:-$HOME/.cargo}"
sysroot="$(rustc --print sysroot)"
export RUSTFLAGS="--remap-path-prefix=$cargo_home=/cargo --remap-path-prefix=$sysroot=/rust --remap-path-prefix=$repo=/meshy-dcc-core ${RUSTFLAGS:-}"
# Git Bash on Windows: rustc sees C:\... paths, not /c/....
if command -v cygpath >/dev/null 2>&1; then
    RUSTFLAGS="--remap-path-prefix=$(cygpath -w "$cargo_home")=/cargo --remap-path-prefix=$(cygpath -w "$repo")=/meshy-dcc-core $RUSTFLAGS"
    # C dependencies (aws-lc's asserts) keep __FILE__ as the absolute source
    # path; aws-lc-sys maps it only for gcc and clang, and MSVC trims a prefix
    # with /d1trimfile. aws-lc-sys compiles from the 8.3 short form of its
    # directory, so trim that form too. Shell-escaped so spaces survive.
    export CC_SHELL_ESCAPED_FLAGS=1
    export CFLAGS="\"/d1trimfile:$(cygpath -w "$cargo_home")\" \"/d1trimfile:$(cygpath -d "$cargo_home")\" ${CFLAGS:-}"
fi

exe=""
python=python3
# Windows Pythons (python.org, setup-python) have no python3 command.
case "$(uname -s)" in MINGW* | MSYS* | CYGWIN*) exe=".exe"; python=python ;; esac
# Features come from [tool.maturin] in pyproject.toml.
# Build the wheel first: maturin adds macOS dynamic-lookup rustflags, so doing
# native builds first invalidates the warm wheel dependency fingerprints.
maturin=(uvx --from 'maturin>=1.0,<2.0' maturin build --profile dist --compression-level 9 --out "$out")
if [[ "$(uname -s)" == "Darwin" ]]; then
    # Rust 1.95's Darwin cdylib stripping can misalign LINKEDIT string tables,
    # rejected by macOS 27 dyld (rust-lang/rust#158410). Keep the wheel unstripped
    # until the pinned toolchain includes the fix; executable profiles stay intact.
    CARGO_PROFILE_DIST_STRIP=none "${maturin[@]}"
elif [[ "$linux" == 1 ]]; then
    "${maturin[@]}" --compatibility manylinux_2_28
else
    "${maturin[@]}"
fi

# Desktop releases ship the single Multi-Call `meshy-dcc` binary (CLI +
# gateway/server/sidecar). Windows also gets `meshy-dcc-launcher.exe`, which
# runs the link handler and the startup entry without a console window.
packages=(-p meshy-dcc)
binaries=(meshy-dcc)
if [[ -n "$exe" ]]; then
    packages+=(-p meshy-dcc-launcher)
    binaries+=(meshy-dcc-launcher)
fi
cargo build --profile dist "${packages[@]}"
for binary in "${binaries[@]}"; do
    cp "$CARGO_TARGET_DIR/dist/$binary$exe" "$out/"
done

"$python" scripts/release/scrub_artifacts.py "$repo" "$out"
if [[ "$linux" == 1 ]]; then
    "$python" scripts/ci/check_python_wheel.py --profile abi3 --platform linux-x86_64 "$out"/*.whl
    "$python" scripts/ci/check_glibc.py "$out/meshy-dcc" "$out"/*.whl
fi
