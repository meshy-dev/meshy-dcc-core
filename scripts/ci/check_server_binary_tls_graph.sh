#!/usr/bin/env bash
set -euo pipefail

# Keep release binaries (Multi-Call meshy-dcc and legacy meshy-dcc-server) free
# of OpenSSL-linked TLS stacks.
target="${1:-x86_64-unknown-linux-gnu}"

check_absent() {
  local pkg="$1"
  local dep="$2"
  local output
  output="$(mktemp)"

  if cargo tree \
    -p "$pkg" \
    -e normal \
    --target "$target" \
    -i "$dep" >"$output" 2>&1; then
    cat "$output"
    echo "::error::$dep is present in the $pkg Linux release dependency graph"
    exit 1
  fi

  if ! grep -Eq "did not match any packages|nothing to print" "$output"; then
    cat "$output"
    echo "::error::cargo tree failed unexpectedly while checking $dep for $pkg"
    exit 1
  fi

  echo "$dep is absent from the $pkg Linux release dependency graph"
}

for pkg in meshy-dcc meshy-dcc-server; do
  check_absent "$pkg" native-tls
  check_absent "$pkg" openssl-sys
done
