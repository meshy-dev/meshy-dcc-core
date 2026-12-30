#!/usr/bin/env python3
"""Run ``meshy-dcc service`` against the real systemd of a disposable Linux machine.

CI only: it installs the service for the current user, on the gateway's default
port, and changes the user's systemd environment.

    check_linux_service.py path/to/meshy-dcc [--service-only]

``--service-only`` leaves out ``xdg-open`` and the container without systemd,
for when this runs in a container itself.
"""

from __future__ import annotations

from contextlib import suppress
import functools
import hashlib
import http.server
import json
import os
from pathlib import Path
import shutil
import signal
import socket
import subprocess
import sys
import threading
import time
import urllib.request

UNIT = "meshy-dcc-gateway.service"
PORT = 19765
HOME = Path.home()
CONFIG = HOME / ".config"
UNIT_FILE = CONFIG / "systemd/user" / UNIT
ENTRY = HOME / ".local/share/applications/meshy-dcc-url-handler.desktop"
MIMEAPPS = CONFIG / "mimeapps.list"
MINE = "[Default Applications]\ntext/html=firefox.desktop\n"
LINK = "meshy-dcc://open?quiet=1"
# What a unit file and a desktop entry have to escape.
AWKWARD = HOME / 'it\'s a "test" 100% $HOME \\ 美术'

os.environ.setdefault("XDG_RUNTIME_DIR", f"/run/user/{os.getuid()}")


def completed(*command: str | Path, check: bool = True, **env: str) -> subprocess.CompletedProcess[str]:
    result = subprocess.run(
        [str(part) for part in command],
        env={**os.environ, **env},
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        timeout=180,
        check=False,
    )
    if check and result.returncode:
        raise SystemExit(f"{command} exited with {result.returncode}\n{result.stdout}\n{result.stderr}")
    return result


def run(*command: str | Path, check: bool = True, **env: str) -> str:
    return completed(*command, check=check, **env).stdout


def systemctl(*args: str, check: bool = True) -> str:
    return run("systemctl", "--user", *args, check=check).strip()


def main_pid() -> int:
    return int(systemctl("show", UNIT, "--property=MainPID", "--value"))


def serving_pid() -> int:
    """Return the process of the gateway that answers, 0 when none does."""
    url = f"http://127.0.0.1:{PORT}/admin/api/health"
    with suppress(OSError, ValueError, KeyError), urllib.request.urlopen(url, timeout=2) as response:
        return int(json.load(response)["gateway"]["current"]["pid"])
    return 0


def wait_for(what: str, condition, timeout: float = 60) -> float:
    started = time.monotonic()
    while not condition():
        if time.monotonic() - started > timeout:
            print(run("journalctl", "--user", "--no-pager", "-n", "60", check=False))
            raise SystemExit(f"timed out: {what}")
        time.sleep(0.2)
    return time.monotonic() - started


def wait_supervised(what: str, *, not_pid: int = 0) -> int:
    """Wait until the gateway that answers is the process systemd runs."""
    took = wait_for(what, lambda: main_pid() not in (0, not_pid) and serving_pid() == main_pid())
    print(f"ok: {what} ({took:.1f} s, process {main_pid()})", flush=True)
    return main_pid()


def expect(what: str, actual, expected) -> None:
    if actual != expected:
        raise SystemExit(f"{what}: expected {expected!r}, got {actual!r}")
    print(f"ok: {what}", flush=True)


def serve_release(binary: Path) -> str:
    """Serve *binary* as release 99.0.0; return the manifest's URL."""
    directory = HOME / "release"
    directory.mkdir()
    shutil.copy(binary, directory / "meshy-dcc")
    handler = functools.partial(http.server.SimpleHTTPRequestHandler, directory=str(directory))
    handler.log_message = lambda *_args: None  # type: ignore[attr-defined]
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
    base = f"http://127.0.0.1:{server.server_port}"
    release = {
        "version": "99.0.0",
        "url": f"{base}/meshy-dcc",
        "sha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
    }
    (directory / "manifest.json").write_text(json.dumps({"meshy-dcc": release}), encoding="utf-8")
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return f"{base}/manifest.json"


def port_is_open() -> bool:
    with socket.socket() as client:
        return client.connect_ex(("127.0.0.1", PORT)) == 0


def call_tool(name: str, arguments: dict) -> str:
    """Call a tool of the gateway as an MCP client does."""
    headers = {
        "Content-Type": "application/json",
        "Accept": "application/json, text/event-stream",
        "MCP-Protocol-Version": "2025-06-18",
    }

    def post(message: dict):
        body = json.dumps({"jsonrpc": "2.0", **message}).encode()
        request = urllib.request.Request(f"http://127.0.0.1:{PORT}/mcp", body, headers)
        with urllib.request.urlopen(request, timeout=60) as response:
            return response.headers, response.read().decode()

    client = {"name": "service-check", "version": "0"}
    hello = {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": client}
    headers["Mcp-Session-Id"] = post({"id": 1, "method": "initialize", "params": hello})[0]["mcp-session-id"]
    post({"method": "notifications/initialized", "params": {}})
    return post({"id": 2, "method": "tools/call", "params": {"name": name, "arguments": arguments}})[1]


def start_app() -> int:
    """Have the service open a project with a stand-in for an app; return its process."""
    project = HOME / "project"
    started = project / "started"
    (project / ".meshy-dcc").mkdir(parents=True)
    script = 'echo $$ > "$1.part" && mv "$1.part" "$1" && exec sleep 3600'
    plan = {
        "schema_version": 1,
        "dcc_type": "fakehost",
        "executable": "/bin/sh",
        "argv": ["{executable}", "-c", script, "fakehost", str(started)],
    }
    (project / ".meshy-dcc/launch-plan.json").write_text(json.dumps(plan), encoding="utf-8")
    start = {
        "action": "start",
        "dcc_type": "fakehost",
        "project": str(project),
        "request_id": "start-app",
        "timeout_ms": 5000,
    }
    answer = call_tool("lifecycle", start)
    wait_for(f"the app starts ({answer})", started.exists)
    app = int(started.read_text())
    expect("the app belongs to the service", UNIT in Path(f"/proc/{app}/cgroup").read_text(), True)
    return app


def app_runs(app: int) -> bool:
    """Tell whether the app still runs; one that ended is gone or a zombie."""
    with suppress(OSError):
        return Path(f"/proc/{app}/stat").read_text().rpartition(")")[2].split()[0] != "Z"
    return False


def restarting_process() -> int | None:
    """Return the ``gateway restart`` that the gateway started, if there is one."""
    for command in Path("/proc").glob("[0-9]*/cmdline"):
        with suppress(OSError):
            if b"\0gateway\0restart\0" in command.read_bytes():
                return int(command.parent.name)
    return None


def check_restart_lock(what: str, exe: Path, pid: int, restart) -> int:
    """Look for the gateway from outside while a restart has none running.

    The other command asks for a gateway that systemd would not run, so it gets
    one of its own if the restart does not keep it from starting any.
    *restart* begins the restart and returns the process doing it.
    """
    for _attempt in range(5):
        process = restart()
        deadline = time.monotonic() + 60
        # Not by asking the port: that many connections keep a gateway from stopping.
        while Path(f"/proc/{pid}").exists():
            if time.monotonic() > deadline:
                raise SystemExit(f"{what}: the old gateway did not stop")
            time.sleep(0.001)
        os.kill(process, signal.SIGSTOP)
        held = main_pid() == 0
        other = subprocess.Popen(
            [exe, "--output", "json", "--non-interactive", "ui", "--no-open"],
            env={**os.environ, "MESHY_DCC_NO_ADMIN": "1"},
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            text=True,
        )
        time.sleep(2)
        if held:
            expect(f"{what}: another command starts no gateway", port_is_open(), False)
        os.kill(process, signal.SIGCONT)
        _, said = other.communicate(timeout=120)
        expect(
            f"{what}: the other command gets the gateway", (other.returncode, said if other.returncode else ""), (0, "")
        )
        pid = wait_supervised(f"{what} with another command looking for the gateway", not_pid=pid)
        wait_for("the restart ends", lambda: restarting_process() is None)
        if held:
            return pid
        print(f"{what}: systemd had started the new gateway already; once more", flush=True)
    raise SystemExit(f"{what}: the restart was never caught between the two gateways")


def check_service(built: Path) -> None:
    AWKWARD.mkdir()
    exe = AWKWARD / "meshy-dcc"
    shutil.copy(built, exe)

    def cli(*args: str, check: bool = True, **env: str):
        output = run(exe, "--output", "json", "--non-interactive", *args, check=check, **env)
        return json.loads(output) if output.strip() else None

    def service() -> dict:
        return cli("doctor")["gateway"]["service"]

    CONFIG.mkdir(exist_ok=True)
    MIMEAPPS.write_text(MINE, encoding="utf-8")
    # CI turns telemetry off for the caller. The service has to be as quiet to be
    # used at all.
    cli("telemetry", "off")
    expect("doctor before the install", service()["state"], "not_installed")

    # A port set for something else, here and in systemd, is not the service's.
    systemctl("set-environment", "MESHY_DCC_GATEWAY_PORT=29765")
    installed = cli("service", "install", MESHY_DCC_GATEWAY_PORT="29765")
    systemctl("unset-environment", "MESHY_DCC_GATEWAY_PORT")
    expect("install", installed["status"], "installed")
    started = installed["gateway_restart"]
    expect("install starts it", started if started["status"] not in ("started", "not_needed") else None, None)
    pid = wait_supervised("systemd runs the gateway from a path that needs escaping")
    expect("the program", Path(f"/proc/{pid}/exe").resolve(), exe)
    expect("starts at sign-in", systemctl("is-enabled", UNIT), "enabled")
    expect("doctor", (service()["state"], service()["pid"]), ("running", pid))
    expect("a second install leaves it running", (cli("service", "install")["status"], main_pid()), ("installed", pid))

    # The app stays in the service's cgroup, where systemd would end it by default.
    app = start_app()
    os.kill(pid, signal.SIGKILL)
    pid = wait_supervised("comes back after kill -9", not_pid=pid)
    expect("the app outlives kill -9", app_runs(app), True)
    cli("gateway", "restart")
    pid = wait_supervised("gateway restart", not_pid=pid)
    expect("the app outlives gateway restart", app_runs(app), True)
    systemctl("restart", UNIT)
    pid = wait_supervised("systemctl restart", not_pid=pid)
    expect("the app outlives systemctl restart", app_runs(app), True)
    restarts = []

    def begin(*args: str) -> int:
        command = [exe, "--output", "json", "--non-interactive", *args]
        restarts.append(subprocess.Popen(command, stdin=subprocess.DEVNULL))
        return restarts[-1].pid

    pid = check_restart_lock("gateway restart", exe, pid, lambda: begin("gateway", "restart"))

    # Neither program that can say who serves the port.
    tools = HOME / "tools"
    tools.mkdir()
    (tools / "systemctl").symlink_to(shutil.which("systemctl"))
    status = cli("service", "status", PATH=str(tools))["service"]
    expect("status without ss and lsof", (status["state"], status["pid"]), ("port_unknown", pid))
    expect("it says what is missing", "`ss`" in status["message"], True)

    cli("gateway", "stop")
    wait_for("the gateway stops", lambda: main_pid() == 0)
    expect("doctor after a stop", service()["state"], "stopped")
    expect("the app outlives gateway stop", app_runs(app), True)
    cli("ui", "--no-open")
    pid = wait_supervised("meshy-dcc ui")

    run("desktop-file-validate", ENTRY)
    cli("gateway", "stop")
    run("gio", "open", LINK)
    pid = wait_supervised("a meshy-dcc:// link", not_pid=pid)

    cli("gateway", "stop")
    guardian = (
        "import sys; from meshy_dcc_core._server.gateway_guardian import ensure_gateway_daemon as ensure;"
        "result = ensure(gateway_host='127.0.0.1', gateway_port=19765, registry_dir=None, dcc_type='blender',"
        " server_bin=sys.argv[1]); assert result['ok'], result"
    )
    run(sys.executable, "-c", guardian, exe, PYTHONPATH=str(Path(__file__).parents[2] / "python"))
    pid = wait_supervised("a connector", not_pid=pid)

    systemctl("set-environment", f"MESHY_DCC_UPDATE_MANIFEST_URL={serve_release(built)}")
    systemctl("restart", UNIT)
    pid = wait_supervised("the service with an update to find", not_pid=pid)

    def update_now() -> int:
        request = urllib.request.Request(f"http://127.0.0.1:{PORT}/admin/api/update", method="POST")
        with urllib.request.urlopen(request, timeout=120) as response:
            expect("Update now", json.load(response)["status"], "restarting")
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            if process := restarting_process():
                return process
        raise SystemExit("Update now did not restart the gateway")

    update_now()
    pid = wait_supervised("Update now", not_pid=pid)
    wait_for("the restart ends", lambda: restarting_process() is None)
    pid = check_restart_lock("Update now", exe, pid, update_now)
    # The "new" release is the same build, so it reports the old version and the
    # command says so. Who runs the gateway is what counts here.
    cli("update", "apply", "--yes", check=False)
    pid = wait_supervised("update apply", not_pid=pid)
    expect("the app outlives both ways to update", app_runs(app), True)
    pid = check_restart_lock("update apply", exe, pid, lambda: begin("update", "apply", "--yes"))
    systemctl("unset-environment", "MESHY_DCC_UPDATE_MANIFEST_URL")

    cli("telemetry", "on")
    restart = (exe, "--output", "json", "--non-interactive", "gateway", "restart")
    result = completed(*restart, MESHY_DCC_TELEMETRY="0")
    expect("the output is JSON", isinstance(json.loads(result.stdout), dict), True)
    expect("a hint says why", result.stderr.count("`meshy-dcc telemetry off`"), 1)
    wait_for("a gateway answers", lambda: serving_pid() not in (0, pid))
    expect("the gateway stays out of a service that would send telemetry", serving_pid() == main_pid(), False)
    systemctl("set-environment", "MESHY_DCC_TELEMETRY=0")
    result = completed(*restart, MESHY_DCC_TELEMETRY="0")
    expect("no hint when the service runs it", "telemetry off" in result.stderr, False)
    pid = wait_supervised("a service that sends no telemetry either")
    systemctl("unset-environment", "MESHY_DCC_TELEMETRY")
    cli("telemetry", "off")

    # What `service install` does when the unit changed.
    UNIT_FILE.write_text(UNIT_FILE.read_text(encoding="utf-8") + "\n", encoding="utf-8")
    cli("service", "install")
    pid = wait_supervised("a changed unit", not_pid=pid)
    expect("the app outlives a changed unit", app_runs(app), True)
    os.kill(app, signal.SIGKILL)

    run("sudo", "systemctl", "restart", f"user@{os.getuid()}.service")
    pid = wait_supervised("a new sign-in", not_pid=pid)

    cli("gateway", "stop")
    with http.server.HTTPServer(("127.0.0.1", PORT), http.server.SimpleHTTPRequestHandler):
        port_use = cli("doctor")["gateway"]["port_use"]
        holder = (port_use["state"], port_use["holders"][0]["pid"])
        expect("doctor names the program on the port", holder, ("other_program", os.getpid()))
        status = cli("service", "status")["service"]
        expect(
            "so does the service's status",
            (status["state"], f"(process {os.getpid()})" in status["message"]),
            ("stopped", True),
        )
    cli("ui", "--no-open")
    pid = wait_supervised("the port is free again")

    cli("service", "uninstall")
    wait_for("the gateway stops with the service", lambda: not Path(f"/proc/{pid}").exists())
    expect("the unit is gone", systemctl("show", UNIT, "--property=LoadState", "--value"), "not-found")
    left = [path for path in CONFIG.rglob("*meshy-dcc*") if path.is_symlink() or path.name == UNIT]
    expect("no file is left", (left, ENTRY.exists()), ([], False))
    expect("the user's default applications", MIMEAPPS.read_text(encoding="utf-8"), MINE)


def check_xdg_open(built: Path) -> None:
    """``xdg-open`` without a desktop environment, for a path that needs no quotes."""
    exe = HOME / ".local/bin/meshy-dcc"
    exe.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy(built, exe)
    MIMEAPPS.unlink()
    run(exe, "service", "install")
    run(exe, "gateway", "stop")
    expect(
        "xdg-mime",
        run("xdg-mime", "query", "default", "x-scheme-handler/meshy-dcc").strip(),
        ENTRY.name,
    )
    run("xdg-open", LINK, DISPLAY=":99")
    wait_supervised("xdg-open")
    run(exe, "service", "uninstall")
    expect("no default applications are left", MIMEAPPS.exists(), False)


def check_container(built: Path) -> None:
    """Without systemd (and without ``kill`` or ``ps``): links only, started by hand."""
    script = """set -e
        meshy-dcc service install > out; cat out
        grep -q 'not the background service' out
        meshy-dcc --output json service status | grep -q '"unavailable"'
        meshy-dcc gateway --daemon --gateway-persist
        for i in $(seq 100); do
            meshy-dcc --output json gateway status | grep -q '"healthy": *true' && break
            sleep 0.2
        done
        meshy-dcc gateway stop
        meshy-dcc service uninstall
        test -z "$(find ~ -name '*meshy-dcc*.desktop' -o -name mimeapps.list)"
    """
    print(
        run(
            *("docker", "run", "--rm", "-v", f"{built}:/usr/local/bin/meshy-dcc:ro"),
            *("debian:trixie-slim", "sh", "-c", script),
        )
    )
    print("ok: a container without systemd")


if __name__ == "__main__":
    binary = Path(sys.argv[1]).resolve()
    check_service(binary)
    if "--service-only" not in sys.argv[2:]:
        check_xdg_open(binary)
        check_container(binary)
