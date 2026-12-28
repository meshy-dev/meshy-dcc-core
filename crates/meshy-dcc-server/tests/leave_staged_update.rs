//! A status command's request to leave a staged update reaches only the
//! gateway it starts. The process that `gateway --daemon` or `--restart` hands
//! over to never inherits it, so that successor applies the server's update.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

const LEAVE_STAGED_UPDATE_ENV: &str = "MESHY_DCC_LEAVE_STAGED_UPDATE";

struct Fixture {
    root: tempfile::TempDir,
    staging: PathBuf,
    pidfile: PathBuf,
    port: u16,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        #[cfg(target_os = "windows")]
        let staging = root.path().join("appdata/update/meshy-dcc-server");
        #[cfg(target_os = "linux")]
        let staging = root
            .path()
            .join("xdg-data/meshy-dcc/update/meshy-dcc-server");
        #[cfg(target_os = "macos")]
        let staging = root
            .path()
            .join("home/Library/Application Support/update/meshy-dcc-server");
        let pidfile = root.path().join("gateway.pid");
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        Self {
            root,
            staging,
            pidfile,
            port,
        }
    }

    /// A legacy unsigned stage: a server that applies staged updates at
    /// start-up quarantines it, and nothing ever executes these bytes.
    fn stage(&self) {
        std::fs::create_dir_all(&self.staging).unwrap();
        std::fs::write(self.staging.join("pending.marker"), "pending").unwrap();
        std::fs::write(self.staging.join("pending.bin"), "never executed").unwrap();
    }

    fn staged(&self) -> bool {
        self.staging.join("pending.marker").exists()
    }

    fn gateway(&self, extra: &[&str], leave: bool) -> Output {
        let root = self.root.path();
        let registry = root.join("registry");
        let mut command = Command::new(env!("CARGO_BIN_EXE_meshy-dcc-server"));
        command
            .arg("gateway")
            .args(["--host", "127.0.0.1", "--port", &self.port.to_string()])
            .args(["--registry-dir", registry.to_str().unwrap()])
            .args(["--pidfile", self.pidfile.to_str().unwrap()])
            .args(extra)
            .env("HOME", root.join("home"))
            .env("USERPROFILE", root.join("home"))
            .env("APPDATA", root.join("appdata"))
            .env("LOCALAPPDATA", root.join("appdata"))
            .env("XDG_DATA_HOME", root.join("xdg-data"))
            .env("MESHY_DCC_DATA_DIR", root.join("data"))
            .env("MESHY_DCC_LOG_DIR", root.join("logs"))
            .env("MESHY_DCC_REGISTRY_DIR", &registry)
            .env("MESHY_DCC_GATEWAY_ADMIN_DB", root.join("admin.sqlite"))
            .env("MESHY_DCC_UPDATE_CACHE_DIR", root.join("update-cache"))
            .env("MESHY_DCC_DISABLE_UPDATE_CHECK", "1")
            .env("MESHY_DCC_TELEMETRY", "0")
            .env("DO_NOT_TRACK", "1")
            .env_remove(LEAVE_STAGED_UPDATE_ENV);
        if leave {
            command.env(LEAVE_STAGED_UPDATE_ENV, "1");
        }
        command.output().unwrap()
    }

    fn pid(&self) -> Option<u32> {
        std::fs::read_to_string(&self.pidfile)
            .ok()?
            .trim()
            .parse()
            .ok()
    }

    /// Wait until the pidfile names a live gateway other than `previous` that
    /// answers on its port.
    fn wait_for_gateway(&self, previous: Option<u32>) -> u32 {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(pid) = self.pid().filter(|pid| Some(*pid) != previous)
                && std::net::TcpStream::connect(("127.0.0.1", self.port)).is_ok()
            {
                return pid;
            }
            assert!(Instant::now() < deadline, "the gateway did not come up");
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(pid) = self.pid() {
            stop(pid);
        }
    }
}

fn stop(pid: u32) {
    #[cfg(unix)]
    let _ = Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status();
    #[cfg(windows)]
    let _ = Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/F"])
        .status();
}

/// Whether `name` was in `pid`'s environment when it started; `None` where
/// this platform cannot tell.
fn started_with(pid: u32, name: &str) -> Option<bool> {
    let prefix = format!("{name}=");
    if Path::new("/proc").join(pid.to_string()).exists() {
        let environ = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
        return Some(
            environ
                .split(|byte| *byte == 0)
                .any(|entry| entry.starts_with(prefix.as_bytes())),
        );
    }
    if cfg!(target_os = "macos") {
        let output = Command::new("ps")
            .args(["eww", "-o", "command=", "-p", &pid.to_string()])
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&output.stdout);
        return Some(
            text.split_whitespace()
                .any(|word| word.starts_with(&prefix)),
        );
    }
    None
}

#[test]
fn the_daemon_successor_of_a_requested_gateway_applies_the_server_update() {
    let fixture = Fixture::new();
    fixture.stage();

    let output = fixture.gateway(&["--daemon"], true);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let pid = fixture.wait_for_gateway(None);

    assert!(
        !fixture.staged(),
        "the daemon successor inherited the request and left the server update"
    );
    assert_ne!(started_with(pid, LEAVE_STAGED_UPDATE_ENV), Some(true));
}

#[test]
fn the_restarted_gateway_applies_the_server_update() {
    let fixture = Fixture::new();
    let output = fixture.gateway(&["--daemon"], false);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let first = fixture.wait_for_gateway(None);
    fixture.stage();

    let output = fixture.gateway(&["--daemon", "--restart"], true);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let second = fixture.wait_for_gateway(Some(first));

    assert!(
        !fixture.staged(),
        "the restarted gateway inherited the request and left the server update"
    );
    assert_ne!(started_with(second, LEAVE_STAGED_UPDATE_ENV), Some(true));
}
