"""CDN copy of a release: names checked first, release files never overwritten,
latest.txt and the unversioned Windows installer only move forward.
"""

from __future__ import annotations

from collections.abc import Iterator
from http.server import BaseHTTPRequestHandler
from http.server import ThreadingHTTPServer
import importlib.util
from pathlib import Path
import subprocess
import sys
import threading
from types import ModuleType

import pytest

SCRIPT = Path(__file__).resolve().parents[1] / "scripts" / "release" / "sync_cdn.py"

INSTALLER = "meshy-dcc-installer-windows-x64.exe"
STABLE_KEY = f"meshy-dcc-core/{INSTALLER}"

# Keeps the bucket in $S3, with the conditional write the release files rely on.
FAKE_AWS = """#!/bin/sh
echo "$*" >> "$AWS_LOG"
case "$1 $2" in
"s3api put-object")
    if [ -e "$S3/$6" ]; then echo PreconditionFailed >&2; exit 254; fi
    mkdir -p "$(dirname "$S3/$6")" && cp "$8" "$S3/$6" ;;
"s3api get-object") cp "$S3/$6" "$7" ;;
"s3 cp")
    if [ "$4" = - ]; then cat "$S3/${3#s3://meshy-cdn/}"; exit; fi
    cp "$3" "$S3/${4#s3://meshy-cdn/}" ;;
esac
"""


def _run(
    tmp_path: Path, version: str, *flags: str, current_latest: str = ""
) -> tuple[subprocess.CompletedProcess[str], list[str]]:
    root = tmp_path / "s3" / "meshy-dcc-core"
    root.mkdir(parents=True, exist_ok=True)
    if current_latest:
        (root / "latest.txt").write_text(current_latest + "\n")
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir(exist_ok=True)
    (bin_dir / "aws").write_text(FAKE_AWS)
    (bin_dir / "aws").chmod(0o755)
    log = tmp_path / "aws.log"
    log.write_text("")
    result = subprocess.run(
        [sys.executable, str(SCRIPT), "--version", version, "--release-dir", str(tmp_path / "release"),
         "--install-script", str(tmp_path / "install.sh"), *flags],
        capture_output=True,
        text=True,
        env={
            "PATH": f"{bin_dir}:/usr/bin:/bin",
            "AWS_LOG": str(log),
            "S3": str(tmp_path / "s3"),
            "GITHUB_OUTPUT": str(tmp_path / "github-output"),
        },
        timeout=30,
    )
    return result, log.read_text().splitlines()


@pytest.fixture
def release(tmp_path: Path) -> Path:
    (tmp_path / "release").mkdir()
    (tmp_path / "release" / "meshy-dcc-macos-arm64").write_bytes(b"cli")
    (tmp_path / "release" / "meshy-dcc-update-manifest-macos-arm64.json").write_text("{}")
    (tmp_path / "release" / "meshy-dcc-linux-x64").write_bytes(b"cli")
    (tmp_path / "release" / INSTALLER).write_bytes(b"new installer")
    (tmp_path / "install.sh").write_text("#!/bin/sh\n")
    return tmp_path


def test_names_that_break_the_cdn_rules_stop_before_any_upload(release: Path) -> None:
    (release / "release" / "meshy_dcc_windows_x86_64.zip").write_bytes(b"bad")
    result, calls = _run(release, "0.2.0")
    assert result.returncode != 0
    assert "meshy_dcc_windows_x86_64.zip does not follow the CDN naming rules" in result.stderr
    assert calls == []


def test_release_files_are_written_once_and_latest_moves_forward(release: Path) -> None:
    result, calls = _run(release, "0.2.0", current_latest="0.1.0")
    assert result.returncode == 0, result.stderr
    puts = [call for call in calls if call.startswith("s3api put-object")]
    assert len(puts) == 4
    assert all("--if-none-match *" in call and "--key meshy-dcc-core/v0-2-0/" in call for call in puts)
    assert any("s3://meshy-cdn/meshy-dcc-core/install.sh" in call and "no-cache" in call for call in calls)
    assert "s3://meshy-cdn/meshy-dcc-core/latest.txt --content-type text/plain --cache-control no-cache" in calls[-1]


@pytest.mark.parametrize(("version", "current"), [("0.2.0", "0.3.0"), ("0.3.0-rc.1", "0.2.0")])
def test_latest_never_goes_back_or_to_a_prerelease(release: Path, version: str, current: str) -> None:
    result, calls = _run(release, version, current_latest=current)
    assert result.returncode == 0, result.stderr
    assert not any("latest.txt --content-type" in call for call in calls)


def test_installers_go_up_once_with_their_content_types(release: Path) -> None:
    (release / "release" / "meshy-dcc-installer-macos-arm64.dmg").write_bytes(b"dmg")
    result, calls = _run(release, "0.3.0", current_latest="0.2.4")
    assert result.returncode == 0, result.stderr
    puts = [call for call in calls if call.startswith("s3api put-object")]
    dmg = [call for call in puts if "meshy-dcc-installer-macos-arm64.dmg" in call]
    exe = [call for call in puts if INSTALLER in call]
    assert len(dmg) == 1 and "--content-type application/x-apple-diskimage" in dmg[0]
    assert len(exe) == 1 and "--content-type application/octet-stream" in exe[0]
    assert all("--if-none-match *" in call for call in dmg + exe)


def test_a_stable_release_updates_the_unversioned_installer_just_before_latest(release: Path) -> None:
    result, calls = _run(release, "0.4.2", current_latest="0.4.1")
    assert result.returncode == 0, result.stderr
    source = release / "release" / INSTALLER
    assert calls[-2] == (
        f"s3 cp {source} s3://meshy-cdn/{STABLE_KEY} --content-type application/octet-stream --cache-control no-cache"
    )
    assert "s3://meshy-cdn/meshy-dcc-core/latest.txt --content-type" in calls[-1]
    versioned = release / "s3" / "meshy-dcc-core" / "v0-4-2" / INSTALLER
    assert (release / "s3" / STABLE_KEY).read_bytes() == versioned.read_bytes() == b"new installer"
    assert (release / "github-output").read_text() == "installer_updated=true\n"


def test_finishing_the_same_version_again_changes_nothing(release: Path) -> None:
    def bucket() -> dict[Path, bytes]:
        return {path: path.read_bytes() for path in (release / "s3").rglob("*") if path.is_file()}

    first, _ = _run(release, "0.4.2", current_latest="0.4.1")
    before = bucket()
    again, _ = _run(release, "0.4.2")
    assert (first.returncode, again.returncode) == (0, 0), first.stderr + again.stderr
    assert bucket() == before


@pytest.mark.parametrize(
    ("version", "flags"),
    [("0.4.3-rc.1", ()), ("0.4.0", ()), ("0.4.2", ("--files-only",))],
    ids=["prerelease", "older-release", "files-only"],
)
def test_other_runs_leave_the_unversioned_installer_alone(release: Path, version: str, flags: tuple[str, ...]) -> None:
    result, calls = _run(release, version, *flags, current_latest="0.4.1")
    assert result.returncode == 0, result.stderr
    assert not any(f"s3://meshy-cdn/{STABLE_KEY}" in call for call in calls)
    assert not (release / "github-output").exists()


def test_a_stable_release_without_the_installer_stops_before_any_upload(release: Path) -> None:
    (release / "release" / INSTALLER).unlink()
    result, calls = _run(release, "0.4.2", current_latest="0.4.1")
    assert result.returncode != 0
    assert f"{INSTALLER} is missing from" in result.stderr
    assert calls == []


@pytest.fixture
def cdn(release: Path, monkeypatch: pytest.MonkeyPatch) -> Iterator[tuple[ModuleType, dict[str, list[bytes | None]]]]:
    """Load the script with both CDN hosts on a local server.

    Each host answers with its listed bodies in turn, then repeats the last;
    ``None`` never answers.
    """
    spec = importlib.util.spec_from_file_location("sync_cdn", SCRIPT)
    script = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(script)
    bodies: dict[str, list[bytes | None]] = {"ai": [b"new installer"], "cn": [b"new installer"]}
    done = threading.Event()

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self) -> None:
            host, _, key = self.path.strip("/").partition("/")
            body = bodies[host].pop(0) if len(bodies[host]) > 1 else bodies[host][0]
            if body is None:
                done.wait(10)
                return
            self.send_response(200 if key == STABLE_KEY else 404)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *args: object) -> None:
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    base = f"http://127.0.0.1:{server.server_port}"
    monkeypatch.setattr(script, "CDN_HOSTS", (f"{base}/ai", f"{base}/cn"))
    monkeypatch.setattr(script, "VERIFY_ATTEMPTS", 3)
    monkeypatch.setattr(script, "VERIFY_DELAY", 0)
    monkeypatch.setattr(script, "VERIFY_TIMEOUT", 0.5)
    monkeypatch.setattr(
        sys, "argv", [str(SCRIPT), "--version", "0.4.2", "--release-dir", str(release / "release"), "--verify-installer"]
    )
    yield script, bodies
    done.set()
    server.shutdown()
    server.server_close()


def test_verify_accepts_the_release_installer_on_both_hosts(cdn) -> None:
    script, _ = cdn
    assert script.main() == 0


def test_verify_retries_while_a_host_still_serves_the_previous_installer(cdn) -> None:
    script, bodies = cdn
    bodies["cn"][:] = [b"old installer", b"old installer", b"new installer"]
    assert script.main() == 0


@pytest.mark.parametrize("body", [b"old installer", None], ids=["other-bytes", "no-answer"])
@pytest.mark.parametrize(("bad", "good"), [("ai", "cn"), ("cn", "ai")])
def test_verify_fails_and_names_the_host(cdn, bad: str, good: str, body: bytes | None) -> None:
    script, bodies = cdn
    bodies[bad][:] = [body]
    with pytest.raises(SystemExit) as failure:
        script.main()
    assert f"/{bad}/{STABLE_KEY}" in str(failure.value)
    assert f"/{good}/" not in str(failure.value)


def test_the_release_workflow_verifies_only_after_updating_the_installer() -> None:
    workflow = (SCRIPT.parents[2] / ".github" / "workflows" / "release.yml").read_text(encoding="utf-8")
    finish = workflow[workflow.index("\n  finish:") : workflow.index("\n  catalog:")]
    upload, verify = finish.index("id: cdn\n"), finish.index("--verify-installer")
    assert upload < finish.index("if: steps.cdn.outputs.installer_updated == 'true'") < verify
