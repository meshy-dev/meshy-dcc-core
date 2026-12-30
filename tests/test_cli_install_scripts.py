from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys

import pytest

ROOT = Path(__file__).resolve().parents[1]
SH_INSTALLER = ROOT / "scripts" / "install-cli.sh"
PS_INSTALLER = ROOT / "scripts" / "install-cli.ps1"
OFFICIAL_RELEASE = "https://cdn.meshy.ai/meshy-dcc-core"
GITHUB_RELEASES = "https://github.com/meshy-dev/meshy-dcc-core/releases"
INSTALL_DOCS = (ROOT / "README.md",)
SEND_TO_HINT = "Sign in to your Meshy account in the dashboard, then open a model on meshy.ai and click Send to."


def _shell() -> str:
    executable = shutil.which("sh")
    if executable:
        return executable
    git_sh = Path(r"C:\Program Files\Git\bin\sh.exe")
    if not git_sh.is_file():
        pytest.skip("sh is unavailable")
    return str(git_sh)


def _shell_path(path: Path) -> str:
    value = path.resolve().as_posix()
    if os.name == "nt" and len(value) > 2 and value[1] == ":":
        return f"/{value[0].lower()}{value[2:]}"
    return value


def _isolated_env(tmp_path: Path) -> dict[str, str]:
    # The installers write per-user files (install-cli.sh adds its PATH line to
    # ~/.zshrc or ~/.bash_profile, chosen by SHELL), so each run gets its own
    # home, without the XDG_* or ZDOTDIR overrides that lead back to the real
    # one, and a SHELL whose profile it leaves alone.
    home = tmp_path / "home"
    home.mkdir(exist_ok=True)
    # When pwsh starts Python, its module paths can shadow the modules that
    # Windows PowerShell 5.1 needs. Let each shell build its own search path.
    env = {
        name: value
        for name, value in os.environ.items()
        if name != "ZDOTDIR" and not name.startswith("XDG_") and name.upper() != "PSMODULEPATH"
    }
    env.update({"HOME": str(home), "USERPROFILE": str(home), "SHELL": "/bin/sh"})
    if os.name == "nt":
        # Windows PowerShell 5.1 takes $HOME from these.
        env.update({"HOMEDRIVE": home.drive, "HOMEPATH": str(home)[len(home.drive) :]})
    if sys.platform == "darwin":
        env["CFFIXED_USER_HOME"] = str(home)
    return env


def _write_fake_unix_tools(bin_dir: Path, os_name: str = "Darwin", arch: str = "arm64") -> None:
    bin_dir.mkdir(exist_ok=True)
    curl = bin_dir / "curl"
    with curl.open("w", encoding="utf-8", newline="\n") as stream:
        stream.write(
            """#!/bin/sh
url=""
out=""
format=""
while [ "$#" -gt 0 ]; do
    case "$1" in
        -o) out="$2"; shift 2 ;;
        -w) format="$2"; shift 2 ;;
        http*) url="$1"; shift ;;
        *) shift ;;
    esac
done
printf '%s\n' "$url" >> "$REQUEST_LOG"
for prefix in ${UNREACHABLE:-}; do
    case "$url" in "$prefix"*) exit 7 ;; esac
done
if [ -n "$format" ]; then
    printf '%s' "$LATEST_REDIRECT"
    exit 0
fi
case "$url" in
    */latest.txt) printf '0.2.0\n' > "$out" ;;
    *meshy-dcc-update-manifest-*) cp "$FIXTURE_MANIFEST" "$out" ;;
    *meshy-dcc-*) cp "$FIXTURE_BINARY" "$out" ;;
    *) exit 22 ;;
esac
"""
        )
    getconf = bin_dir / "getconf"
    with getconf.open("w", encoding="utf-8", newline="\n") as stream:
        # As musl's getconf when the system has no glibc.
        stream.write('#!/bin/sh\n[ -n "$LIBC_VERSION" ] && echo "$LIBC_VERSION"\n')
    getconf.chmod(0o755)
    uname = bin_dir / "uname"
    with uname.open("w", encoding="utf-8", newline="\n") as stream:
        stream.write(
            """#!/bin/sh
case "$1" in
    -s) echo %OS% ;;
    -m) echo %ARCH% ;;
    *) exit 1 ;;
esac
""".replace("%OS%", os_name).replace("%ARCH%", arch)
        )
    # Never the launchd of whoever runs the tests. SERVICE_PID is the process of
    # an installed background service.
    launchctl = bin_dir / "launchctl"
    with launchctl.open("w", encoding="utf-8", newline="\n") as stream:
        stream.write(
            """#!/bin/sh
[ -n "${SERVICE_PID:-}" ] || exit 113
printf 'gui/501/ai.meshy.dcc.gateway = {\\n\\tstate = running\\n\\tpid = %s\\n}\\n' "$SERVICE_PID"
"""
        )
    # The processes in PROCESSES, or in PROCESSES_LATER once it was asked.
    ps = bin_dir / "ps"
    with ps.open("w", encoding="utf-8", newline="\n") as stream:
        stream.write(
            """#!/bin/sh
[ -n "${PROCESSES:-}" ] || exit 1
if [ -e "$ARG_LOG.ps" ]; then cat "${PROCESSES_LATER:-$PROCESSES}"; else cat "$PROCESSES"; fi
echo "$*" >> "$ARG_LOG.ps"
"""
        )
    for tool in (curl, uname, launchctl, ps):
        tool.chmod(0o755)


def _run_sh_installer(
    tmp_path: Path,
    manifest: dict,
    binary: bytes,
    os_name: str = "Darwin",
    arch: str = "arm64",
    unreachable: str = "",
    shell: str = "/bin/sh",
    *,
    args: tuple[str, ...] = (),
    env: dict[str, str | None] | None = None,
    path_prefix: str = "",
    cwd: Path | None = None,
    piped_to_bash: bool = False,
) -> subprocess.CompletedProcess[str]:
    # env sets or (with None) removes variables; MESHY_DCC_INSTALL_DIR defaults
    # to tmp_path/install. piped_to_bash runs it the way the README does,
    # `curl ... | bash`, instead of as a file through its sh shebang.
    fake_bin = tmp_path / "bin"
    _write_fake_unix_tools(fake_bin, os_name, arch)
    manifest_path = tmp_path / "manifest.json"
    binary_path = tmp_path / "cli.bin"
    request_log = tmp_path / "requests.log"
    install_dir = tmp_path / "install"
    manifest_path.write_text(json.dumps(manifest, indent=2), encoding="utf-8")
    binary_path.write_bytes(binary)
    run_env = _isolated_env(tmp_path)
    run_env.update(
        {
            "MESHY_DCC_VERSION": "latest",
            "MESHY_DCC_INSTALL_DIR": _shell_path(install_dir),
            "FIXTURE_MANIFEST": _shell_path(manifest_path),
            "FIXTURE_BINARY": _shell_path(binary_path),
            "REQUEST_LOG": _shell_path(request_log),
            "ARG_LOG": _shell_path(tmp_path / "args.log"),
            "UNREACHABLE": unreachable,
            "LATEST_REDIRECT": f"{GITHUB_RELEASES}/tag/v0.2.0",
            "LIBC_VERSION": "glibc 2.28",
            "SHELL": shell,
        }
    )
    run_env.pop("MESHY_DCC_NO_MODIFY_PATH", None)
    if cwd is not None and os.name != "nt":
        # The working folder as the shell sees it, symlinks included.
        run_env["PWD"] = str(cwd)
    for name, value in (env or {}).items():
        if value is None:
            run_env.pop(name, None)
        else:
            run_env[name] = value
    path = f"{_shell_path(fake_bin)}:/usr/bin:/bin"
    if path_prefix:
        path = f"{path_prefix}:{path}"
    if piped_to_bash:
        command = 'PATH="$1"; export PATH; script="$2"; shift 2; cat "$script" | bash -s -- "$@"'
    else:
        command = 'PATH="$1"; export PATH; shift; exec "$@"'
    return subprocess.run(
        [_shell(), "-c", command, "installer-test", path, _shell_path(SH_INSTALLER), *args],
        capture_output=True,
        env=run_env,
        cwd=cwd,
        text=True,
        timeout=30,
        check=False,
    )


def _powershell() -> str:
    executable = shutil.which("pwsh") or shutil.which("powershell")
    if not executable:
        pytest.skip("PowerShell is unavailable")
    return executable


def _run_ps_installer(
    tmp_path: Path, manifest: dict, binary: bytes, *, service_shell: str | None = None
) -> subprocess.CompletedProcess[str]:
    manifest_path = tmp_path / "manifest.json"
    binary_path = tmp_path / "cli.exe"
    request_log = tmp_path / "requests.log"
    install_dir = tmp_path / "install"
    wrapper = tmp_path / "invoke-installer.ps1"
    manifest_path.write_text(json.dumps(manifest), encoding="utf-8")
    binary_path.write_bytes(binary)
    if service_shell and os.name != "nt":
        binary_path.chmod(0o755)
    wrapper.write_text(
        """$ErrorActionPreference = "Stop"
$originalUserPath = [Environment]::GetEnvironmentVariable("Path", "User")
function Invoke-WebRequest {
    param([string] $Uri, [string] $OutFile, [int] $TimeoutSec)
    Add-Content -LiteralPath $env:REQUEST_LOG -Value $Uri
    if ($Uri -like "*meshy-dcc-update-manifest-*") {
        Copy-Item -LiteralPath $env:FIXTURE_MANIFEST -Destination $OutFile
    } elseif ($Uri -like "*meshy-dcc-*") {
        Copy-Item -LiteralPath $env:FIXTURE_BINARY -Destination $OutFile
    } else {
        throw "Unexpected URL: $Uri"
    }
}
if ($env:MESHY_DCC_NO_SERVICE -eq "1") {
    # File replacement tests install inert bytes, so skip agent setup too.
    function Start-Process { [pscustomobject]@{ ExitCode = 0 } }
}
if ($env:TEST_NO_FILE_HASH -eq "1") {
    function Get-FileHash { throw "Get-FileHash unavailable" }
}
if ($env:TEST_NO_HARD_LINKS -eq "1") {
    function New-Item {
        param([string] $ItemType, [string] $Path, [string] $Target, [switch] $Force)
        if ($ItemType -eq "HardLink") { throw "Hard links are unavailable" }
        Microsoft.PowerShell.Management\\New-Item -ItemType $ItemType -Path $Path -Force:$Force
    }
}
try {
    & $env:INSTALL_SCRIPT -Version v0.2.0 -InstallDir $env:TEST_INSTALL_DIR
} finally {
    $currentUserPath = [Environment]::GetEnvironmentVariable("Path", "User")
    if ($currentUserPath -cne $originalUserPath) {
        [Environment]::SetEnvironmentVariable("Path", $originalUserPath, "User")
    }
}
""",
        encoding="utf-8",
    )
    env = _isolated_env(tmp_path)
    env.update(
        {
            "INSTALL_SCRIPT": str(PS_INSTALLER),
            "TEST_INSTALL_DIR": str(install_dir),
            "FIXTURE_MANIFEST": str(manifest_path),
            "FIXTURE_BINARY": str(binary_path),
            "REQUEST_LOG": str(request_log),
            "MESHY_DCC_NO_SERVICE": "0" if service_shell else "1",
            "ARG_LOG": str(tmp_path / "args.log"),
        }
    )
    return subprocess.run(
        [service_shell or _powershell(), "-NoLogo", "-NoProfile", "-File", str(wrapper)],
        capture_output=True,
        env=env,
        text=True,
        timeout=30,
        check=False,
    )


def _manifest(
    *, platform: str, binary: bytes, url=None, sha256=None, source: str = "cdn", launcher: bool = False
) -> dict:
    ext = ".exe" if platform.startswith("windows") else ""
    if source == "cdn":
        base, label = f"{OFFICIAL_RELEASE}/v0-2-0", platform.replace("x86_64", "x64")
    else:
        base, label = f"{GITHUB_RELEASES}/download/v0.2.0", platform
    manifest = {
        name: {
            "version": "0.2.0",
            "url": url or f"{base}/{name}-{label}{ext}",
            "sha256": sha256 or hashlib.sha256(binary).hexdigest(),
            "release_notes": None,
        }
        for name in ("meshy-dcc", "meshy-dcc-server") + (("meshy-dcc-launcher",) if launcher else ())
    }
    if source == "cdn":
        # As generate_update_manifest.py writes them; the installers ignore mirrors.
        for name, entry in manifest.items():
            entry["mirrors"] = [
                entry["url"].replace("cdn.meshy.ai", "cdn.meshy.cn"),
                f"{GITHUB_RELEASES}/download/v0.2.0/{name}-{platform}{ext}",
            ]
    return manifest


def test_installers_do_not_recommend_remote_pipe_execution() -> None:
    forbidden = re.compile(
        r"(?:curl|irm|invoke-restmethod)[^\r\n|]*\|[^\r\n]*(?:sh|bash|iex|invoke-expression)|ExecutionPolicy\s+Bypass",
        re.IGNORECASE,
    )
    for path in (SH_INSTALLER, PS_INSTALLER):
        assert forbidden.search(path.read_text(encoding="utf-8")) is None, path


def test_powershell_uses_its_own_module_path(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("PSModulePath", "parent-shell-modules")
    assert "PSMODULEPATH" not in {key.upper() for key in _isolated_env(tmp_path)}


@pytest.mark.parametrize("tampered", [False, True])
def test_powershell_verifies_downloads_without_get_file_hash(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, tampered: bool
) -> None:
    monkeypatch.setenv("TEST_NO_FILE_HASH", "1")
    binary = b"verified windows cli"
    manifest = _manifest(platform="windows-x86_64", binary=binary)
    result = _run_ps_installer(tmp_path, manifest, b"tampered" if tampered else binary)
    cli = tmp_path / "install" / "meshy-dcc.exe"
    if tampered:
        assert result.returncode != 0
        assert "SHA-256 does not match" in result.stderr
        assert not cli.exists()
    else:
        assert result.returncode == 0, result.stderr
        assert cli.read_bytes() == binary


def test_powershell_waits_only_for_the_service_installer() -> None:
    source = PS_INSTALLER.read_text(encoding="utf-8")
    service = source.split("if ($skipService)", 1)[1].split("if ($svc.ExitCode", 1)[0]
    assert "-Wait" not in service
    assert "Start-Process" not in service
    assert "[System.Diagnostics.Process]::Start(" in service
    assert "$svc.WaitForExit()" in service


@pytest.mark.parametrize("shell", ["pwsh", "powershell.exe"] if os.name == "nt" else ["pwsh"])
@pytest.mark.parametrize("exit_code", [0, 17])
def test_powershell_service_exit_code(tmp_path: Path, shell: str, exit_code: int) -> None:
    executable = shutil.which(shell)
    if not executable:
        pytest.skip("PowerShell is unavailable")
    if os.name == "nt":
        # Windows PowerShell can compile a standalone .NET Framework console app.
        compiler = shutil.which("powershell.exe")
        if not compiler:
            pytest.skip("PowerShell is unavailable")
        build = tmp_path / "build.ps1"
        build.write_text(
            """$ErrorActionPreference = "Stop"
if ($PSVersionTable.PSVersion.ToString(2) -ne "5.1") { throw "Expected Windows PowerShell 5.1" }
Add-Type -OutputAssembly stub.exe -OutputType ConsoleApplication -TypeDefinition @'
using System;
using System.IO;
public class Stub {
    public static int Main(string[] args) {
        File.AppendAllText(Environment.GetEnvironmentVariable("ARG_LOG"), string.Join(" ", args) + Environment.NewLine);
        return args[2] == "service" ? SERVICE_EXIT : 0;
    }
}
'@""".replace("SERVICE_EXIT", str(exit_code)),
            encoding="utf-8",
        )
        subprocess.run(
            [compiler, "-NoProfile", "-File", str(build)],
            cwd=tmp_path,
            env=_isolated_env(tmp_path),
            check=True,
            timeout=30,
        )
        binary = (tmp_path / "stub.exe").read_bytes()
    else:
        binary = f'#!/bin/sh\necho "$*" >> "$ARG_LOG"\nif [ "$3" = service ]; then exit {exit_code}; fi\n'.encode()
    result = _run_ps_installer(
        tmp_path, _manifest(platform="windows-x86_64", binary=binary), binary, service_shell=executable
    )
    assert result.returncode == 0, result.stderr
    assert (tmp_path / "args.log").read_text().splitlines() == [
        "--output human agent-skill --execute",
        "--output human service install",
    ]
    assert ("Could not finish background service setup" in result.stdout) == (exit_code != 0)
    assert SEND_TO_HINT in result.stdout


def test_install_docs_pipe_only_official_installers_and_never_bypass_policy() -> None:
    pipe = re.compile(
        r"(?:curl|irm|invoke-restmethod)\s[^\r\n|]*\|[^\r\n]*(?:sh|bash|iex|invoke-expression)", re.IGNORECASE
    )
    official = (
        "https://cdn.meshy.ai/meshy-dcc-core/install.",
        "https://cdn.meshy.cn/meshy-dcc-core/install.",
        "https://github.com/meshy-dev/meshy-dcc-core/releases/latest/download/install.",
    )
    for path in INSTALL_DOCS:
        text = path.read_text(encoding="utf-8")
        assert re.search(r"ExecutionPolicy\s+Bypass", text, re.IGNORECASE) is None, path
        for match in pipe.finditer(text):
            assert any(url in match.group(0) for url in official), match.group(0)


def test_installers_use_fixed_official_update_manifests() -> None:
    sh_source = SH_INSTALLER.read_text(encoding="utf-8")
    ps_source = PS_INSTALLER.read_text(encoding="utf-8")
    for source in (sh_source, ps_source):
        assert "MESHY_DCC_REPO" not in source
        assert "api.github.com" not in source
        assert "https://cdn.meshy.ai/meshy-dcc-core" in source
        assert "https://github.com/meshy-dev/meshy-dcc-core/releases" in source
        assert "meshy-dcc-update-manifest" in source
        assert "sha256" in source.lower()
    assert "MESHY_DCC_RELEASE_FALLBACK" not in sh_source
    assert "[string] $Repo" not in ps_source


def test_sh_latest_uses_manifest_pinned_urls_and_installs_verified_binaries(tmp_path: Path) -> None:
    binary = b'#!/bin/sh\necho "$*" >> "$ARG_LOG"\n'
    result = _run_sh_installer(tmp_path, _manifest(platform="macos-arm64", binary=binary), binary)

    assert result.returncode == 0, result.stderr
    assert (tmp_path / "install" / "meshy-dcc").read_bytes() == binary
    assert (tmp_path / "install" / "meshy-dcc-server").read_bytes() == binary
    assert not (tmp_path / "install" / "meshy-dcc-server").samefile(tmp_path / "install" / "meshy-dcc")
    requests = (tmp_path / "requests.log").read_text(encoding="utf-8").splitlines()
    assert requests == [
        f"{OFFICIAL_RELEASE}/latest.txt",
        f"{OFFICIAL_RELEASE}/v0-2-0/meshy-dcc-update-manifest-macos-arm64.json",
        f"{OFFICIAL_RELEASE}/v0-2-0/meshy-dcc-macos-arm64",
        f"{OFFICIAL_RELEASE}/v0-2-0/meshy-dcc-server-macos-arm64",
    ]
    # The Skill is written for the agents found, one readable line per agent;
    # then the gateway service and link handler are registered.
    assert (tmp_path / "args.log").read_text(encoding="utf-8").splitlines() == [
        "--output human agent-skill --execute",
        "--output human service install",
    ]


@pytest.mark.parametrize(
    ("shell", "profile"),
    [("/bin/bash", ".bash_profile"), ("/bin/zsh", ".zshrc"), ("/bin/sh", None)],
)
def test_sh_adds_the_install_dir_to_path_in_the_profile_of_the_users_shell(
    tmp_path: Path, shell: str, profile: str | None
) -> None:
    binary = b'#!/bin/sh\necho "$*" >> "$ARG_LOG"\n'
    result = _run_sh_installer(tmp_path, _manifest(platform="macos-arm64", binary=binary), binary, shell=shell)

    assert result.returncode == 0, result.stderr
    line = f'export PATH="{_shell_path(tmp_path / "install")}:$PATH"'
    home = tmp_path / "home"
    written = {path.name: path.read_text(encoding="utf-8") for path in home.iterdir()}
    if profile is None:
        # No profile it knows how to edit: it prints the line instead.
        assert written == {}
        assert f"  {line}" in result.stdout.splitlines()
    else:
        assert written == {profile: f"\n# meshy-dcc\n{line}\n"}


SH_BINARY = b'#!/bin/sh\necho "$*" >> "$ARG_LOG"\n'
SH_SHELLS = [("/bin/zsh", ".zshrc"), ("/bin/bash", ".bash_profile")]
NEEDS_SYMLINKS = pytest.mark.skipif(
    os.name == "nt", reason="POSIX only: needs a symlinked working folder or home that the shell sees through PWD"
)
# Folder names with what a double-quoted shell line treats specially; Windows
# folder names can't hold " or \, nor a line break or ':'.
SERVICE_GROUP = ROOT / "tests" / "fixtures" / "macos-service-group.txt"
OPEN_APPS = "Blender (PID 819), Autodesk Maya 2026 (PID 900), some tool (PID 950), Unity (PID 970)"


def _tree(root: Path) -> dict[str, bytes]:
    return {str(path.relative_to(root)): path.read_bytes() for path in sorted(root.rglob("*")) if path.is_file()}


def _installed(tmp_path: Path) -> dict[str, bytes]:
    install = tmp_path / "install"
    install.mkdir()
    for name in ("meshy-dcc", "meshy-dcc-server"):
        (install / name).write_bytes(b"earlier version")
    return _tree(install)


def _processes(tmp_path: Path, name: str, text: str) -> str:
    path = tmp_path / name
    path.write_text(text, encoding="utf-8")
    return _shell_path(path)


@pytest.mark.parametrize("piped_to_bash", [False, True])
def test_sh_installs_nothing_while_apps_would_close_with_the_service(tmp_path: Path, piped_to_bash: bool) -> None:
    before = _installed(tmp_path)
    env = {"SERVICE_PID": "603", "PROCESSES": _shell_path(SERVICE_GROUP)}
    result = _install_sh(tmp_path, env=env, piped_to_bash=piped_to_bash)

    assert result.returncode == 1
    assert f"nothing was installed: {OPEN_APPS}\n" in result.stderr
    assert "Save your work and quit them" in result.stderr
    assert "then run this installer again." in result.stderr
    # Names and process IDs only.
    assert "/Applications" not in result.stderr
    assert _tree(tmp_path / "install") == before
    assert _home_files(tmp_path) == {}
    assert not (tmp_path / "requests.log").exists()
    assert not (tmp_path / "args.log").exists()


def test_sh_an_app_opened_during_the_download_still_stops_the_install(tmp_path: Path) -> None:
    before = _installed(tmp_path)
    alone = _processes(tmp_path, "alone", "  603     1   603 S    /home/a/meshy-dcc\n")
    env = {"SERVICE_PID": "603", "PROCESSES": alone, "PROCESSES_LATER": _shell_path(SERVICE_GROUP)}
    result = _install_sh(tmp_path, env=env)

    assert result.returncode == 1
    assert OPEN_APPS in result.stderr
    assert (tmp_path / "requests.log").exists()
    assert _tree(tmp_path / "install") == before
    assert not (tmp_path / "args.log").exists()


@pytest.mark.parametrize(
    "listing",
    [
        pytest.param("  603     1   603 S    /a b/meshy-dcc\n", id="no app"),
        pytest.param(
            "  603     1   603 S    /a b/meshy-dcc\n  604   603   603 Z    (Blender)\n"
            "  605     1   603 S    /a b/bin/meshy-dcc-server\n  606     1   603 S    dcc-cua\n",
            id="only our own helpers and an app that quit",
        ),
        pytest.param(
            "  603     1   603 S    /a b/meshy-dcc\n"
            "  819     1   819 S    /Applications/Blender.app/Contents/MacOS/Blender\n",
            id="an app in a group of its own",
        ),
    ],
)
def test_sh_installs_when_no_app_would_close_with_the_service(tmp_path: Path, listing: str) -> None:
    env = {"SERVICE_PID": "603", "PROCESSES": _processes(tmp_path, "processes", listing)}
    result = _install_sh(tmp_path, env=env)

    assert result.returncode == 0, result.stderr
    assert (tmp_path / "install" / "meshy-dcc").read_bytes() == SH_BINARY
    assert (tmp_path / "args.log").read_text(encoding="utf-8").splitlines() == [
        "--output human agent-skill --execute",
        "--output human service install",
    ]


def test_sh_without_the_service_step_open_apps_do_not_matter(tmp_path: Path) -> None:
    env = {"SERVICE_PID": "603", "PROCESSES": _shell_path(SERVICE_GROUP)}
    result = _install_sh(tmp_path, env=env, args=("--no-service",))

    assert result.returncode == 0, result.stderr
    assert (tmp_path / "args.log").read_text(encoding="utf-8").splitlines() == ["--output human agent-skill --execute"]


def test_sh_stops_when_the_processes_cannot_be_listed(tmp_path: Path) -> None:
    before = _installed(tmp_path)
    result = _install_sh(tmp_path, env={"SERVICE_PID": "603"})

    assert result.returncode == 1
    assert "could not check which apps would close" in result.stderr
    assert _tree(tmp_path / "install") == before


def test_sh_fails_when_the_service_step_finds_an_app_opened_just_now(tmp_path: Path) -> None:
    binary = b'#!/bin/sh\n[ "$3" != service ] || { echo "Blender (PID 819) is open" >&2; exit 7; }\n'
    result = _run_sh_installer(tmp_path, _manifest(platform="macos-arm64", binary=binary), binary)

    assert result.returncode == 1
    assert "Blender (PID 819) is open" in result.stderr
    assert "Could not finish background service setup" not in result.stderr


SPECIAL_DIR_NAMES = ["dollar$(touch PWNED)x", "tick`touch PWNED`x", "sp ace$HOME"]
UNUSABLE_DIRS = [("{tmp}/a:b", None)]
if os.name != "nt":
    SPECIAL_DIR_NAMES += ['quote"x', "back\\slash\\tx\\cEND"]
    UNUSABLE_DIRS += [("{tmp}/a\nb", None), ("rel/bin", "a:b")]


def _install_sh(tmp_path: Path, **kwargs) -> subprocess.CompletedProcess[str]:
    return _run_sh_installer(tmp_path, _manifest(platform="macos-arm64", binary=SH_BINARY), SH_BINARY, **kwargs)


def _home(tmp_path: Path) -> Path:
    home = tmp_path / "home"
    home.mkdir(exist_ok=True)
    return home


def _home_files(tmp_path: Path) -> dict[str, str]:
    home = _home(tmp_path)
    return {
        path.relative_to(home).as_posix(): path.read_text(encoding="utf-8")
        for path in sorted(home.rglob("*"))
        if path.is_file()
    }


def _path_block(directory: str) -> str:
    # What every release so far has appended to the profile.
    return f'\n# meshy-dcc\nexport PATH="{directory}:$PATH"\n'


def _quoted(directory: str) -> str:
    return re.sub(r'([\\"$`])', r"\\\1", directory)


def _source_and_read_path(tmp_path: Path, profile: Path) -> list[str]:
    result = subprocess.run(
        [_shell(), "-c", 'PATH=/usr/bin:/bin; . "$1" && printf "%s" "$PATH"', "source-profile", _shell_path(profile)],
        capture_output=True,
        env=_isolated_env(tmp_path),
        cwd=tmp_path,
        text=True,
        timeout=30,
        check=False,
    )
    assert result.returncode == 0, result.stderr
    return result.stdout.split(":")


@pytest.mark.parametrize(("shell", "profile"), SH_SHELLS)
@pytest.mark.parametrize("piped_to_bash", [False, True])
def test_sh_default_install_writes_the_same_profile_block_as_before(
    tmp_path: Path, shell: str, profile: str, piped_to_bash: bool
) -> None:
    result = _install_sh(tmp_path, shell=shell, env={"MESHY_DCC_INSTALL_DIR": None}, piped_to_bash=piped_to_bash)

    assert result.returncode == 0, result.stderr
    home = _shell_path(_home(tmp_path))
    assert (_home(tmp_path) / profile).read_text(encoding="utf-8") == (
        f'\n# meshy-dcc\nexport PATH="{home}/.local/bin:$PATH"\n'
    )
    assert sorted(path.name for path in _home(tmp_path).iterdir()) == sorted([".local", profile])
    assert (_home(tmp_path) / ".local" / "bin" / "meshy-dcc").read_bytes() == SH_BINARY
    lines = result.stdout.splitlines()
    assert f"Added {home}/.local/bin to PATH in {home}/{profile}." in lines
    assert "Open a new terminal to run meshy-dcc by name." in lines
    assert lines[-2] == f"Next: run '{home}/.local/bin/meshy-dcc ui' to pick the apps to connect."


@pytest.mark.parametrize(("shell", "profile"), SH_SHELLS)
def test_sh_rerun_keeps_the_line_an_earlier_install_wrote(tmp_path: Path, shell: str, profile: str) -> None:
    home = _shell_path(_home(tmp_path))
    seeded = "# mine\n" + _path_block(f"{home}/.local/bin")
    (_home(tmp_path) / profile).write_text(seeded, encoding="utf-8")

    result = _install_sh(tmp_path, shell=shell, env={"MESHY_DCC_INSTALL_DIR": None})

    assert result.returncode == 0, result.stderr
    assert (_home(tmp_path) / profile).read_text(encoding="utf-8") == seeded
    assert f"{home}/.local/bin is already added to PATH in {home}/{profile}." in result.stdout.splitlines()
    assert "Open a new terminal" not in result.stdout


@pytest.mark.parametrize(
    ("given", "value", "folder"),
    [("argument", "rel/bin", "rel/bin"), ("environment", "./rel/../rel/bin/", "rel/bin"), ("argument", "-", "-")],
)
def test_sh_resolves_a_relative_install_dir_from_the_working_folder(
    tmp_path: Path, given: str, value: str, folder: str
) -> None:
    work = tmp_path / "work"
    work.mkdir()
    if given == "argument":
        result = _install_sh(
            tmp_path, shell="/bin/zsh", args=("--install-dir", value), env={"MESHY_DCC_INSTALL_DIR": None}, cwd=work
        )
    else:
        result = _install_sh(tmp_path, shell="/bin/zsh", env={"MESHY_DCC_INSTALL_DIR": value}, cwd=work)

    assert result.returncode == 0, result.stderr
    installed = _shell_path(work / folder)
    assert (work / folder / "meshy-dcc").read_bytes() == SH_BINARY
    assert _home_files(tmp_path) == {".zshrc": _path_block(installed)}
    assert result.stdout.splitlines()[-2] == f"Next: run '{installed}/meshy-dcc ui' to pick the apps to connect."


@NEEDS_SYMLINKS
@pytest.mark.parametrize("logical_folder_exists", [False, True])
def test_sh_a_relative_install_dir_through_a_symlink_is_the_folder_it_creates(
    tmp_path: Path, logical_folder_exists: bool
) -> None:
    # From user/proj -> real/deep/proj, mkdir puts ../bin in real/deep; the
    # shell's spelling user/bin is another folder, or none.
    real = tmp_path / "real" / "deep" / "proj"
    real.mkdir(parents=True)
    (tmp_path / "user").mkdir()
    link = tmp_path / "user" / "proj"
    link.symlink_to(real, target_is_directory=True)
    if logical_folder_exists:
        (tmp_path / "user" / "bin").mkdir()

    result = _install_sh(tmp_path, shell="/bin/zsh", env={"MESHY_DCC_INSTALL_DIR": "../bin"}, cwd=link)

    assert result.returncode == 0, result.stderr
    installed = tmp_path / "real" / "deep" / "bin"
    assert (installed / "meshy-dcc").read_bytes() == SH_BINARY
    assert not (tmp_path / "user" / "bin" / "meshy-dcc").exists()
    assert _home_files(tmp_path) == {".zshrc": _path_block(str(installed))}


@NEEDS_SYMLINKS
def test_sh_refuses_a_folder_ending_in_a_line_break_reached_through_a_symlink(tmp_path: Path) -> None:
    # layout/link -> real/"tools\n"/bin, so layout/link/.. is real/"tools\n".
    # The given path has no line break; the folder it resolves to ends in one,
    # and a real/tools next to it must not be taken for it.
    target = tmp_path / "real" / "tools\n" / "bin"
    target.mkdir(parents=True)
    sibling = tmp_path / "real" / "tools"
    sibling.mkdir()
    (tmp_path / "layout").mkdir()
    (tmp_path / "layout" / "link").symlink_to(target, target_is_directory=True)

    result = _install_sh(
        tmp_path, shell="/bin/zsh", env={"MESHY_DCC_INSTALL_DIR": f"{_shell_path(tmp_path)}/layout/link/.."}
    )

    assert result.returncode != 0
    assert "Error:" in result.stderr
    assert _home_files(tmp_path) == {}
    assert list(sibling.iterdir()) == []
    left = {path.name for path in tmp_path.iterdir()} - {"bin", "home", "manifest.json", "cli.bin", "requests.log"}
    assert left == {"real", "layout"}
    assert sorted(path.name for path in (tmp_path / "real").iterdir()) == ["tools", "tools\n"]
    assert list((tmp_path / "real" / "tools\n").iterdir()) == [target]


@NEEDS_SYMLINKS
def test_sh_default_install_keeps_the_spelling_of_a_symlinked_home(tmp_path: Path) -> None:
    real_home = tmp_path / "real-home"
    real_home.mkdir()
    home = tmp_path / "linked-home"
    home.symlink_to(real_home, target_is_directory=True)

    result = _install_sh(
        tmp_path,
        shell="/bin/zsh",
        env={"MESHY_DCC_INSTALL_DIR": None, "HOME": str(home), "CFFIXED_USER_HOME": str(home)},
    )

    assert result.returncode == 0, result.stderr
    expected = f'\n# meshy-dcc\nexport PATH="{home}/.local/bin:$PATH"\n'
    assert (real_home / ".zshrc").read_text(encoding="utf-8") == expected


@pytest.mark.parametrize("given", ["argument", "environment"])
def test_sh_expands_a_leading_tilde_in_the_install_dir_to_home(tmp_path: Path, given: str) -> None:
    # As when the usage example's ~/.local/bin is passed in quotes.
    work = tmp_path / "work"
    work.mkdir()
    if given == "argument":
        result = _install_sh(
            tmp_path,
            shell="/bin/zsh",
            args=("--install-dir", "~/tools/bin"),
            env={"MESHY_DCC_INSTALL_DIR": None},
            cwd=work,
        )
    else:
        result = _install_sh(tmp_path, shell="/bin/zsh", env={"MESHY_DCC_INSTALL_DIR": "~/tools/bin"}, cwd=work)

    assert result.returncode == 0, result.stderr
    installed = _home(tmp_path) / "tools" / "bin"
    assert (installed / "meshy-dcc").read_bytes() == SH_BINARY
    assert list(work.iterdir()) == []
    assert (_home(tmp_path) / ".zshrc").read_text(encoding="utf-8") == _path_block(_shell_path(installed))


def test_sh_install_dir_with_a_trailing_slash_matches_the_folder_on_path(tmp_path: Path) -> None:
    installed = _shell_path(tmp_path / "install")
    result = _install_sh(
        tmp_path, shell="/bin/zsh", env={"MESHY_DCC_INSTALL_DIR": f"{installed}/"}, path_prefix=installed
    )

    assert result.returncode == 0, result.stderr
    assert _home_files(tmp_path) == {}
    assert result.stdout.splitlines()[-2] == "Next: run 'meshy-dcc ui' to pick the apps to connect."


@pytest.mark.parametrize(("given", "earlier"), [("{dir}/", "{dir}"), ("{dir}/", "{dir}/"), ("{dir}", "{dir}/")])
def test_sh_install_dir_with_a_trailing_slash_does_not_add_the_line_again(
    tmp_path: Path, given: str, earlier: str
) -> None:
    # Earlier installers wrote the folder as given, trailing / included.
    installed = _shell_path(tmp_path / "install")
    profile = _home(tmp_path) / ".zshrc"
    profile.write_text(_path_block(earlier.format(dir=installed)), encoding="utf-8")

    result = _install_sh(tmp_path, shell="/bin/zsh", env={"MESHY_DCC_INSTALL_DIR": given.format(dir=installed)})

    assert result.returncode == 0, result.stderr
    assert profile.read_text(encoding="utf-8") == _path_block(earlier.format(dir=installed))
    assert f"{installed} is already added to PATH in {_shell_path(profile)}." in result.stdout.splitlines()


def test_sh_a_path_entry_with_a_trailing_slash_counts_as_on_path(tmp_path: Path) -> None:
    installed = _shell_path(tmp_path / "install")
    result = _install_sh(tmp_path, shell="/bin/zsh", path_prefix=f"{installed}/")

    assert result.returncode == 0, result.stderr
    assert _home_files(tmp_path) == {}
    assert result.stdout.splitlines()[-2] == "Next: run 'meshy-dcc ui' to pick the apps to connect."


@pytest.mark.parametrize(
    ("entries", "by_name"),
    [
        (["{old}", "{dir}/"], False),
        (["{old}", "{dir}"], False),
        (["{dir}/", "{old}"], True),
        (["{dir}"], True),
        (["{old}"], False),
        ([], False),
    ],
    ids=[
        "earlier-copy-first-dir-slash",
        "earlier-copy-first",
        "dir-slash-first",
        "only-dir",
        "only-earlier-copy",
        "none",
    ],
)
def test_sh_next_step_names_meshy_dcc_alone_only_when_that_runs_the_new_install(
    tmp_path: Path, entries: list[str], by_name: bool
) -> None:
    # {old} holds an earlier meshy-dcc; the shell runs whichever comes first.
    old = tmp_path / "old"
    old.mkdir()
    with (old / "meshy-dcc").open("w", encoding="utf-8", newline="\n") as stream:
        stream.write("#!/bin/sh\necho old\n")
    (old / "meshy-dcc").chmod(0o755)
    installed = _shell_path(tmp_path / "install")
    prefix = ":".join(entry.format(dir=installed, old=_shell_path(old)) for entry in entries)

    result = _install_sh(tmp_path, shell="/bin/zsh", path_prefix=prefix)

    assert result.returncode == 0, result.stderr
    shown = "meshy-dcc" if by_name else f"{installed}/meshy-dcc"
    assert result.stdout.splitlines()[-3:] == [
        "",
        f"Next: run '{shown} ui' to pick the apps to connect.",
        SEND_TO_HINT,
    ]
    # Only the message changes: the profile line is added when the folder isn't on PATH.
    on_path = any("{dir}" in entry for entry in entries)
    assert _home_files(tmp_path) == ({} if on_path else {".zshrc": _path_block(installed)})


@NEEDS_SYMLINKS
@pytest.mark.parametrize("linked", ["folder", "file"])
def test_sh_next_step_names_meshy_dcc_alone_when_a_symlink_on_path_leads_to_the_new_install(
    tmp_path: Path, linked: str
) -> None:
    install = tmp_path / "install"
    install.mkdir()
    on_path = tmp_path / "linked"
    if linked == "folder":
        on_path.symlink_to(install, target_is_directory=True)
    else:
        on_path.mkdir()
        (on_path / "meshy-dcc").symlink_to(install / "meshy-dcc")

    result = _install_sh(tmp_path, shell="/bin/zsh", path_prefix=f"{on_path}/")

    assert result.returncode == 0, result.stderr
    assert result.stdout.splitlines()[-2] == "Next: run 'meshy-dcc ui' to pick the apps to connect."


EARLIER_SPELLINGS = ["//", "/./"]
if os.name != "nt":
    # A HOME ending in /. Git Bash rewrites a Windows HOME when it starts.
    EARLIER_SPELLINGS.append("home ending in /")


@pytest.mark.parametrize("on_path", [False, True])
@pytest.mark.parametrize("spelling", EARLIER_SPELLINGS)
def test_sh_rerun_finds_the_folder_as_an_earlier_install_spelled_it(
    tmp_path: Path, spelling: str, on_path: bool
) -> None:
    # Earlier installers wrote an absolute folder as given, // and /./ included.
    home = _shell_path(_home(tmp_path))
    if spelling == "home ending in /":
        installed, earlier = f"{home}/.local/bin", f"{home}//.local/bin"
        env = {"MESHY_DCC_INSTALL_DIR": None, "HOME": f"{home}/", "CFFIXED_USER_HOME": f"{home}/"}
        shown_profile = f"{home}//.zshrc"
    else:
        installed, earlier = _shell_path(tmp_path / "install"), f"{_shell_path(tmp_path)}{spelling}install"
        env = {"MESHY_DCC_INSTALL_DIR": earlier}
        shown_profile = f"{home}/.zshrc"
    profile = _home(tmp_path) / ".zshrc"
    profile.write_text(_path_block(earlier), encoding="utf-8")

    result = _install_sh(tmp_path, shell="/bin/zsh", env=env, path_prefix=earlier if on_path else "")

    assert result.returncode == 0, result.stderr
    assert profile.read_text(encoding="utf-8") == _path_block(earlier)
    assert "Open a new terminal" not in result.stdout
    lines = result.stdout.splitlines()
    if on_path:
        assert lines[-2] == "Next: run 'meshy-dcc ui' to pick the apps to connect."
    else:
        assert f"{installed} is already added to PATH in {shown_profile}." in lines


def test_sh_refuses_an_empty_install_dir_argument(tmp_path: Path) -> None:
    work = tmp_path / "work"
    work.mkdir()
    result = _install_sh(
        tmp_path, shell="/bin/zsh", args=("--install-dir", ""), env={"MESHY_DCC_INSTALL_DIR": None}, cwd=work
    )

    assert result.returncode != 0
    assert "Error:" in result.stderr
    assert list(work.iterdir()) == []
    assert _home_files(tmp_path) == {}


@pytest.mark.parametrize("legacy", ["bin", "~/.local/bin"])
def test_sh_warns_about_a_relative_path_line_an_earlier_install_wrote(tmp_path: Path, legacy: str) -> None:
    profile = _home(tmp_path) / ".zshrc"
    profile.write_text(_path_block(legacy), encoding="utf-8")

    result = _install_sh(tmp_path, shell="/bin/zsh")

    assert result.returncode == 0, result.stderr
    # Left for the user to remove; the absolute line is added after it.
    assert profile.read_text(encoding="utf-8") == _path_block(legacy) + _path_block(_shell_path(tmp_path / "install"))
    assert f'  export PATH="{legacy}:$PATH"' in result.stderr.splitlines()
    assert "/.zshrc" in result.stderr


@pytest.mark.parametrize("name", SPECIAL_DIR_NAMES)
def test_sh_quotes_the_install_dir_in_the_path_line(tmp_path: Path, name: str) -> None:
    installed = tmp_path / name
    result = _install_sh(tmp_path, shell="/bin/zsh", env={"MESHY_DCC_INSTALL_DIR": _shell_path(installed)})

    # A backslash also used to break the SHA-256 check (shasum escapes the name).
    assert result.returncode == 0, result.stderr
    assert (installed / "meshy-dcc").read_bytes() == SH_BINARY
    profile = _home(tmp_path) / ".zshrc"
    assert _source_and_read_path(tmp_path, profile)[0] == _shell_path(installed)
    assert not list(tmp_path.rglob("PWNED"))
    lines = result.stdout.splitlines()
    assert f"Added {_shell_path(installed)} to PATH in {_shell_path(profile)}." in lines
    assert lines[-2] == f"Next: run '{_shell_path(installed)}/meshy-dcc ui' to pick the apps to connect."


@pytest.mark.parametrize("piped_to_bash", [False, True])
def test_sh_prints_the_path_line_as_is(tmp_path: Path, piped_to_bash: bool) -> None:
    # Outside Windows, the last name has backslashes echo would read as escapes.
    installed = _shell_path(tmp_path / SPECIAL_DIR_NAMES[-1])
    result = _install_sh(tmp_path, env={"MESHY_DCC_INSTALL_DIR": installed}, piped_to_bash=piped_to_bash)

    assert result.returncode == 0, result.stderr
    lines = result.stdout.splitlines()
    assert f"Add {installed} to PATH to run meshy-dcc from any terminal:" in lines
    assert f'  export PATH="{_quoted(installed)}:$PATH"' in lines
    assert lines[-2] == f"Next: run '{installed}/meshy-dcc ui' to pick the apps to connect."


@pytest.mark.parametrize(("value", "work"), UNUSABLE_DIRS)
def test_sh_refuses_an_install_dir_that_cannot_go_on_path(tmp_path: Path, value: str, work: str | None) -> None:
    cwd = None
    if work is not None:
        # A relative folder under a working folder with ':'.
        cwd = tmp_path / work
        cwd.mkdir()
    value = value.format(tmp=_shell_path(tmp_path))
    result = _install_sh(tmp_path, shell="/bin/zsh", env={"MESHY_DCC_INSTALL_DIR": value}, cwd=cwd)

    assert result.returncode != 0
    assert "Error:" in result.stderr
    assert _home_files(tmp_path) == {}
    # Refused before anything is created.
    left = {path.name for path in tmp_path.iterdir()} - {"bin", "home", "manifest.json", "cli.bin", "requests.log"}
    assert left == ({work} if work else set())
    assert cwd is None or list(cwd.iterdir()) == []


@pytest.mark.parametrize(("shell", "profile"), SH_SHELLS)
def test_sh_writes_the_zsh_line_in_zdotdir(tmp_path: Path, shell: str, profile: str) -> None:
    zdotdir = _home(tmp_path) / ".config" / "zsh"
    zdotdir.mkdir(parents=True)

    result = _install_sh(tmp_path, shell=shell, env={"ZDOTDIR": _shell_path(zdotdir)})

    assert result.returncode == 0, result.stderr
    written = ".config/zsh/.zshrc" if shell.endswith("zsh") else profile
    assert _home_files(tmp_path) == {written: _path_block(_shell_path(tmp_path / "install"))}


@pytest.mark.parametrize("commented", ["# {line}", "#{line}", "# old: {line}"])
def test_sh_adds_the_line_when_the_profile_only_has_it_commented_out(tmp_path: Path, commented: str) -> None:
    installed = _shell_path(tmp_path / "install")
    seeded = "\n# meshy-dcc\n" + commented.format(line=f'export PATH="{installed}:$PATH"') + "\n"
    profile = _home(tmp_path) / ".zshrc"
    profile.write_text(seeded, encoding="utf-8")

    result = _install_sh(tmp_path, shell="/bin/zsh")

    assert result.returncode == 0, result.stderr
    assert profile.read_text(encoding="utf-8") == seeded + _path_block(installed)
    assert "Open a new terminal to run meshy-dcc by name." in result.stdout.splitlines()


@pytest.mark.parametrize(("shell", "profile"), SH_SHELLS)
def test_sh_matches_the_whole_line_ignoring_surrounding_blanks(tmp_path: Path, shell: str, profile: str) -> None:
    installed = _shell_path(tmp_path / "install")
    seeded = f'# mine\n  \texport PATH="{installed}:$PATH" \t\n'
    path = _home(tmp_path) / profile
    path.write_text(seeded, encoding="utf-8")

    result = _install_sh(tmp_path, shell=shell)

    assert result.returncode == 0, result.stderr
    assert path.read_text(encoding="utf-8") == seeded
    assert f"{installed} is already added to PATH in {_shell_path(path)}." in result.stdout.splitlines()
    assert "Open a new terminal" not in result.stdout


UNWRITABLE_PROFILES = ["missing folder"]
if os.name != "nt" and os.geteuid() != 0:
    UNWRITABLE_PROFILES.append("read-only file")


@pytest.mark.parametrize("unwritable", UNWRITABLE_PROFILES)
def test_sh_an_unwritable_profile_does_not_fail_the_install(tmp_path: Path, unwritable: str) -> None:
    installed = _shell_path(tmp_path / "install")
    if unwritable == "missing folder":
        profile = _home(tmp_path) / "missing" / ".zshrc"
        env = {"ZDOTDIR": _shell_path(profile.parent)}
    else:
        profile = _home(tmp_path) / ".zshrc"
        profile.write_text("# managed elsewhere\n", encoding="utf-8")
        profile.chmod(0o444)
        env = {}

    result = _install_sh(tmp_path, shell="/bin/zsh", env=env)

    assert result.returncode == 0, result.stderr
    assert _home_files(tmp_path) == ({} if unwritable == "missing folder" else {".zshrc": "# managed elsewhere\n"})
    lines = result.stdout.splitlines()
    assert (
        f"Could not write to {_shell_path(profile)}. Add this line to it to run meshy-dcc from any terminal:" in lines
    )
    assert f'  export PATH="{installed}:$PATH"' in lines
    assert "Open a new terminal" not in result.stdout
    assert (tmp_path / "install" / "meshy-dcc").read_bytes() == SH_BINARY


@pytest.mark.parametrize(("shell", "profile"), SH_SHELLS)
@pytest.mark.parametrize("given", ["--no-modify-path", "1", "true", "YES"])
def test_sh_no_modify_path_leaves_profiles_unchanged(tmp_path: Path, shell: str, profile: str, given: str) -> None:
    (_home(tmp_path) / profile).write_text("# mine\n", encoding="utf-8")
    if given == "--no-modify-path":
        result = _install_sh(tmp_path, shell=shell, args=(given,))
    else:
        result = _install_sh(tmp_path, shell=shell, env={"MESHY_DCC_NO_MODIFY_PATH": given})

    assert result.returncode == 0, result.stderr
    assert _home_files(tmp_path) == {profile: "# mine\n"}
    installed = _shell_path(tmp_path / "install")
    lines = result.stdout.splitlines()
    assert f"Add {installed} to PATH to run meshy-dcc from any terminal:" in lines
    assert f'  export PATH="{installed}:$PATH"' in lines
    assert "Open a new terminal" not in result.stdout


@pytest.mark.parametrize("value", ["", "0", "false", "No", "OFF"])
def test_sh_no_modify_path_set_to_off_still_adds_the_line(tmp_path: Path, value: str) -> None:
    result = _install_sh(tmp_path, shell="/bin/zsh", env={"MESHY_DCC_NO_MODIFY_PATH": value})

    assert result.returncode == 0, result.stderr
    assert _home_files(tmp_path) == {".zshrc": _path_block(_shell_path(tmp_path / "install"))}


def test_sh_usage_and_readme_document_no_modify_path(tmp_path: Path) -> None:
    result = _install_sh(tmp_path, args=("--help",))

    assert result.returncode == 0, result.stderr
    assert "--no-modify-path" in result.stdout
    assert "MESHY_DCC_NO_MODIFY_PATH" in result.stdout
    assert "MESHY_DCC_NO_MODIFY_PATH=1" in (ROOT / "README.md").read_text(encoding="utf-8")


@pytest.mark.parametrize(
    ("os_name", "arch", "libc", "message"),
    [
        ("Darwin", "x86_64", "", "Apple Silicon Macs only (this Mac is x86_64)"),
        ("Linux", "aarch64", "glibc 2.39", "Linux on x86_64 only (this machine is aarch64)"),
        ("Linux", "x86_64", "glibc 2.17", "needs glibc 2.28 or newer (this system has glibc 2.17)"),
        ("Linux", "x86_64", "glibc 1.99", "needs glibc 2.28 or newer (this system has glibc 1.99)"),
        *[
            ("Linux", "x86_64", libc, "could not read this system's glibc version")
            for libc in ("", "undefined", "musl 3.0", "unknown variable 9.9", "glibc", "glibc x.y", "glibc 3.x")
        ],
        ("FreeBSD", "amd64", "", "not for FreeBSD/amd64"),
    ],
)
def test_sh_refuses_unpublished_platforms_before_download(
    tmp_path: Path, os_name: str, arch: str, libc: str, message: str
) -> None:
    binary = b"never downloaded"
    result = _run_sh_installer(
        tmp_path, _manifest(platform="macos-arm64", binary=binary), binary, os_name, arch, env={"LIBC_VERSION": libc}
    )

    assert result.returncode != 0
    assert message in result.stderr
    assert not (tmp_path / "requests.log").exists()
    assert not (tmp_path / "install").exists()


@pytest.mark.parametrize("glibc", ["2.28", "2.35", "2.100", "3.0"])
@pytest.mark.parametrize("source", ["cdn", "github"])
def test_sh_installs_the_linux_build_under_each_sources_name(tmp_path: Path, source: str, glibc: str) -> None:
    result = _run_sh_installer(
        tmp_path,
        _manifest(platform="linux-x86_64", binary=SH_BINARY, source=source),
        SH_BINARY,
        "Linux",
        "x86_64",
        unreachable="https://cdn.meshy.ai/ https://cdn.meshy.cn/" if source == "github" else "",
        env={"LIBC_VERSION": f"glibc {glibc}"},
    )

    assert result.returncode == 0, result.stderr
    assert (tmp_path / "install" / "meshy-dcc").read_bytes() == SH_BINARY
    base, label = {
        "cdn": (f"{OFFICIAL_RELEASE}/v0-2-0", "linux-x64"),
        "github": (f"{GITHUB_RELEASES}/download/v0.2.0", "linux-x86_64"),
    }[source]
    assert (tmp_path / "requests.log").read_text(encoding="utf-8").splitlines()[-3:] == [
        f"{base}/meshy-dcc-update-manifest-{label}.json",
        f"{base}/meshy-dcc-{label}",
        f"{base}/meshy-dcc-server-{label}",
    ]
    assert "--output human service install" in (tmp_path / "args.log").read_text(encoding="utf-8")


@pytest.mark.parametrize(
    ("shell", "profile"), [("/bin/bash", ".bashrc"), ("/usr/bin/zsh", ".zshrc"), ("/usr/bin/fish", None)]
)
def test_sh_on_linux_edits_the_profile_a_new_terminal_reads(tmp_path: Path, shell: str, profile: str | None) -> None:
    manifest = _manifest(platform="linux-x86_64", binary=SH_BINARY)
    result = _run_sh_installer(tmp_path, manifest, SH_BINARY, "Linux", "x86_64", shell=shell)

    assert result.returncode == 0, result.stderr
    block = _path_block(_shell_path(tmp_path / "install"))
    assert _home_files(tmp_path) == ({profile: block} if profile else {})
    if profile is None:
        assert block.splitlines()[-1] in result.stdout


# As `meshy-dcc service install` without systemd: it explains and exits with 0.
def test_sh_on_linux_passes_on_what_the_service_setup_says(tmp_path: Path) -> None:
    binary = b'#!/bin/sh\ncase "$*" in *"service install") echo "Links only: systemd is not running." ;; esac\n'
    manifest = _manifest(platform="linux-x86_64", binary=binary)
    result = _run_sh_installer(tmp_path, manifest, binary, "Linux", "x86_64")

    assert result.returncode == 0, result.stderr
    assert "Links only: systemd is not running." in result.stdout
    assert "Could not finish" not in result.stderr


def test_sh_uses_cdn_meshy_cn_when_cdn_meshy_ai_is_unreachable(tmp_path: Path) -> None:
    binary = b'#!/bin/sh\necho "$*" >> "$ARG_LOG"\n'
    result = _run_sh_installer(
        tmp_path, _manifest(platform="macos-arm64", binary=binary), binary, unreachable="https://cdn.meshy.ai/"
    )

    assert result.returncode == 0, result.stderr
    requests = (tmp_path / "requests.log").read_text(encoding="utf-8").splitlines()
    cn = "https://cdn.meshy.cn/meshy-dcc-core/v0-2-0"
    assert requests == [
        f"{OFFICIAL_RELEASE}/latest.txt",
        "https://cdn.meshy.cn/meshy-dcc-core/latest.txt",
        f"{OFFICIAL_RELEASE}/v0-2-0/meshy-dcc-update-manifest-macos-arm64.json",
        f"{cn}/meshy-dcc-update-manifest-macos-arm64.json",
        f"{cn}/meshy-dcc-macos-arm64",
        f"{cn}/meshy-dcc-server-macos-arm64",
    ]


def test_sh_falls_back_to_the_github_release_when_both_cdn_hosts_are_unreachable(tmp_path: Path) -> None:
    binary = b'#!/bin/sh\necho "$*" >> "$ARG_LOG"\n'
    result = _run_sh_installer(
        tmp_path,
        _manifest(platform="macos-arm64", binary=binary, source="github"),
        binary,
        unreachable="https://cdn.meshy.ai/ https://cdn.meshy.cn/",
    )

    assert result.returncode == 0, result.stderr
    assert (tmp_path / "install" / "meshy-dcc").read_bytes() == binary
    requests = (tmp_path / "requests.log").read_text(encoding="utf-8").splitlines()
    assert requests == [
        f"{OFFICIAL_RELEASE}/latest.txt",
        "https://cdn.meshy.cn/meshy-dcc-core/latest.txt",
        f"{GITHUB_RELEASES}/latest",
        f"{OFFICIAL_RELEASE}/v0-2-0/meshy-dcc-update-manifest-macos-arm64.json",
        "https://cdn.meshy.cn/meshy-dcc-core/v0-2-0/meshy-dcc-update-manifest-macos-arm64.json",
        f"{GITHUB_RELEASES}/download/v0.2.0/meshy-dcc-update-manifest-macos-arm64.json",
        f"{GITHUB_RELEASES}/download/v0.2.0/meshy-dcc-macos-arm64",
        f"{GITHUB_RELEASES}/download/v0.2.0/meshy-dcc-server-macos-arm64",
    ]


def test_sh_a_failed_check_does_not_move_to_another_source(tmp_path: Path) -> None:
    binary = b"tampered"
    result = _run_sh_installer(tmp_path, _manifest(platform="macos-arm64", binary=binary, sha256="0" * 64), binary)

    assert result.returncode != 0
    requests = (tmp_path / "requests.log").read_text(encoding="utf-8").splitlines()
    assert not any(url.startswith(f"{GITHUB_RELEASES}/download") for url in requests)


def test_sh_checksum_mismatch_preserves_existing_binary(tmp_path: Path) -> None:
    install_dir = tmp_path / "install"
    install_dir.mkdir()
    target = install_dir / "meshy-dcc"
    target.write_bytes(b"known good")
    binary = b"tampered"
    result = _run_sh_installer(
        tmp_path,
        _manifest(platform="macos-arm64", binary=binary, sha256="0" * 64),
        binary,
    )

    assert result.returncode != 0
    assert "SHA-256" in result.stderr
    assert target.read_bytes() == b"known good"


def test_sh_rejects_non_official_asset_before_download(tmp_path: Path) -> None:
    binary = b"must not download"
    result = _run_sh_installer(
        tmp_path,
        _manifest(
            platform="macos-arm64",
            binary=binary,
            url="https://example.invalid/meshy-dcc-macos-arm64",
        ),
        binary,
    )

    assert result.returncode != 0
    assert "official" in result.stderr.lower()
    requests = (tmp_path / "requests.log").read_text(encoding="utf-8").splitlines()
    assert requests == [
        f"{OFFICIAL_RELEASE}/latest.txt",
        f"{OFFICIAL_RELEASE}/v0-2-0/meshy-dcc-update-manifest-macos-arm64.json",
    ]
    assert not (tmp_path / "install" / "meshy-dcc").exists()


def test_powershell_latest_uses_manifest_pinned_url_and_installs_verified_binary(
    tmp_path: Path,
) -> None:
    binary = b"verified windows cli"
    result = _run_ps_installer(
        tmp_path,
        _manifest(platform="windows-x86_64", binary=binary),
        binary,
    )

    assert result.returncode == 0, result.stderr
    assert SEND_TO_HINT in result.stdout
    assert (tmp_path / "install" / "meshy-dcc.exe").read_bytes() == binary
    assert (tmp_path / "install" / "meshy-dcc-server.exe").read_bytes() == binary
    assert not (tmp_path / "install" / "meshy-dcc-server.exe").samefile(tmp_path / "install" / "meshy-dcc.exe")
    requests = (tmp_path / "requests.log").read_text(encoding="utf-8").splitlines()
    assert requests == [
        f"{OFFICIAL_RELEASE}/v0-2-0/meshy-dcc-update-manifest-windows-x64.json",
        f"{OFFICIAL_RELEASE}/v0-2-0/meshy-dcc-windows-x64.exe",
        f"{OFFICIAL_RELEASE}/v0-2-0/meshy-dcc-server-windows-x64.exe",
    ]


def test_powershell_installs_the_launcher_when_the_manifest_lists_it(tmp_path: Path) -> None:
    binary = b"verified windows cli"
    result = _run_ps_installer(
        tmp_path,
        _manifest(platform="windows-x86_64", binary=binary, launcher=True),
        binary,
    )

    assert result.returncode == 0, result.stderr
    assert (tmp_path / "install" / "meshy-dcc-launcher.exe").read_bytes() == binary
    requests = (tmp_path / "requests.log").read_text(encoding="utf-8").splitlines()
    assert requests[-1] == f"{OFFICIAL_RELEASE}/v0-2-0/meshy-dcc-launcher-windows-x64.exe"


def test_powershell_launcher_checksum_mismatch_installs_nothing(tmp_path: Path) -> None:
    binary = b"verified windows cli"
    manifest = _manifest(platform="windows-x86_64", binary=binary, launcher=True)
    manifest["meshy-dcc-launcher"]["sha256"] = "0" * 64
    result = _run_ps_installer(tmp_path, manifest, binary)

    assert result.returncode != 0
    assert "SHA-256" in result.stderr
    assert not (tmp_path / "install" / "meshy-dcc.exe").exists()
    assert not (tmp_path / "install" / "meshy-dcc-launcher.exe").exists()


@pytest.mark.skipif(os.name == "nt", reason="Git Bash emulates Unix symlinks with copies")
@pytest.mark.parametrize("transitional", [False, True])
@pytest.mark.parametrize("upgrade", [False, True])
def test_sh_multicall_installs_a_relative_server_link(tmp_path: Path, transitional: bool, upgrade: bool) -> None:
    install_dir = tmp_path / "install"
    cli = install_dir / "meshy-dcc"
    server = install_dir / "meshy-dcc-server"
    if upgrade:
        install_dir.mkdir()
        cli.write_bytes(b"old-0.3-cli")
        server.write_bytes(b"old-0.3-server")
    binary = b'#!/bin/sh\necho "$*" >> "$ARG_LOG"\n'
    manifest = _manifest(platform="macos-arm64", binary=binary)
    if transitional:
        manifest["meshy-dcc-server"] = dict(manifest["meshy-dcc"])
    else:
        manifest.pop("meshy-dcc-server")
    result = _run_sh_installer(tmp_path, manifest, binary)

    assert result.returncode == 0, result.stderr
    assert cli.read_bytes() == binary
    assert server.readlink() == Path("meshy-dcc")
    assert server.samefile(cli)
    requests = (tmp_path / "requests.log").read_text(encoding="utf-8").splitlines()
    assert not any("meshy-dcc-server-" in url for url in requests)

    # A self-update replaces the CLI atomically. The old command must still
    # launch the new image with the name and arguments that select server mode.
    new = install_dir / "new"
    new.write_bytes(b'#!/bin/sh\necho "updated ${0##*/} $*"\n')
    new.chmod(0o755)
    new.replace(cli)
    assert subprocess.check_output([server, "sidecar", "--help"], text=True).strip() == (
        "updated meshy-dcc-server sidecar --help"
    )

    rerun = _run_sh_installer(tmp_path, manifest, binary)
    assert rerun.returncode == 0, rerun.stderr
    assert server.readlink() == Path("meshy-dcc")
    assert server.read_bytes() == binary


@pytest.mark.parametrize("transitional", [False, True])
@pytest.mark.parametrize("upgrade", [False, True])
def test_powershell_multicall_installs_a_server_hard_link(tmp_path: Path, transitional: bool, upgrade: bool) -> None:
    install_dir = tmp_path / "install"
    cli = install_dir / "meshy-dcc.exe"
    server = install_dir / "meshy-dcc-server.exe"
    if upgrade:
        install_dir.mkdir()
        cli.write_bytes(b"old-0.3-cli")
        server.write_bytes(b"old-0.3-server")
    binary = b"verified windows multicall cli"
    manifest = _manifest(platform="windows-x86_64", binary=binary, launcher=True)
    if transitional:
        manifest["meshy-dcc-server"] = dict(manifest["meshy-dcc"])
    else:
        manifest.pop("meshy-dcc-server")
    result = _run_ps_installer(tmp_path, manifest, binary)

    assert result.returncode == 0, result.stderr
    assert cli.read_bytes() == binary
    assert server.samefile(cli)
    assert not server.is_symlink()
    assert (install_dir / "meshy-dcc-launcher.exe").read_bytes() == binary
    requests = (tmp_path / "requests.log").read_text(encoding="utf-8").splitlines()
    assert not any("meshy-dcc-server-" in url for url in requests)
    # Both filenames already share a file on a repeated install.
    rerun = _run_ps_installer(tmp_path, manifest, binary)
    assert rerun.returncode == 0, rerun.stderr
    assert server.samefile(cli)


@pytest.mark.skipif(os.name != "nt", reason="Windows locks mapped executables")
def test_powershell_can_replace_both_names_of_a_running_binary(tmp_path: Path) -> None:
    install_dir = tmp_path / "install"
    install_dir.mkdir()
    cli = install_dir / "meshy-dcc.exe"
    server = install_dir / "meshy-dcc-server.exe"
    shutil.copyfile(Path(os.environ["SYSTEMROOT"]) / "System32" / "ping.exe", cli)
    server.hardlink_to(cli)
    binary = b"verified replacement"
    manifest = _manifest(platform="windows-x86_64", binary=binary)
    manifest.pop("meshy-dcc-server")
    with subprocess.Popen([cli, "-n", "60", "127.0.0.1"], stdout=subprocess.DEVNULL) as old:
        try:
            result = _run_ps_installer(tmp_path, manifest, binary)
            assert result.returncode == 0, result.stderr
            assert old.poll() is None
            assert cli.read_bytes() == binary
            assert server.samefile(cli)
        finally:
            old.terminate()
    rerun = _run_ps_installer(tmp_path, manifest, binary)
    assert rerun.returncode == 0, rerun.stderr
    assert set(install_dir.iterdir()) == {server, cli}


def test_powershell_retries_only_retired_installer_backups(tmp_path: Path) -> None:
    install_dir = tmp_path / "install"
    install_dir.mkdir()
    stem = ".meshy-dcc-12345678-1234-1234-1234-123456789abc.exe"
    retired = install_dir / (stem + ".retired")
    rollback = install_dir / (stem + ".old")
    other = install_dir / ".meshy-dcc-project.exe.retired"
    for file in (retired, rollback, other):
        file.write_bytes(b"keep unless retired")
    binary = b"verified replacement"
    manifest = _manifest(platform="windows-x86_64", binary=binary)
    result = _run_ps_installer(tmp_path, manifest, binary)
    assert result.returncode == 0, result.stderr
    assert not retired.exists()
    assert rollback.read_bytes() == other.read_bytes() == b"keep unless retired"


def test_powershell_restores_server_if_cli_replacement_fails(tmp_path: Path) -> None:
    install_dir = tmp_path / "install"
    cli = install_dir / "meshy-dcc.exe"
    cli.mkdir(parents=True)
    server = install_dir / "meshy-dcc-server.exe"
    server.write_bytes(b"old-server")
    binary = b"verified replacement"
    manifest = _manifest(platform="windows-x86_64", binary=binary)
    manifest.pop("meshy-dcc-server")
    result = _run_ps_installer(tmp_path, manifest, binary)
    assert result.returncode != 0
    assert server.read_bytes() == b"old-server"
    assert set(install_dir.iterdir()) == {server, cli}


def test_powershell_failed_link_preserves_both_binaries(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    install_dir = tmp_path / "install"
    install_dir.mkdir()
    cli = install_dir / "meshy-dcc.exe"
    server = install_dir / "meshy-dcc-server.exe"
    cli.write_bytes(b"old-cli")
    server.write_bytes(b"old-server")
    binary = b"new"
    manifest = _manifest(platform="windows-x86_64", binary=binary)
    manifest.pop("meshy-dcc-server")
    monkeypatch.setenv("TEST_NO_HARD_LINKS", "1")
    result = _run_ps_installer(tmp_path, manifest, binary)

    assert result.returncode != 0
    assert "hard link" in result.stderr.lower()
    assert cli.read_bytes() == b"old-cli"
    assert server.read_bytes() == b"old-server"
    assert set(install_dir.iterdir()) == {server, cli}


def test_powershell_checksum_mismatch_preserves_existing_binary(tmp_path: Path) -> None:
    install_dir = tmp_path / "install"
    install_dir.mkdir()
    target = install_dir / "meshy-dcc.exe"
    target.write_bytes(b"known good")
    binary = b"tampered"
    result = _run_ps_installer(
        tmp_path,
        _manifest(platform="windows-x86_64", binary=binary, sha256="0" * 64),
        binary,
    )

    assert result.returncode != 0
    assert "SHA-256" in result.stderr
    assert target.read_bytes() == b"known good"


def test_powershell_rejects_non_official_asset_before_download(tmp_path: Path) -> None:
    binary = b"must not download"
    result = _run_ps_installer(
        tmp_path,
        _manifest(
            platform="windows-x86_64",
            binary=binary,
            url="https://example.invalid/meshy-dcc-windows-x86_64.exe",
        ),
        binary,
    )

    assert result.returncode != 0
    assert "official release" in result.stderr.lower()
    requests = (tmp_path / "requests.log").read_text(encoding="utf-8").splitlines()
    assert requests == [
        f"{OFFICIAL_RELEASE}/v0-2-0/meshy-dcc-update-manifest-windows-x64.json",
    ]
    assert not (tmp_path / "install" / "meshy-dcc.exe").exists()


def test_powershell_migration_keeps_other_tools_and_unknown_or_managed_copies(tmp_path: Path) -> None:
    script = ROOT / "packaging/windows/install-path.ps1"
    wrapper = tmp_path / "test.ps1"
    wrapper.write_text(
        r"""
$ErrorActionPreference = "Stop"
. $env:HELPER
$raw = '%USERPROFILE%\.local\bin;;C:\Tools;C:\App\;'
if ((Edit-Path $raw 'C:\App' 'add') -cne 'C:\App;%USERPROFILE%\.local\bin;;C:\Tools;') { throw 'prepend' }
if ((Edit-Path $raw 'C:\App' 'remove') -cne '%USERPROFILE%\.local\bin;;C:\Tools;') { throw 'remove' }
$bin = $env:BIN_DIR
$cli = Join-Path $bin 'meshy-dcc.exe'
$server = Join-Path $bin 'meshy-dcc-server.exe'
$launcher = Join-Path $bin 'meshy-dcc-launcher.exe'
$managed = Join-Path $bin 'meshy-dcc.package-manager.json'
$other = Join-Path $bin 'other.exe'
foreach ($file in @($cli, $server, $launcher, $other)) { [IO.File]::WriteAllText($file, 'fixture') }
$hash = (Get-FileHash -LiteralPath $cli).Hash
$records = @([pscustomobject]@{version='0.4.0'; cli=$hash; server=$hash; launcher=$hash})
[IO.File]::WriteAllText($managed, '{}')
if (Remove-ScriptInstall $bin '0.4.3' $records) { throw 'package manager' }
[IO.File]::Delete($managed)
if (Remove-ScriptInstall $bin '0.4.0-rc.1' $records) { throw 'newer' }
[IO.File]::WriteAllText($launcher, 'someone else')
if (Remove-ScriptInstall $bin '0.4.3' $records) { throw 'unknown' }
if ([IO.File]::ReadAllText($launcher) -ne 'someone else') { throw 'changed' }
[IO.File]::WriteAllText($launcher, 'fixture')
if (!(Remove-ScriptInstall $bin '0.4.3-rc.1' $records)) { throw 'verified' }
if ((Test-Path $cli) -or (Test-Path $server) -or (Test-Path $launcher)) { throw 'left behind' }
if ([IO.File]::ReadAllText($other) -ne 'fixture') { throw 'other' }
""",
        encoding="utf-8",
    )
    bin_dir = tmp_path / ".local/bin"
    bin_dir.mkdir(parents=True)
    subprocess.run(
        [_powershell(), "-NoProfile", "-File", str(wrapper)],
        env={**_isolated_env(tmp_path), "HELPER": str(script), "BIN_DIR": str(bin_dir)},
        check=True,
        timeout=30,
    )


def test_powershell_migration_retries_every_subset_of_a_verified_install(tmp_path: Path) -> None:
    wrapper = tmp_path / "retry.ps1"
    wrapper.write_text(
        r"""
. $env:HELPER
$bin = $env:BIN_DIR
$files = @('meshy-dcc.exe', 'meshy-dcc-server.exe', 'meshy-dcc-launcher.exe') |
    ForEach-Object { Join-Path $bin $_ }
$hashes = foreach ($file in $files) {
    [IO.File]::WriteAllText($file, $file)
    Get-BinaryHash $file
    [IO.File]::Delete($file)
}
$records = @([pscustomobject]@{version='0.3.0'; cli=$hashes[0]; server=$hashes[1]; launcher=$hashes[2]})
foreach ($mask in 1..7) {
    foreach ($i in 0..2) {
        if ($mask -band (1 -shl $i)) { [IO.File]::WriteAllText($files[$i], $files[$i]) }
    }
    if (!(Remove-ScriptInstall $bin '0.4.3' $records)) { throw "retry failed: $mask" }
    foreach ($file in $files) {
        if (Test-Path -LiteralPath $file) { throw "retry skipped: $mask $file" }
    }
}
[IO.File]::WriteAllText($files[1], $files[1])
[IO.File]::WriteAllText($files[2], 'different')
if (Remove-ScriptInstall $bin '0.4.3' $records) { throw 'unknown partial install' }
if ([IO.File]::ReadAllText($files[1]) -ne $files[1]) { throw 'partial deletion' }
if ([IO.File]::ReadAllText($files[2]) -ne 'different') { throw 'foreign file' }
""",
        encoding="utf-8",
    )
    subprocess.run(
        [_powershell(), "-NoProfile", "-File", str(wrapper)],
        env={
            **_isolated_env(tmp_path),
            "HELPER": str(ROOT / "packaging/windows/install-path.ps1"),
            "BIN_DIR": str(tmp_path),
        },
        check=True,
        timeout=30,
    )
