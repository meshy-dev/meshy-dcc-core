#!/usr/bin/env bash
# Load check of the Linux release files, in containers of two distributions:
#
#   check_linux_release.sh <dir>
#
# <dir> holds out/ (the CLI and the wheel, from build_release.sh) and
# release/cdn/ (from generate_update_manifest.py). In each container the wheel
# loads, and install-cli.sh installs the CLI from release/cdn/:
#
# - Rocky Linux 8 has the oldest glibc (2.28) and systemd (239) that
#   meshy-dcc supports. It runs its own systemd here, for the background
#   service.
# - Ubuntu 22.04 (glibc 2.35) runs without systemd: the installer has to say
#   so, and the gateway is started by hand.
#
# Needs Docker on x86_64.
set -euo pipefail

files="$(cd "$1" && pwd)"
repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
scratch="$(mktemp -d)"
chmod 755 "$scratch"
rocky="meshy-dcc-rocky-$$"
ubuntu="meshy-dcc-ubuntu-$$"
trap 'docker rm --force "$rocky" "$ubuntu" > /dev/null 2>&1 || true; rm -rf "$scratch"' EXIT

mkdir "$scratch/bin"
# The CDN, as the installer sees it.
cat > "$scratch/bin/curl" <<'SH'
#!/bin/sh
while [ "$#" -gt 0 ]; do
    case "$1" in
        -o) output="$2"; shift ;;
        https://cdn.meshy.ai/*) url="$1" ;;
    esac
    shift
done
cp "/files/release/cdn/${url##*/}" "$output"
SH
chmod +x "$scratch/bin/curl"

# Run as a user of the container, with the installer's shell and its CDN.
cat > "$scratch/load.sh" <<'SH'
set -eu
export CI=true SHELL=/bin/bash
. /etc/os-release
echo "$PRETTY_NAME, $(getconf GNU_LIBC_VERSION)"
"$PYTHON" -m venv ~/venv
# Rocky's pip 20.2 does not know manylinux_2_28; 20.3 and newer do.
~/venv/bin/pip install --quiet --disable-pip-version-check --upgrade pip
~/venv/bin/pip install --quiet --disable-pip-version-check --no-deps /files/out/*.whl
~/venv/bin/python -c 'import meshy_dcc_core._core as core; print(core.__file__)'
install -m 755 /files/out/meshy-dcc ~/meshy-dcc
~/meshy-dcc telemetry off
version="$(~/meshy-dcc --version | awk '{print $NF}')"
code=0
PATH="/scratch/bin:$PATH" MESHY_DCC_VERSION="$version" sh /repo/scripts/install-cli.sh > ~/install.log 2>&1 || code=$?
cat ~/install.log
echo "install-cli.sh exited with $code"
[ "$code" = 0 ]
grep -q "Installed verified meshy-dcc $version" ~/install.log
# A new terminal finds the command.
bash -ic 'meshy-dcc --version'
SH

cat > "$scratch/ubuntu.sh" <<'SH'
. /scratch/load.sh
grep -q 'not the background service' ~/install.log
cli=~/.local/bin/meshy-dcc
"$cli" gateway --daemon --gateway-persist
for _ in $(seq 100); do
    "$cli" --output json gateway status | grep -q '"healthy": *true' && break
    sleep 0.2
done
"$cli" --output json gateway status | grep '"healthy": *true'
"$cli" gateway stop
SH

cat > "$scratch/rocky.sh" <<'SH'
. /scratch/load.sh
systemctl --version | head -1
cli=~/.local/bin/meshy-dcc
"$cli" service status
"$cli" --output json service status | grep '"state": *"running"'
# temporary: what systemd 239 prints
systemctl --user set-environment 'PROBE=a b "c" $d \e' "QUOTE=it's" 'UNICODE=美术 x'
systemctl --user show-environment | cat -A
mkdir -p ~/.config/systemd/user/meshy-dcc-gateway.service.d
printf '[Service]\nEnvironment=A=1 "B=x y" "C=it'"'"'s" "D=q\\"q" "E=美术"\n' > ~/.config/systemd/user/meshy-dcc-gateway.service.d/x.conf
systemctl --user daemon-reload
systemctl --user show --property=LoadState,ActiveState,UnitFileState,FragmentPath,MainPID,Environment meshy-dcc-gateway.service | cat -A
rm -r ~/.config/systemd/user/meshy-dcc-gateway.service.d
systemctl --user unset-environment PROBE QUOTE UNICODE
systemctl --user daemon-reload
"$cli" service uninstall
systemctl --user show --property=LoadState,ActiveState,UnitFileState,FragmentPath,MainPID,Environment meshy-dcc-gateway.service | cat -A
"$PYTHON" /repo/scripts/ci/check_linux_service.py ~/meshy-dcc --service-only
SH

mounts=(--volume "$files:/files:ro" --volume "$repo:/repo:ro" --volume "$scratch:/scratch:ro")

check_ubuntu() {
    docker run --detach --name "$ubuntu" "${mounts[@]}" ubuntu:22.04 sleep infinity
    docker exec "$ubuntu" sh -c 'apt-get update -q && apt-get install -qy --no-install-recommends python3-venv &&
        useradd --create-home --shell /bin/bash artist' > "$scratch/ubuntu-setup.log" 2>&1 ||
        { cat "$scratch/ubuntu-setup.log"; return 1; }
    docker exec --user artist --env HOME=/home/artist --env PYTHON=python3 "$ubuntu" sh /scratch/ubuntu.sh
}

check_rocky() {
    docker run --detach --name "$rocky" --privileged --tmpfs /run --tmpfs /tmp "${mounts[@]}" \
        rockylinux/rockylinux:8 /usr/sbin/init
    docker exec "$rocky" sh -c 'dnf install -qy python39 sudo glib2 desktop-file-utils systemd-pam &&
        useradd --create-home --shell /bin/bash artist &&
        echo "artist ALL=(ALL) NOPASSWD: ALL" > /etc/sudoers.d/artist &&
        systemctl unmask systemd-logind && systemctl start systemd-logind &&
        loginctl enable-linger artist' > "$scratch/rocky-setup.log" 2>&1 ||
        { cat "$scratch/rocky-setup.log"; return 1; }
    docker exec --user artist --env HOME=/home/artist --env XDG_RUNTIME_DIR=/run/user/1000 \
        --env PYTHON=python3.9 --workdir /home/artist "$rocky" sh /scratch/rocky.sh
}

# Side by side, each into its own log.
check_ubuntu > "$scratch/ubuntu.log" 2>&1 & ubuntu_job=$!
check_rocky > "$scratch/rocky.log" 2>&1 & rocky_job=$!
failed=()
wait "$ubuntu_job" || failed+=("Ubuntu 22.04")
wait "$rocky_job" || failed+=("Rocky Linux 8")
for name in ubuntu rocky; do
    echo "::group::$name"
    cat "$scratch/$name.log"
    echo "::endgroup::"
done
if [ "${#failed[@]}" -gt 0 ]; then
    echo "::error::the Linux build does not pass on: ${failed[*]}"
    exit 1
fi
