//! A gateway on a computer whose background service is registered.
//!
//! The home holds a LaunchAgent (on Linux a systemd unit) for a free port, and a
//! stand-in `launchctl` (`systemctl`) on `PATH` runs its command, so nothing here
//! reaches the real launchd or systemd.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;

#[cfg(target_os = "macos")]
const MANAGER: &str = "launchctl";
/// What a forced restart, and stopping the service, look like in its calls.
#[cfg(target_os = "macos")]
const FORCED: &str = "-k";
#[cfg(target_os = "macos")]
const STOPPED: &str = "kill";
#[cfg(target_os = "macos")]
const MANAGER_SCRIPT: &str = r#"#!/bin/sh
echo "$*" >> "$FAKE_MANAGER/calls"
# A job leads its own process group, and launchd ends the group with the job.
set -m
pid=$(cat "$FAKE_MANAGER/pid" 2>/dev/null)
if [ -n "$pid" ] && ! kill -0 "$pid" 2>/dev/null; then
  kill -KILL -- "-$pid" 2>/dev/null
  pid=
fi
if [ "$1" = bootstrap ]; then
  if [ -e "$FAKE_MANAGER/loaded" ]; then
    echo 'Bootstrap failed: 5: Input/output error' >&2
    exit 5
  fi
  echo "$3" > "$FAKE_MANAGER/loaded"
  set -- kickstart
fi
[ -e "$FAKE_MANAGER/loaded" ] || exit 113
case "$1" in
  print)
    printf 'job = {\n\tpath = %s\n' "$(cat "$FAKE_MANAGER/loaded")"
    [ -z "$pid" ] || printf '\tpid = %s\n' "$pid"
    printf '\n\tinherited environment = {\n'
    sed 's/^/\t\t/; s/=/ => /' "$FAKE_MANAGER/environment"
    printf '\t}\n}\n' ;;
  kickstart)
    [ -z "$pid" ] || exit 0
    # The apps of a gateway up to 0.4.2, which left them in its group.
    ( for app in "$FAKE_MANAGER"/apps/*.app/Contents/MacOS/*; do
        if [ -e "$app" ]; then "$app" 600 & fi
      done
      # launchd passes on its own environment, not the caller's.
      exec env -u MESHY_DCC_TELEMETRY -u DO_NOT_TRACK $(cat "$FAKE_MANAGER/environment") \
        "$FAKE_MANAGER/meshy-dcc" gateway --gateway-persist --standby --port "$FAKE_PORT" \
    ) </dev/null >>"$FAKE_MANAGER/log" 2>&1 &
    echo $! > "$FAKE_MANAGER/pid" ;;
  kill) kill "$pid" ;;
  # By label, launchd answers before the job is gone.
  bootout)
    ( sleep 1
      [ -z "$pid" ] || kill -KILL -- "-$pid"
      rm "$FAKE_MANAGER/loaded" ) </dev/null >/dev/null 2>&1 & ;;
esac
"#;

#[cfg(target_os = "linux")]
const MANAGER: &str = "systemctl";
#[cfg(target_os = "linux")]
const FORCED: &str = "restart";
#[cfg(target_os = "linux")]
const STOPPED: &str = "stop";
#[cfg(target_os = "linux")]
const MANAGER_SCRIPT: &str = r#"#!/bin/sh
shift # --user
echo "$*" >> "$FAKE_MANAGER/calls"
pid=$(cat "$FAKE_MANAGER/pid" 2>/dev/null)
kill -0 "$pid" 2>/dev/null || pid=
case "$1" in
  show-environment) cat "$FAKE_MANAGER/environment" ;;
  show)
    printf 'FragmentPath=%s\nMainPID=%s\nEnvironment=\n' \
      "$(cat "$FAKE_MANAGER/loaded" 2>/dev/null)" "${pid:-0}"
    [ -n "$pid" ] && echo ActiveState=active || echo ActiveState=inactive ;;
  start)
    [ -z "$pid" ] || exit 0
    # systemd passes on its own environment, not the caller's.
    env -u MESHY_DCC_TELEMETRY -u DO_NOT_TRACK $(cat "$FAKE_MANAGER/environment") \
      "$FAKE_MANAGER/meshy-dcc" gateway --gateway-persist --standby --port "$FAKE_PORT" \
      </dev/null >>"$FAKE_MANAGER/log" 2>&1 &
    echo $! > "$FAKE_MANAGER/pid" ;;
  stop) kill "$pid" ;;
esac
"#;

/// What `service install` writes, for the gateway on `port`.
#[cfg(target_os = "linux")]
fn write_definition(home: &Path, program: &Path, port: u16) -> PathBuf {
    use meshy_dcc_gateway_ensure::systemd;
    let unit = systemd::unit_paths(home, None).remove(0);
    let port = port.to_string();
    let args = ["gateway", "--gateway-persist", "--standby", "--port", &port];
    let exec_start = systemd::exec_start(program.to_str().unwrap(), &args);
    std::fs::create_dir_all(unit.parent().unwrap()).unwrap();
    std::fs::write(&unit, format!("[Service]\n{exec_start}\n")).unwrap();
    unit
}

#[cfg(target_os = "macos")]
fn write_definition(home: &Path, program: &Path, port: u16) -> PathBuf {
    let agents = home.join("Library/LaunchAgents");
    std::fs::create_dir_all(&agents).unwrap();
    let plist = agents.join("ai.meshy.dcc.gateway.plist");
    let arguments: String = [
        &*program.to_string_lossy(),
        "gateway",
        "--gateway-persist",
        "--standby",
        "--port",
        &port.to_string(),
    ]
    .map(|argument| format!("<string>{argument}</string>"))
    .concat();
    std::fs::write(
        &plist,
        format!(
            "<plist><dict><key>ProgramArguments</key><array>{arguments}</array></dict></plist>"
        ),
    )
    .unwrap();
    plist
}

/// A home with the service registered for `port`.
struct Service {
    root: TempDir,
    port: u16,
}

impl Service {
    fn registered(loaded: bool) -> Self {
        let service = Self {
            root: TempDir::new().unwrap(),
            port: unused_port(),
        };
        // Its own copy: an update replaces it.
        std::fs::copy(env!("CARGO_BIN_EXE_meshy-dcc"), service.path("meshy-dcc")).unwrap();
        let definition = write_definition(
            service.root.path(),
            &service.path("meshy-dcc"),
            service.port,
        );
        service.set_environment("");
        if loaded {
            std::fs::write(service.path("loaded"), definition.to_str().unwrap()).unwrap();
        }
        let manager = service.path("bin").join(MANAGER);
        std::fs::create_dir_all(manager.parent().unwrap()).unwrap();
        std::fs::write(&manager, MANAGER_SCRIPT).unwrap();
        std::fs::set_permissions(&manager, std::fs::Permissions::from_mode(0o755)).unwrap();
        service.run(&["telemetry", "off"]);
        service
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    /// `launchctl setenv` or `systemctl set-environment` for the service: a `NAME=value` or nothing.
    fn set_environment(&self, variable: &str) {
        std::fs::write(self.path("environment"), format!("{variable}\n")).unwrap();
    }

    fn cli(&self, port: u16, args: &[&str]) -> Command {
        let path = std::env::join_paths(
            std::iter::once(self.path("bin"))
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        let mut command = Command::new(self.path("meshy-dcc"));
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("MESHY_DCC_") {
                command.env_remove(name);
            }
        }
        // CI turns telemetry off, which can keep the gateway out of launchd.
        for name in meshy_dcc_updater::telemetry::CI_VARS {
            command.env_remove(name);
        }
        command
            .args(["--output", "json", "--non-interactive", "--base-url"])
            .arg(format!("http://127.0.0.1:{port}"))
            .args(args)
            .env("HOME", self.root.path())
            .env("PATH", path)
            .env("FAKE_MANAGER", self.root.path())
            .env("FAKE_PORT", self.port.to_string())
            .env_remove("DO_NOT_TRACK")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_DATA_HOME")
            .env("MESHY_DCC_DISABLE_UPDATE_CHECK", "1");
        if port != self.port {
            // A registry tracks one gateway.
            command.env(
                "MESHY_DCC_REGISTRY_DIR",
                self.path(&format!("registry-{port}")),
            );
        }
        command
    }

    fn run(&self, args: &[&str]) -> Value {
        json_output(&self.cli(self.port, args).output().unwrap())
    }

    /// The process the stand-in service manager runs.
    fn service_pid(&self) -> Option<u32> {
        std::fs::read_to_string(self.path("pid"))
            .ok()?
            .trim()
            .parse()
            .ok()
    }

    fn manager_calls(&self) -> String {
        std::fs::read_to_string(self.path("calls")).unwrap_or_default()
    }

    /// The registry of the gateway on `port` and how it was launched, for a
    /// failure's message.
    fn records(&self, port: u16) -> String {
        let files = std::fs::read_dir(self.path(&format!("registry-{port}"))).unwrap();
        files
            .map(|file| file.unwrap().path())
            .filter(|path| path.is_file())
            .map(|path| {
                let text = std::fs::read_to_string(&path).unwrap_or_default();
                format!("\n== {}\n{text}", path.display())
            })
            .collect()
    }

    fn stop(&self, port: u16) {
        let port_arg = port.to_string();
        let _ = self
            .cli(
                port,
                &["--no-auto-gateway", "gateway", "stop", "--port", &port_arg],
            )
            .output();
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.stop(self.port);
        if let Some(pid) = self.service_pid() {
            let _ = Command::new("kill").arg(pid.to_string()).output();
            // With what launchd would end together with the service.
            let _ = Command::new("kill")
                .args(["--", &format!("-{pid}")])
                .output();
        }
    }
}

fn json_output(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

/// Below the range the system hands out: a restart frees its port for a moment,
/// and a test that asked for any port could get it and start a gateway there.
fn unused_port() -> u16 {
    static NEXT: AtomicU16 = AtomicU16::new(0);
    let first = 20_000 + (std::process::id() % 10_000) as u16;
    loop {
        let port = first + NEXT.fetch_add(1, Ordering::Relaxed);
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
}

fn get(port: u16, path: &str) -> Option<(u16, Value)> {
    request("GET", port, path)
}

fn request(method: &str, port: u16, path: &str) -> Option<(u16, Value)> {
    let output = Command::new("curl")
        .args(["-s", "--noproxy", "*", "-m", "60", "-w", "\n%{http_code}"])
        .args(["-X", method])
        .arg(format!("http://127.0.0.1:{port}{path}"))
        .output()
        .unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    let (body, status) = text.rsplit_once('\n')?;
    Some((
        status.parse().ok().filter(|status| *status != 0)?,
        serde_json::from_str(body).unwrap_or(Value::Null),
    ))
}

/// How long the gateway on `port` stays without a host; 0 is for good.
fn idle_timeout(port: u16) -> Value {
    let (_, health) = get(port, "/admin/api/health").expect("the gateway answers");
    match health["service"]["persist"].as_bool() {
        Some(true) => json!(0),
        _ => health["service"]["idle_timeout_secs"].clone(),
    }
}

#[test]
fn a_link_starts_the_registered_service_and_a_restart_leaves_it_to_launchd() {
    let service = Service::registered(true);
    let opened = service.run(&["handle-url", "meshy-dcc://open?quiet=1"]);
    assert_eq!(opened["opened"], false);
    let first = service.service_pid().expect("launchd runs the gateway");
    assert_eq!(idle_timeout(service.port), 0);

    let port = service.port.to_string();
    let restarted = service.run(&["gateway", "restart", "--port", &port]);
    let second = service.service_pid().unwrap();
    assert_ne!(first, second);
    assert_eq!(restarted["started"]["pid"], second, "{restarted}");
    assert_eq!(idle_timeout(service.port), 0);
    // A forced restart would cut off the request that asked for the restart.
    assert!(!service.manager_calls().contains(FORCED));
}

#[cfg(target_os = "macos")]
impl Service {
    /// The running service has `names` open, as a release up to 0.4.2 leaves
    /// them. Returns their processes, in the order of `names`.
    fn with_open_apps(names: &[&str]) -> (Self, Vec<u32>) {
        let service = Self::registered(true);
        for name in names {
            let program = service.path(&format!("apps/{name}.app/Contents/MacOS"));
            std::fs::create_dir_all(&program).unwrap();
            std::os::unix::fs::symlink("/bin/sleep", program.join(name)).unwrap();
        }
        service.run(&["ui", "--no-open"]);
        std::fs::remove_dir_all(service.path("apps")).unwrap();
        let listing = Command::new("ps")
            .args(["-axww", "-o", "pid=,comm="])
            .output()
            .unwrap();
        let listing = String::from_utf8_lossy(&listing.stdout).into_owned();
        let pids = names
            .iter()
            .map(|name| {
                let program = service.path(&format!("apps/{name}.app/Contents/MacOS/{name}"));
                let line = listing
                    .lines()
                    .find(|line| line.ends_with(program.to_str().unwrap()))
                    .unwrap_or_else(|| panic!("{name} does not run: {listing}"));
                line.trim().split_once(' ').unwrap().0.parse().unwrap()
            })
            .collect();
        (service, pids)
    }

    /// Everything a refused command must leave alone.
    fn state(&self) -> (Option<u32>, Vec<u8>, String, Value) {
        let agent = self.path("Library/LaunchAgents/ai.meshy.dcc.gateway.plist");
        (
            self.service_pid(),
            std::fs::read(self.path("meshy-dcc")).unwrap(),
            std::fs::read_to_string(agent).unwrap(),
            get(self.port, "/admin/api/health").unwrap().1["version"].clone(),
        )
    }
}

#[cfg(target_os = "macos")]
fn runs(pid: u32) -> bool {
    // SAFETY: signal 0 only asks whether the process exists.
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

/// A release up to 0.4.2 left the apps it opened in the service's process
/// group, so stopping it for a new version closes them.
#[cfg(target_os = "macos")]
#[test]
fn a_service_that_would_take_open_apps_with_it_is_not_stopped() {
    let (service, pids) = Service::with_open_apps(&["Fake Blender", "Fake Maya"]);
    let before = service.state();
    let port = service.port.to_string();
    // `--restart` only knows the gateway by a file like the one it writes.
    let pidfile = service.path("gateway.pid");
    std::fs::write(&pidfile, before.0.unwrap().to_string()).unwrap();
    for args in [
        &["gateway", "restart", "--port", &port][..],
        &["gateway", "stop", "--port", &port],
        &[
            "gateway",
            "--restart",
            "--daemon",
            "--port",
            &port,
            "--pidfile",
            pidfile.to_str().unwrap(),
        ],
        &["service", "install"],
        &["service", "uninstall"],
    ] {
        let output = service.cli(service.port, args).output().unwrap();
        assert_eq!(output.status.code(), Some(7), "{args:?}: {output:?}");
        let error: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(error["error"]["details"]["reason"], "apps_open", "{args:?}");
        let mut expected = [
            json!({"name": "Fake Blender", "pid": pids[0]}),
            json!({"name": "Fake Maya", "pid": pids[1]}),
        ];
        expected.sort_by_key(|app| app["pid"].as_u64());
        assert_eq!(
            error["error"]["details"]["processes"],
            json!(expected),
            "{args:?}"
        );
        assert!(pids.iter().all(|pid| runs(*pid)), "{args:?}");
        assert_eq!(service.state(), before, "{args:?}");
    }
    assert!(!service.path("Applications").exists());

    // Saved and quit. The gateway that started them runs on, and so they stay
    // zombies when they are its children.
    for pid in pids {
        // SAFETY: a process this test started.
        unsafe { libc::kill(pid as i32, libc::SIGTERM) };
    }
    std::thread::sleep(Duration::from_millis(200));
    service.run(&["gateway", "restart", "--port", &port]);
    let restarted = service.service_pid().unwrap();
    assert_ne!(Some(restarted), before.0);

    // launchd refuses to load a service again until the old job is gone, so a
    // stop that `service install` builds on has to last until then.
    service.run(&["service", "uninstall"]);
    assert!(!runs(restarted) && !service.path("loaded").exists());
}

/// Update now of a release up to 0.4.2 replaces the program and then runs the
/// `gateway restart` of the new one.
#[cfg(target_os = "macos")]
#[test]
fn update_now_can_be_repeated_after_a_refused_restart() {
    let service = Service::registered(true);
    let app = service.path("apps/Fake Blender.app/Contents/MacOS/Fake Blender");
    std::fs::create_dir_all(app.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink("/bin/sleep", &app).unwrap();
    let manifest = serve_release(std::fs::read(service.path("meshy-dcc")).unwrap());
    let mut start = service.cli(service.port, &["handle-url", "meshy-dcc://open?quiet=1"]);
    json_output(
        &start
            .env("MESHY_DCC_UPDATE_MANIFEST_URL", manifest)
            .output()
            .unwrap(),
    );
    std::fs::remove_file(&app).unwrap();
    let before = service.service_pid().unwrap();
    let find_app = || {
        let output = Command::new("pgrep").arg("-f").arg(&app).output().unwrap();
        String::from_utf8(output.stdout)
            .unwrap()
            .trim()
            .parse::<u32>()
            .ok()
    };
    let pid = find_app().unwrap();
    let restarts_end = || {
        let deadline = Instant::now() + Duration::from_secs(60);
        let restart = format!("{} .*gateway restart", service.path("meshy-dcc").display());
        std::thread::sleep(Duration::from_millis(500));
        while Command::new("pgrep")
            .args(["-f", &restart])
            .output()
            .unwrap()
            .status
            .success()
        {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(100));
        }
    };

    for _ in 0..2 {
        let (status, reply) = request("POST", service.port, "/admin/api/update").unwrap();
        assert_eq!(
            (status, &reply["status"]),
            (202, &json!("restarting")),
            "{reply}"
        );
        restarts_end();
        assert_eq!(service.service_pid(), Some(before));
        assert!(get(service.port, "/health").is_some() && find_app() == Some(pid));
    }

    // SAFETY: a process this test started.
    unsafe { libc::kill(pid as i32, libc::SIGTERM) };
    let (status, reply) = request("POST", service.port, "/admin/api/update").unwrap();
    assert_eq!(status, 202, "{reply}");
    let deadline = Instant::now() + Duration::from_secs(60);
    while service.service_pid() == Some(before) || get(service.port, "/health").is_none() {
        assert!(Instant::now() < deadline, "{}", service.manager_calls());
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// An app that a gateway started, and the process the app started.
struct StartedApp {
    app: u32,
    helper: u32,
}

impl StartedApp {
    /// Have the gateway of `service` open a project with an app that keeps running.
    fn from_gateway(service: &Service) -> Self {
        let project = service.path("project");
        let started = project.join("started");
        std::fs::create_dir_all(project.join(".meshy-dcc")).unwrap();
        let script = "sleep 600 & echo $$ $! > \"$1.part\" && mv \"$1.part\" \"$1\" && wait";
        let plan = json!({
            "schema_version": 1,
            "dcc_type": "fakehost",
            "executable": "/bin/sh",
            "argv": ["{executable}", "-c", script, "fakehost", started],
        });
        std::fs::write(
            project.join(".meshy-dcc/launch-plan.json"),
            plan.to_string(),
        )
        .unwrap();
        let answer = call_tool(
            service.port,
            "lifecycle",
            &json!({"action": "start", "dcc_type": "fakehost", "project": project,
                    "request_id": "start-app", "timeout_ms": 5000}),
        );
        let deadline = Instant::now() + Duration::from_secs(30);
        while !started.exists() {
            assert!(Instant::now() < deadline, "the app never ran: {answer}");
            std::thread::sleep(Duration::from_millis(50));
        }
        let pids = std::fs::read_to_string(&started).unwrap();
        let (app, helper) = pids.trim().split_once(' ').unwrap();
        Self {
            app: app.parse().unwrap(),
            helper: helper.parse().unwrap(),
        }
    }

    /// Whether both still run. One that ended stays a zombie while the gateway
    /// that started it runs.
    fn runs(&self) -> bool {
        [self.app, self.helper].iter().all(|pid| {
            let output = Command::new("ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output()
                .unwrap();
            let state = String::from_utf8_lossy(&output.stdout).trim().to_string();
            !state.is_empty() && !state.starts_with('Z')
        })
    }
}

impl Drop for StartedApp {
    fn drop(&mut self) {
        for pid in [self.app, self.helper] {
            let _ = Command::new("kill").arg(pid.to_string()).output();
        }
    }
}

/// Call a tool of the gateway on `port` as an MCP client does.
fn call_tool(port: u16, name: &str, arguments: &Value) -> String {
    let url = format!("http://127.0.0.1:{port}/mcp");
    let post = |session: Option<&str>, body: Value| {
        let mut command = Command::new("curl");
        command.args(["-s", "-i", "--noproxy", "*", "-m", "60", &url]);
        command.args(["-H", "content-type: application/json"]);
        command.args(["-H", "accept: application/json, text/event-stream"]);
        command.args(["-H", "mcp-protocol-version: 2025-06-18"]);
        if let Some(session) = session {
            command.args(["-H", &format!("mcp-session-id: {session}")]);
        }
        let output = command.args(["-d", &body.to_string()]).output().unwrap();
        String::from_utf8(output.stdout).unwrap()
    };
    let initialized = post(
        None,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "service-test", "version": "0"}}}),
    );
    let session = initialized
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(header, _)| header.eq_ignore_ascii_case("mcp-session-id"))
        .unwrap_or_else(|| panic!("no session: {initialized}"))
        .1
        .trim();
    post(
        Some(session),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}}),
    );
    post(
        Some(session),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
               "params": {"name": name, "arguments": arguments}}),
    )
}

#[test]
fn an_app_the_gateway_started_outlives_every_end_of_the_gateway() {
    let service = Service::registered(true);
    service.run(&["ui", "--no-open"]);
    let port = service.port.to_string();
    let app = StartedApp::from_gateway(&service);
    assert!(app.runs());

    let mut before = service.service_pid();
    let mut replaced = |how: &str| {
        // launchd ends what is left of the group when the job is gone.
        service.run(&["ui", "--no-open"]);
        assert_ne!(
            service.service_pid(),
            before,
            "{how}: the gateway did not end"
        );
        before = service.service_pid();
        assert!(app.runs(), "{how} ended the app");
    };
    service.run(&["gateway", "restart", "--port", &port]);
    replaced("gateway restart");
    service.run(&["gateway", "stop", "--port", &port]);
    replaced("gateway stop");
    let gateway = service.service_pid().unwrap().to_string();
    Command::new("kill")
        .args(["-9", &gateway])
        .status()
        .unwrap();
    while get(service.port, "/health").is_some() {
        std::thread::sleep(Duration::from_millis(50));
    }
    replaced("a crash of the gateway");
}

/// The registry of this command knows nothing of the service, so it may not
/// touch it, running or not.
#[test]
fn a_restart_with_another_registry_leaves_the_service_running() {
    let service = Service::registered(true);
    service.run(&["ui", "--no-open"]);
    let before = service.service_pid();
    let port = service.port.to_string();
    let output = service
        .cli(
            service.port,
            &["gateway", "restart", "--port", &port, "--registry-dir"],
        )
        .arg(service.path("elsewhere"))
        .output()
        .unwrap();
    assert!(!output.status.success());
    std::thread::sleep(Duration::from_secs(1));
    assert!(!service.manager_calls().contains(STOPPED));
    assert!(get(service.port, "/health").is_some());
    assert_eq!(service.service_pid(), before);
}

/// launchd would start the service without them.
#[test]
fn settings_the_service_cannot_see_keep_the_gateway_out_of_launchd() {
    let service = Service::registered(true);
    service.run(&["telemetry", "on"]);
    let mut ui = service.cli(service.port, &["ui", "--no-open"]);
    ui.env("MESHY_DCC_GATEWAY_ADMIN_DB", service.path("other.db"))
        .env("MESHY_DCC_NO_ADMIN", "0");
    // Telemetry is not what keeps it out, so turning it off would not help.
    let output = ui.env("DO_NOT_TRACK", "1").output().unwrap();
    json_output(&output);
    assert!(!String::from_utf8_lossy(&output.stderr).contains("telemetry off"));
    assert_eq!(service.service_pid(), None);
    assert_eq!(idle_timeout(service.port), 0);
    assert!(service.path("other.db").exists());
}

/// Turning telemetry off must hold, but costs the gateway launchd only when
/// the service would send.
#[test]
fn telemetry_turned_off_here_keeps_the_gateway_out_of_launchd_only_when_the_service_would_send() {
    for (saved, inherited, caller, by_launchd) in [
        ("on", "", ("MESHY_DCC_TELEMETRY", "0"), false),
        ("off", "", ("DO_NOT_TRACK", "1"), true),
        (
            "on",
            "MESHY_DCC_TELEMETRY=0",
            ("MESHY_DCC_TELEMETRY", "0"),
            true,
        ),
    ] {
        let service = Service::registered(true);
        service.run(&["telemetry", saved]);
        service.set_environment(inherited);
        let port = service.port.to_string();
        for args in [
            &["ui", "--no-open"][..],
            &["gateway", "restart", "--port", &port],
        ] {
            let mut command = service.cli(service.port, args);
            let output = command.env(caller.0, caller.1).output().unwrap();
            // Outside the JSON, and only where turning it off for good helps.
            json_output(&output);
            let said = String::from_utf8_lossy(&output.stderr);
            let hints = said.matches("`meshy-dcc telemetry off`").count();
            assert_eq!(hints, usize::from(!by_launchd), "{args:?}\n{said}");
            let (_, health) = get(service.port, "/admin/api/health").unwrap();
            assert_eq!(
                health["gateway"]["current"]["pid"] == json!(service.service_pid()),
                by_launchd,
                "{args:?} with {caller:?}, saved {saved}, launchd has {inherited:?}"
            );
            assert_eq!(idle_timeout(service.port), 0);
        }
    }
}

#[test]
fn an_unloaded_service_still_keeps_the_gateway_and_other_ports_are_not_its_own() {
    let service = Service::registered(false);
    service.run(&["ui", "--no-open"]);
    assert_eq!(service.service_pid(), None);
    assert_eq!(idle_timeout(service.port), 0);

    let other = unused_port();
    json_output(&service.cli(other, &["ui", "--no-open"]).output().unwrap());
    let idle = idle_timeout(other);
    service.stop(other);
    assert_eq!(idle, 30);
}

/// Serves `binary` as release 99.0.0; returns the manifest's URL.
fn serve_release(binary: Vec<u8>) -> String {
    use sha2::{Digest, Sha256};
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let manifest = json!({"meshy-dcc": {
        "version": "99.0.0",
        "url": format!("{base}/meshy-dcc"),
        "sha256": hex::encode(Sha256::digest(&binary)),
    }})
    .to_string()
    .into_bytes();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut request = [0; 2048];
            let _ = stream.read(&mut request);
            let body = match request.starts_with(b"GET /manifest.json ") {
                true => &manifest,
                false => &binary,
            };
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                 content-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(body);
        }
    });
    format!("{base}/manifest.json")
}

#[test]
fn update_now_answers_in_full_and_leaves_the_gateway_to_launchd() {
    let service = Service::registered(true);
    // The gateway inherits it, and so does the restart it asks for.
    service.run(&["telemetry", "on"]);
    service.set_environment("MESHY_DCC_TELEMETRY=0");
    let manifest = serve_release(std::fs::read(service.path("meshy-dcc")).unwrap());
    let mut start = service.cli(service.port, &["handle-url", "meshy-dcc://open?quiet=1"]);
    json_output(
        &start
            .env("MESHY_DCC_UPDATE_MANIFEST_URL", manifest)
            .output()
            .unwrap(),
    );
    let before = service.service_pid().unwrap();

    let (status, reply) = request("POST", service.port, "/admin/api/update").unwrap();
    assert_eq!(status, 202, "{reply}");
    assert_eq!(reply["status"], "restarting", "{reply}");
    assert_eq!(reply["target_version"], "99.0.0", "{reply}");

    let deadline = Instant::now() + Duration::from_secs(60);
    while service.service_pid() == Some(before) || get(service.port, "/health").is_none() {
        assert!(Instant::now() < deadline, "{}", service.manager_calls());
        std::thread::sleep(Duration::from_millis(200));
    }
    let (_, health) = get(service.port, "/admin/api/health").unwrap();
    assert_eq!(
        health["gateway"]["current"]["pid"],
        service.service_pid().unwrap(),
        "{health}"
    );
    assert_eq!(idle_timeout(service.port), 0);
}

/// The options stay as they were set, on or off, whatever environment the
/// command that restarts the gateway runs in.
#[test]
fn a_restart_keeps_the_options_the_gateway_was_started_with() {
    let service = Service::registered(false);
    for (started_with, restarted_with, admin) in [("1", None, 404), ("0", Some("1"), 200)] {
        let port = unused_port();
        let port_arg = port.to_string();
        let mut start = service.cli(port, &["gateway", "start", "--port", &port_arg]);
        json_output(
            &start
                .env("MESHY_DCC_NO_ADMIN", started_with)
                .output()
                .unwrap(),
        );
        assert_eq!(get(port, "/admin/api/health").unwrap().0, admin);

        let mut restart = service.cli(port, &["gateway", "restart", "--port", &port_arg]);
        if let Some(value) = restarted_with {
            restart.env("MESHY_DCC_NO_ADMIN", value);
        }
        // Twice: the replacement must record the options too.
        let first = json_output(&restart.output().unwrap());
        let between = service.records(port);
        let second = json_output(&restart.output().unwrap());
        let status = get(port, "/admin/api/health").unwrap().0;
        let after = service.records(port);
        service.stop(port);
        assert_ne!(first["started"]["pid"], second["started"]["pid"]);
        assert_eq!(
            status, admin,
            "MESHY_DCC_NO_ADMIN={started_with}\n{first}{between}\n{second}{after}"
        );
    }
}

/// Any command or connector may start the gateway as soon as the old one is
/// gone. It knows nothing of the options, so it has to leave that to the
/// restart. A second restart waits for the first and restarts its gateway.
#[test]
fn a_command_during_a_restart_does_not_start_a_gateway_without_the_options() {
    let service = Service::registered(false);
    let slow = service.path("slow-gateway");
    let program = service.path("meshy-dcc");
    let script = format!("#!/bin/sh\nsleep 3\nexec '{}' \"$@\"\n", program.display());
    std::fs::write(&slow, script).unwrap();
    std::fs::set_permissions(&slow, std::fs::Permissions::from_mode(0o755)).unwrap();

    for (by_flag, queued) in [(false, false), (true, false), (true, true)] {
        let port = unused_port();
        let port_arg = port.to_string();
        let mut start = service.cli(port, &["gateway", "start", "--port", &port_arg]);
        json_output(&start.env("MESHY_DCC_NO_ADMIN", "1").output().unwrap());

        let pidfile = service.path(&format!("registry-{port}/gateway.pid"));
        let restart_by_flag = || {
            let mut restart = service.cli(port, &["gateway", "--restart", "--daemon"]);
            restart
                .args(["--port", &port_arg, "--pidfile"])
                .arg(&pidfile);
            restart
        };
        let mut restart = if by_flag {
            restart_by_flag()
        } else {
            service.cli(port, &["gateway", "restart", "--port", &port_arg])
        };
        let restart = restart.stdout(Stdio::piped()).stderr(Stdio::piped());
        let restart = restart.spawn().unwrap();
        signal_between_gateways(&restart, port, libc::SIGSTOP);
        let mut other = if queued {
            restart_by_flag()
        } else {
            // One restart loses to a launch under way, the other to a finished one.
            let mut ui = service.cli(port, &["--auto-gateway-bin"]);
            ui.arg(if by_flag { &program } else { &slow });
            ui.args(["ui", "--no-open"]);
            ui
        };
        let other = other.stdout(Stdio::piped()).stderr(Stdio::piped());
        let other = other.spawn().unwrap();
        std::thread::sleep(Duration::from_secs(2));
        assert_eq!(unsafe { libc::kill(restart.id() as i32, libc::SIGCONT) }, 0);

        let restart = restart.wait_with_output().unwrap();
        let other = other.wait_with_output().unwrap();
        let status = get(port, "/admin/api/health").unwrap().0;
        let pid = std::fs::read_to_string(&pidfile);
        service.stop(port);
        assert!(pid.is_ok(), "{restart:?}\n{other:?}");
        assert!(restart.status.success(), "{restart:?}");
        assert!(other.status.success(), "{other:?}");
        assert_eq!(status, 404, "{restart:?}\n{other:?}");
    }
}

/// Send `restart` a signal where the old gateway is gone and no new one is up.
fn signal_between_gateways(restart: &Child, port: u16, signal: i32) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
        assert!(Instant::now() < deadline, "the old gateway did not stop");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(unsafe { libc::kill(restart.id() as i32, signal) }, 0);
}

/// A gateway that does not know the launch lock, here for its registry, can
/// take the port during a restart. The restart says so and what to do.
#[test]
fn a_restart_that_another_gateway_answers_is_not_reported_as_done() {
    let service = Service::registered(false);
    for by_flag in [false, true] {
        let port = unused_port();
        let port_arg = port.to_string();
        let mut start = service.cli(port, &["gateway", "start", "--port", &port_arg]);
        json_output(&start.env("MESHY_DCC_NO_ADMIN", "1").output().unwrap());

        let mut restart = if by_flag {
            let mut restart = service.cli(port, &["gateway", "--restart", "--daemon"]);
            restart
                .args(["--port", &port_arg, "--pidfile"])
                .arg(service.path(&format!("registry-{port}/gateway.pid")));
            restart
        } else {
            service.cli(port, &["gateway", "restart", "--port", &port_arg])
        };
        let restart = restart.stdout(Stdio::piped()).stderr(Stdio::piped());
        let restart = restart.spawn().unwrap();
        signal_between_gateways(&restart, port, libc::SIGSTOP);
        let elsewhere = service.path(&format!("elsewhere-{port}"));
        let in_elsewhere = |args: &[&str]| {
            let mut command = service.cli(port, args);
            command.env("MESHY_DCC_REGISTRY_DIR", &elsewhere);
            command.output().unwrap()
        };
        let other = json_output(&in_elsewhere(&["gateway", "start", "--port", &port_arg]));
        assert_eq!(unsafe { libc::kill(restart.id() as i32, libc::SIGCONT) }, 0);
        let restart = restart.wait_with_output().unwrap();
        let still_serving = get(port, "/health");
        in_elsewhere(&["gateway", "stop", "--port", &port_arg]);
        assert!(matches!(still_serving, Some((200, _))), "{restart:?}");

        assert!(!restart.status.success(), "{restart:?}");
        let said = String::from_utf8_lossy(&restart.stderr);
        assert!(
            said.contains("another one that this command did not start"),
            "{said}"
        );
        if by_flag {
            assert!(
                said.contains(&format!("process {}", other["pid"])),
                "{said}"
            );
        } else {
            let error: Value = serde_json::from_slice(&restart.stderr).unwrap();
            let error = &error["error"];
            assert_eq!(
                error["details"]["reason"], "another_gateway_answers",
                "{error}"
            );
            assert_eq!(error["details"]["restarted"], false, "{error}");
            let message = error["message"].as_str().unwrap();
            assert!(
                message.contains(&format!("process {}", other["pid"])),
                "{message}"
            );
            let next = format!("`meshy-dcc gateway --daemon --port {port} --no-admin`");
            assert!(message.contains(&next), "{message}");
        }
    }
}

/// The next gateway has the options even when the restart that stopped the old
/// one is killed before it starts a new one; but not long after, and only once.
#[test]
fn a_killed_restart_leaves_the_options_to_the_next_gateway() {
    let service = Service::registered(true);
    // The service has the option set the other way, so it cannot take over.
    service.set_environment("MESHY_DCC_NO_ADMIN=0");
    for (by_flag, minutes_ago, admin, port) in [
        (false, 0, 404, unused_port()),
        (true, 0, 404, unused_port()),
        (false, 11, 200, unused_port()),
        (false, 0, 404, service.port),
    ] {
        let port_arg = port.to_string();
        let mut start = service.cli(port, &["gateway", "start", "--port", &port_arg]);
        json_output(&start.env("MESHY_DCC_NO_ADMIN", "1").output().unwrap());

        let mut restart = if by_flag {
            let mut restart = service.cli(port, &["gateway", "--restart", "--daemon"]);
            restart
                .args(["--port", &port_arg, "--pidfile"])
                .arg(service.path(&format!("registry-{port}/gateway.pid")));
            restart
        } else {
            service.cli(port, &["gateway", "restart", "--port", &port_arg])
        };
        let restart = restart.stdout(Stdio::null()).stderr(Stdio::null());
        let mut restart = restart.spawn().unwrap();
        signal_between_gateways(&restart, port, libc::SIGKILL);
        restart.wait().unwrap();

        let registry = match port == service.port {
            true => ".meshy-dcc/registry".to_string(),
            false => format!("registry-{port}"),
        };
        let kept = service.path(&format!("{registry}/gateway-restart-{port}.options"));
        let age = Duration::from_secs(minutes_ago * 60);
        let file = std::fs::File::options().write(true).open(&kept).unwrap();
        file.set_modified(std::time::SystemTime::now() - age)
            .unwrap();

        // The killed restart left its lock too.
        let mut next = service.cli(port, &["ui", "--no-open"]);
        next.env("MESHY_DCC_GATEWAY_LAUNCH_LOCK_STALE_SECS", "1");
        std::thread::sleep(Duration::from_secs(1));
        json_output(&next.output().unwrap());
        let status = get(port, "/admin/api/health").unwrap().0;
        // It answers a moment before it removes them.
        let deadline = Instant::now() + Duration::from_secs(10);
        while kept.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let left = kept.exists();
        // Recorded like options that were set, so another restart has them.
        json_output(
            &service
                .cli(port, &["gateway", "restart", "--port", &port_arg])
                .output()
                .unwrap(),
        );
        let restarted = get(port, "/admin/api/health").unwrap().0;
        service.stop(port);
        assert_eq!(
            (status, restarted),
            (admin, admin),
            "{minutes_ago} minutes ago"
        );
        assert!(!left, "the options are used once");

        // Stopped by the user: the next one starts afresh.
        json_output(&service.cli(port, &["ui", "--no-open"]).output().unwrap());
        let afresh = get(port, "/admin/api/health").unwrap().0;
        service.stop(port);
        assert_eq!(afresh, 200);
    }
}

#[test]
fn a_port_held_by_another_program_is_named_at_once() {
    use std::io::{Read, Write};
    let service = Service::registered(true);
    // It answers every request with 200, as any web server may.
    let listener = std::net::TcpListener::bind(("127.0.0.1", service.port)).unwrap();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let _ = stream.read(&mut [0; 1024]);
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\ncontent-length: 11\r\nconnection: close\r\n\r\n{\"ok\":true}",
            );
        }
    });

    let started = Instant::now();
    let output = service
        .cli(service.port, &["handle-url", "meshy-dcc://open"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(started.elapsed() < Duration::from_secs(20));
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    let message = error["error"]["message"].as_str().unwrap();
    assert!(
        message.contains(&format!("Port {} is in use by", service.port)),
        "{error}"
    );

    let doctor = service.run(&["doctor"]);
    let port_use = &doctor["gateway"]["port_use"];
    assert_eq!(port_use["state"], "other_program");
    // A program another test starts right now can hold the port for a moment too.
    let holders = port_use["holders"].as_array().unwrap();
    let this = json!(std::process::id());
    assert!(holders.iter().any(|it| it["pid"] == this), "{port_use}");
    assert_eq!(doctor["status"], "degraded");
}

/// A container, or WSL with systemd off.
#[cfg(target_os = "linux")]
#[test]
fn without_systemd_only_the_links_are_registered_and_the_gateway_starts_by_hand() {
    let service = Service::registered(false);
    let unit = service.path(".config/systemd/user/meshy-dcc-gateway.service");
    std::fs::remove_file(&unit).unwrap();
    std::fs::write(
        service.path("bin/systemctl"),
        "#!/bin/sh\necho 'Failed to connect to bus: No medium found' >&2\nexit 1\n",
    )
    .unwrap();
    let mimeapps = service.path(".config/mimeapps.list");
    let mine = "[Default Applications]\ntext/html=firefox.desktop\n";
    std::fs::write(&mimeapps, mine).unwrap();
    let entry = service.path(".local/share/applications/meshy-dcc-url-handler.desktop");

    let installed = service.run(&["service", "install"]);
    assert_eq!(installed["status"], "links_only", "{installed}");
    let message = installed["message"].as_str().unwrap();
    assert!(message.contains("No medium found"), "{message}");
    assert!(message.contains("meshy-dcc gateway --daemon"), "{message}");
    assert!(entry.exists() && !unit.exists());
    let doctor = service.run(&["doctor"]);
    assert_eq!(doctor["gateway"]["service"]["state"], "unavailable");

    service.run(&["handle-url", "meshy-dcc://open?quiet=1"]);
    assert!(get(service.port, "/health").is_some());

    service.run(&["service", "uninstall"]);
    assert!(!entry.exists());
    assert_eq!(std::fs::read_to_string(&mimeapps).unwrap(), mine);
}
