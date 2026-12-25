"""Which check the release's smoke test runs, by platform and previous release."""

from __future__ import annotations

import os
from pathlib import Path
import shutil
import subprocess

import pytest

SCRIPT = Path(__file__).resolve().parents[1] / "scripts" / "release" / "upgrade_smoke.sh"

pytestmark = pytest.mark.skipif(
    os.name == "nt" or shutil.which("jq") is None, reason="needs POSIX executables and jq"
)

# latest.txt and the published install.sh, which installs that release; the
# health check answers with the version of the last gateway started.
FAKE_CURL = """#!/bin/sh
for url; do :; done
echo "$url" >> "$LOG"
case "$url" in
    */latest.txt) [ -n "$PREVIOUS" ] || exit 22; echo "$PREVIOUS" ;;
    */install.sh) echo 'cp "$FAKE_CLI" "$MESHY_DCC_INSTALL_DIR/meshy-dcc"
        ln -sf meshy-dcc "$MESHY_DCC_INSTALL_DIR/meshy-dcc-server"
        echo "$PREVIOUS" > "$STATE/version"' ;;
    */admin/api/health) printf '{"version": "%s"}' "$(cat "$STATE/gateway")" ;;
    *) exit 22 ;;
esac
"""
FAKE_CLI = """#!/bin/sh
echo "meshy-dcc $*" >> "$LOG"
case "$*" in
    --version) echo "meshy-dcc $(cat "$STATE/version")" ;;
    *"gateway start"*) cp "$STATE/version" "$STATE/gateway"; echo '{}' ;;
    *"gateway status"*) echo '{"port": 19865}' ;;
    *"update apply"*)
        echo "$NEW" > "$STATE/version"; echo "$NEW" > "$STATE/gateway"
        printf '{"gateway_restart": {"status": "restarted", "new_version": "%s"}}' "$NEW" ;;
esac
"""
# Stands in for scripts/install-cli.sh, which has tests of its own.
FAKE_INSTALLER = """#!/bin/sh
echo "install-cli.sh $MESHY_DCC_VERSION" >> "$LOG"
cp "$FAKE_CLI" "$MESHY_DCC_INSTALL_DIR/meshy-dcc"
ln -sf meshy-dcc "$MESHY_DCC_INSTALL_DIR/meshy-dcc-server"
echo "${INSTALLS:-$MESHY_DCC_VERSION}" > "$STATE/version"
"""


def _smoke(tmp_path: Path, system: str, previous: str, new: str, **env: str) -> tuple[int, str, str]:
    scripts = tmp_path / "scripts"
    tools = tmp_path / "tools"
    (scripts / "release").mkdir(parents=True)
    tools.mkdir()
    (tmp_path / "state").mkdir()
    shutil.copy(SCRIPT, scripts / "release" / SCRIPT.name)
    for path, text in {
        scripts / "install-cli.sh": FAKE_INSTALLER,
        tools / "curl": FAKE_CURL,
        tools / "uname": f"#!/bin/sh\necho {system}\n",
        tmp_path / "fake-cli": FAKE_CLI,
    }.items():
        path.write_text(text, encoding="utf-8")
        path.chmod(0o755)
    log = tmp_path / "log"
    result = subprocess.run(
        ["bash", str(scripts / "release" / SCRIPT.name), "--install-previous", "--bin-dir", str(tmp_path / "bin"),
         "--version", new, "--manifest-url", "https://cdn.example/manifest.json"],
        env={**os.environ, "PATH": f"{tools}:{os.environ['PATH']}", "LOG": str(log), "STATE": str(tmp_path / "state"),
             "FAKE_CLI": str(tmp_path / "fake-cli"), "PREVIOUS": previous, "NEW": new, **env},
        capture_output=True,
        text=True,
        timeout=60,
        check=False,
    )
    return result.returncode, log.read_text(encoding="utf-8"), result.stdout + result.stderr


def test_the_first_linux_release_is_installed_from_scratch(tmp_path: Path) -> None:
    code, calls, output = _smoke(tmp_path, "Linux", "0.4.2", "0.4.3")
    assert code == 0, output
    assert "install-cli.sh 0.4.3" in calls
    assert "gateway start" in calls and "/admin/api/health" in calls
    assert "update apply" not in calls
    assert "0.4.2 has no Linux build" in output
    assert "fresh install smoke passed: 0.4.3" in output


def test_a_fresh_install_of_the_wrong_version_fails(tmp_path: Path) -> None:
    code, _, output = _smoke(tmp_path, "Linux", "0.4.2", "0.4.3", INSTALLS="0.4.1")
    assert code != 0
    assert "meshy-dcc is 0.4.1" in output


@pytest.mark.parametrize(
    ("system", "previous", "new"),
    [("Linux", "0.4.3", "0.4.4"), ("Linux", "0.4.10", "0.5.0"), ("Darwin", "0.4.2", "0.4.3")],
)
def test_every_other_release_is_an_upgrade(tmp_path: Path, system: str, previous: str, new: str) -> None:
    code, calls, output = _smoke(tmp_path, system, previous, new)
    assert code == 0, output
    assert "update apply --yes" in calls
    assert "install-cli.sh" not in calls
    assert f"upgrade smoke passed: {previous} -> {new}" in output


def test_an_unreadable_latest_version_is_not_taken_for_a_first_release(tmp_path: Path) -> None:
    code, calls, output = _smoke(tmp_path, "Linux", "", "0.4.3")
    assert code != 0, output
    assert "install-cli.sh" not in calls
