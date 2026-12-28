"""The Windows installer, run for real: its pages, and silent installs.

It changes the current user's registry, PATH and Start menu and starts the
gateway, so it runs only where MESHY_DCC_TEST_INSTALLER_BIN names a folder with
a release's meshy-dcc.exe and meshy-dcc-launcher.exe (the CI job does). Run it
with --noconftest: conftest.py points this process at a test gateway.
MESHY_DCC_TEST_INSTALLER_SHOTS names a folder for screenshots of the pages.
"""

from __future__ import annotations

import contextlib
import ctypes
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time
import urllib.request

import pytest

ROOT = Path(__file__).resolve().parents[1]
BIN_DIR = os.environ.get("MESHY_DCC_TEST_INSTALLER_BIN", "")

if sys.platform != "win32" or not BIN_DIR:
    pytest.skip("installs Meshy DCC for the current Windows user", allow_module_level=True)

import winreg  # noqa: E402

from PIL import Image  # noqa: E402
from PIL import ImageGrab  # noqa: E402

INSTALL_DIR = Path(os.environ["LOCALAPPDATA"]) / "Programs" / "Meshy DCC"
SHORTCUT = Path(os.environ["APPDATA"]) / "Microsoft/Windows/Start Menu/Programs/Meshy DCC.lnk"
RUN_KEY = r"Software\Microsoft\Windows\CurrentVersion\Run"
LINK_KEY = r"Software\Classes\meshy-dcc\shell\open\command"
UNINSTALL_KEY = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\MeshyDCC"

LANGUAGES = {
    "English": (
        "Meshy DCC is installed",
        "Return to the web page to continue sending.\r\n\r\nYou can also open Meshy DCC from the Start menu.",
        "Open Meshy DCC",
        "One step left to finish setup",
        "\r\n\r\nOpen a new terminal and run:\r\nmeshy-dcc service install",
    ),
    "SimpChinese": (
        "Meshy DCC 已安装好",
        "回到网页即可继续发送。\r\n\r\n也可以随时从开始菜单打开 Meshy DCC。",
        "打开 Meshy DCC",
        "还差一步：设置后台服务",  # noqa: RUF001
        "Meshy DCC 已安装，但后台服务和 meshy-dcc:// 链接未设置成功。"  # noqa: RUF001
        "\r\n\r\n请打开新的终端运行：\r\nmeshy-dcc service install",  # noqa: RUF001
    ),
}

FINISH = {"English": "&Finish", "SimpChinese": "完成(&F)"}

GWL_STYLE = -16
SS_TYPEMASK = 0x1F
SS_BITMAP = 0x0E
BM_GETCHECK = 0x00F0
BM_CLICK = 0x00F5
WM_GETTEXT = 0x000D
SPI_SETLOGICALDPIOVERRIDE = 0x009F

user32 = ctypes.WinDLL("user32", use_last_error=True)
user32.SendMessageW.argtypes = [ctypes.c_void_p, ctypes.c_uint, ctypes.c_size_t, ctypes.c_void_p]
user32.SendMessageW.restype = ctypes.c_ssize_t
user32.PostMessageW.argtypes = user32.SendMessageW.argtypes
# Screenshots and window positions in the screen's own pixels at every scale.
ctypes.WinDLL("shcore").SetProcessDpiAwareness(2)
WindowProc = ctypes.WINFUNCTYPE(ctypes.c_int, ctypes.c_void_p, ctypes.c_void_p)


def _build(out: Path, bin_dir: Path, language: str) -> Path:
    """Build the installer with only ``language``, so any Windows shows it."""
    other = next(name for name in LANGUAGES if name != language)
    source = (ROOT / "packaging/windows/meshy-dcc.nsi").read_text(encoding="utf-8")
    dropped = (f'MUI_LANGUAGE "{other}"', f"${{LANG_{other.upper()}}}")
    script = out / f"{language}.nsi"
    script.write_text(
        "\n".join(line for line in source.splitlines() if not any(text in line for text in dropped)),
        encoding="utf-8",
    )
    installer = out / f"{language}.exe"
    subprocess.run(
        [
            "makensis",
            "-V2",
            "-INPUTCHARSET",
            "UTF8",
            "-DVERSION=0.4.3",
            "-DVI_VERSION=0.4.3.0",
            f"-DBIN_DIR={bin_dir}",
            f"-DICON={ROOT / 'packaging/windows/meshy-dcc.ico'}",
            f"-DLOGO_DIR={ROOT / 'packaging/windows'}",
            f"-DOUT_FILE={installer}",
            str(script),
        ],
        check=True,
    )
    return installer


@contextlib.contextmanager
def _running(installer: Path):
    """Run ``installer``; a failed test takes a screenshot and ends it."""
    with subprocess.Popen([str(installer)]) as process:
        try:
            yield process
        except BaseException:
            _screenshot(f"failed-{installer.stem}")
            raise
        finally:
            process.kill()


def _text(window: int) -> str:
    buffer = ctypes.create_unicode_buffer(2048)
    user32.SendMessageW(window, WM_GETTEXT, len(buffer), buffer)
    return buffer.value


def _class(window: int) -> str:
    buffer = ctypes.create_unicode_buffer(256)
    user32.GetClassNameW(ctypes.c_void_p(window), buffer, len(buffer))
    return buffer.value


def _visible(pid: int) -> dict[int, str]:
    """List the visible windows of ``pid``, controls included, with their text."""
    found: dict[int, str] = {}

    @WindowProc
    def control(window: int, _: int) -> int:
        if user32.IsWindowVisible(ctypes.c_void_p(window)):
            found[window] = _text(window)
        return 1

    @WindowProc
    def top(window: int, _: int) -> int:
        owner = ctypes.c_ulong()
        user32.GetWindowThreadProcessId(ctypes.c_void_p(window), ctypes.byref(owner))
        if owner.value == pid and user32.IsWindowVisible(ctypes.c_void_p(window)):
            found[window] = _text(window)
            user32.EnumChildWindows(ctypes.c_void_p(window), control, None)
        return 1

    user32.EnumWindows(top, None)
    return found


def _wait_for(installer: subprocess.Popen[bytes], wanted: str) -> int:
    """Return the window of ``installer`` whose text contains ``wanted``."""
    windows: dict[int, str] = {}
    deadline = time.monotonic() + 60
    while time.monotonic() < deadline and installer.poll() is None:
        windows = _visible(installer.pid)
        for window, text in windows.items():
            if wanted in text:
                return window
        time.sleep(0.2)
    pytest.fail(f"{wanted!r} never showed (exit {installer.poll()}): {sorted(windows.values())}")


def _screenshot(name: str) -> None:
    folder = os.environ.get("MESHY_DCC_TEST_INSTALLER_SHOTS")
    if folder:
        time.sleep(1)
        Path(folder).mkdir(parents=True, exist_ok=True)
        ImageGrab.grab().save(Path(folder) / f"{name}.png")


def _logo_drawn_as_it_is(installer: subprocess.Popen[bytes], scale: int) -> bool:
    """Whether the finish page shows the logo made for ``scale``, not stretched."""
    [panel] = [
        window
        for window in _visible(installer.pid)
        if user32.GetWindowLongW(ctypes.c_void_p(window), GWL_STYLE) & SS_TYPEMASK == SS_BITMAP
        and _class(window) == "Static"
    ]
    rect = (ctypes.c_long * 4)()
    user32.GetWindowRect(ctypes.c_void_p(panel), rect)
    shown = ImageGrab.grab(tuple(rect)).convert("RGB")
    logo = Image.open(ROOT / f"packaging/windows/logo-{scale}.bmp").convert("RGB")
    left, top = (shown.width - logo.width) // 2, (shown.height - logo.height) // 2
    print(f"panel {shown.size}, logo {logo.size}, corner {shown.getpixel((0, 0))}")
    return any(
        shown.crop((x, y, x + logo.width, y + logo.height)).tobytes() == logo.tobytes()
        for x in (left, left + 1)
        for y in (top, top + 1)
    )


@contextlib.contextmanager
def _display_at(scale: int):
    """Set the display's scale; Windows counts it in steps from its own choice."""
    steps = (100, 125, 150).index(scale)
    user32.SystemParametersInfoW(SPI_SETLOGICALDPIOVERRIDE, steps, None, 1)
    time.sleep(3)
    try:
        yield
    finally:
        user32.SystemParametersInfoW(SPI_SETLOGICALDPIOVERRIDE, 0, None, 1)
        time.sleep(3)


def _value(key: str, name: str = "") -> str | None:
    try:
        with winreg.OpenKey(winreg.HKEY_CURRENT_USER, key) as handle:
            return str(winreg.QueryValueEx(handle, name)[0])
    except FileNotFoundError:
        return None


def _on_path() -> bool:
    return str(INSTALL_DIR) in (_value("Environment", "Path") or "").split(";")


def _gateway_stays_on() -> bool:
    try:
        with urllib.request.urlopen("http://127.0.0.1:19765/v1/readyz", timeout=10) as answer:
            return json.load(answer)["gateway_lifecycle"]["persist"] is True
    except OSError:
        return False


def _assert_installed() -> None:
    assert (INSTALL_DIR / "meshy-dcc.exe").is_file()
    assert (INSTALL_DIR / "meshy-dcc-server.exe").is_file()
    assert "meshy-dcc-launcher.exe" in (_value(RUN_KEY, "MeshyDccGateway") or "")
    assert "meshy-dcc-launcher.exe" in (_value(LINK_KEY) or "")
    assert _value(UNINSTALL_KEY, "DisplayVersion") == "0.4.3"
    assert SHORTCUT.is_file()
    assert _on_path()
    assert _gateway_stays_on(), "the background service does not run"


def _processes() -> str:
    command = "Get-CimInstance Win32_Process -Filter \"Name like 'meshy%'\" | Format-List ProcessId, CommandLine"
    return subprocess.run(["powershell", "-NoProfile", "-Command", command], capture_output=True, text=True).stdout


def _uninstall(copy_to: Path) -> None:
    """Uninstall silently and wait until it is done.

    An uninstaller run in place hands over to a copy of itself and returns at
    once; a copy told its folder (``_?=``) does the work itself.
    """
    uninstaller = shutil.copy(INSTALL_DIR / "uninstall.exe", copy_to / "uninstall.exe")
    subprocess.run(f'"{uninstaller}" /S _?={INSTALL_DIR}', timeout=120, check=True)
    assert not (INSTALL_DIR / "meshy-dcc.exe").exists()
    # A gateway still closing keeps the last name of its program in place;
    # one that goes on running fails here.
    deadline = time.monotonic() + 30
    while INSTALL_DIR.exists():
        left = sorted(path.name for path in INSTALL_DIR.glob("*"))
        assert time.monotonic() < deadline, f"in use after uninstalling: {left}\n{_processes()}"
        print(f"{deadline - time.monotonic():.1f} s left: {left} {_processes()}")
        shutil.rmtree(INSTALL_DIR, ignore_errors=True)
        time.sleep(0.5)


@pytest.fixture(autouse=True)
def _clean_machine(tmp_path):
    # An install from the command line lives elsewhere but registers the same.
    registered = _value(RUN_KEY, "MeshyDccGateway") or _value(LINK_KEY)
    assert not INSTALL_DIR.exists() and not registered, "Meshy DCC is already installed"
    yield
    if INSTALL_DIR.exists():
        _uninstall(tmp_path)


@pytest.fixture(scope="module", params=list(LANGUAGES))
def localized(request, tmp_path_factory):
    out = tmp_path_factory.mktemp(request.param)
    return request.param, _build(out, Path(BIN_DIR), request.param)


def test_opening_it_installs_and_the_finish_page_opens_nothing(localized):
    language, path = localized
    title, finished, open_app, _, _ = LANGUAGES[language]
    with _running(path) as installer:
        _wait_for(installer, "Meshy DCC")
        _screenshot(f"installing-{language}")
        # Nothing is clicked before the finish page: no page comes first.
        _wait_for(installer, title)
        _wait_for(installer, finished)
        checkbox = _wait_for(installer, open_app)
        _screenshot(f"finish-{language}")
        assert _logo_drawn_as_it_is(installer, 100)
        assert user32.SendMessageW(checkbox, BM_GETCHECK, 0, None) == 0
        user32.PostMessageW(_wait_for(installer, FINISH[language]), BM_CLICK, 0, None)
        assert installer.wait(timeout=60) == 0
    _assert_installed()


@pytest.mark.parametrize("language", list(LANGUAGES))
def test_a_failed_service_is_not_called_complete(language, tmp_path, script_install):
    # findstr takes the installer's arguments for files, finds none and fails.
    broken = tmp_path / "bin"
    broken.mkdir()
    for name in ("meshy-dcc.exe", "meshy-dcc-launcher.exe"):
        shutil.copy(Path(os.environ["SYSTEMROOT"]) / "System32/findstr.exe", broken / name)
    title, _, open_app, failed_title, failed = LANGUAGES[language]
    with _running(_build(tmp_path, broken, language)) as installer:
        _wait_for(installer, failed)
        ok = _wait_for(installer, "OK")
        user32.PostMessageW(ok, BM_CLICK, 0, None)
        _wait_for(installer, open_app)
        _screenshot(f"finish-service-failed-{language}")
        texts = _visible(installer.pid).values()
        assert failed_title in texts
        assert any(text.endswith(failed) for text in texts)
        assert title not in texts
        user32.PostMessageW(_wait_for(installer, FINISH[language]), BM_CLICK, 0, None)
        assert installer.wait(timeout=60) == 0
    cli, server, launcher, _, _ = script_install
    assert all(p.exists() for p in (cli, server, launcher))


def test_the_finish_page_is_sharp_on_a_scaled_display(localized):
    language, path = localized
    title, *_ = LANGUAGES[language]
    with _display_at(150), _running(path) as installer:
        _wait_for(installer, title)
        _screenshot(f"finish-{language}-150")
        assert _logo_drawn_as_it_is(installer, 150)
        user32.PostMessageW(_wait_for(installer, FINISH[language]), BM_CLICK, 0, None)
        assert installer.wait(timeout=60) == 0


def test_silent_install_upgrade_and_uninstall(localized, tmp_path):
    language, path = localized
    for _ in range(2):  # The second one upgrades while the gateway runs.
        subprocess.run([str(path), "/S"], timeout=180, check=True)
        _assert_installed()
    uninstaller = shutil.copy(INSTALL_DIR / "uninstall.exe", tmp_path / "pages.exe")
    with subprocess.Popen(f'"{uninstaller}" _?={INSTALL_DIR}') as pages:
        _screenshot(f"uninstall-{language}")
        pages.kill()
    _uninstall(tmp_path)
    assert not SHORTCUT.exists()
    assert not _on_path()
    assert _value(RUN_KEY, "MeshyDccGateway") is None
    assert _value(LINK_KEY) is None
    assert _value(UNINSTALL_KEY, "DisplayVersion") is None


@pytest.fixture
def script_install():
    """Seed the default script directory and unexpanded user PATH on a clean runner."""
    folder = Path.home() / ".local/bin"
    folder.mkdir(parents=True, exist_ok=True)
    cli = folder / "meshy-dcc.exe"
    launcher = folder / "meshy-dcc-launcher.exe"
    server = folder / "meshy-dcc-server.exe"
    assert not any(p.exists() for p in (cli, server, launcher))
    with winreg.OpenKey(winreg.HKEY_CURRENT_USER, "Environment", 0, winreg.KEY_ALL_ACCESS) as key:
        original, kind = winreg.QueryValueEx(key, "Path")
        try:
            old = rf"%USERPROFILE%\.local\bin;{original}"
            winreg.SetValueEx(key, "Path", 0, winreg.REG_EXPAND_SZ, old)
            shutil.copy(Path(BIN_DIR) / cli.name, cli)
            server.hardlink_to(cli)
            shutil.copy(Path(BIN_DIR) / launcher.name, launcher)
            yield cli, server, launcher, key, old
        finally:
            for file in (cli, launcher, server):
                file.unlink(missing_ok=True)
            winreg.SetValueEx(key, "Path", 0, kind, original)


def test_install_over_script_and_then_run_script_again(localized, tmp_path, script_install):
    language, installer = localized
    cli, server, launcher, key, old = script_install
    if language == "English":
        # A handle without delete sharing blocks cleanup but not the installation.
        with cli.open("rb"):
            subprocess.run([str(installer), "/S"], timeout=180, check=True)
            _assert_installed()
            assert winreg.QueryValueEx(key, "Path") == (f"{INSTALL_DIR};{old}", winreg.REG_EXPAND_SZ)
            assert cli.exists()
    subprocess.run([str(installer), "/S"], timeout=180, check=True)
    _assert_installed()
    assert winreg.QueryValueEx(key, "Path") == (f"{INSTALL_DIR};{old}", winreg.REG_EXPAND_SZ)
    assert not any(p.exists() for p in (cli, server, launcher))
    result = subprocess.run(
        ["powershell", "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", str(ROOT / "scripts/install-cli.ps1")],
        env={**os.environ, "MESHY_DCC_VERSION": "invalid"},
        capture_output=True,
        text=True,
        timeout=30,
        check=True,
    )
    assert "Windows installer" in result.stdout
    _uninstall(tmp_path)
    assert winreg.QueryValueEx(key, "Path") == (old, winreg.REG_EXPAND_SZ)
    assert cli.parent.is_dir()


def _run_helper(out: Path):
    return subprocess.run(
        [
            "powershell.exe", "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass",
            "-File", str(out / "install-path.ps1"), "-Action", "add", "-Version", "0.4.3",
        ],
        env={**os.environ, "MESHY_DCC_INSTDIR": str(INSTALL_DIR)},
        capture_output=True,
        timeout=30,
    )


def test_no_user_path_skips_migration(tmp_path, script_install):
    cli, server, launcher, key, _ = script_install
    winreg.DeleteValue(key, "Path")
    shutil.copy(ROOT / "packaging/windows/install-path.ps1", tmp_path)
    shutil.copy(ROOT / "packaging/legacy-releases.json", tmp_path)
    result = _run_helper(tmp_path)
    assert result.returncode == 0, result
    assert b"doctor" not in result.stdout
    assert all(p.exists() for p in (cli, server, launcher))
    assert winreg.QueryValueEx(key, "Path") == (str(INSTALL_DIR), winreg.REG_EXPAND_SZ)


@pytest.mark.parametrize("hardlink", [False, True])
def test_running_server_warns_until_retry_after_exit(tmp_path, script_install, hardlink):
    cli, server, launcher, key, old = script_install
    # Use a real mapped image that won't exit during service registration.
    if not hardlink:
        server.unlink()
    shutil.copyfile(Path(os.environ["SYSTEMROOT"]) / "System32/ping.exe", server)
    assert server.samefile(cli) == hardlink
    record = {"version": "0.4.0" if hardlink else "0.3.0"}
    for name, file in (("cli", cli), ("server", server), ("launcher", launcher)):
        record[name] = hashlib.sha256(file.read_bytes()).hexdigest()
    (tmp_path / "legacy-releases.json").write_text(json.dumps([record]), encoding="utf-8")
    shutil.copy(ROOT / "packaging/windows/install-path.ps1", tmp_path)
    with subprocess.Popen([server, "-t", "127.0.0.1"], stdout=subprocess.DEVNULL) as running:
        try:
            for attempt in range(2):
                # Recreate the previous installer's partial cleanup on retry.
                if attempt and not hardlink:
                    cli.unlink()
                result = _run_helper(tmp_path)
                assert running.poll() is None
                assert result.returncode == 2, result
                assert b"doctor" in result.stdout
                assert server.exists() and launcher.exists()
                assert cli.exists() == (hardlink or attempt == 0)
                assert winreg.QueryValueEx(key, "Path") == (f"{INSTALL_DIR};{old}", winreg.REG_EXPAND_SZ)
        finally:
            running.terminate()
    result = _run_helper(tmp_path)
    assert result.returncode == 0, result
    assert not any(p.exists() for p in (cli, server, launcher))
