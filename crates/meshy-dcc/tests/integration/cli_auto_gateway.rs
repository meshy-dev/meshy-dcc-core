use std::process::{Command, Output};
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;

fn cli_command() -> Command {
    Command::new(env!("CARGO_BIN_EXE_meshy-dcc"))
}

/// `Command::output()` as an agent sees it: done only when stdout and stderr
/// reach EOF, which a detached child holding the pipes would postpone.
fn output_within(mut command: Command, limit: Duration) -> Output {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || tx.send(command.output()));
    rx.recv_timeout(limit)
        .expect("CLI output stayed open: a child it started holds the pipes")
        .unwrap()
}

fn unused_loopback_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

struct AutoGatewayCleanup<'a> {
    host: &'a str,
    port: u16,
    envs: &'a [(&'a str, &'a str)],
}

impl Drop for AutoGatewayCleanup<'_> {
    fn drop(&mut self) {
        let mut command = cli_command();
        let port_s = self.port.to_string();
        command.args([
            "--no-auto-gateway",
            "gateway",
            "stop",
            "--host",
            self.host,
            "--port",
            port_s.as_str(),
        ]);
        for (key, value) in self.envs {
            command.env(key, value);
        }
        let _ = command.output();
    }
}

#[test]
fn list_auto_starts_builtin_local_gateway() {
    let port = unused_loopback_port();
    let base_url = format!("http://127.0.0.1:{port}");
    let registry = TempDir::new().unwrap();
    let registry_s = registry.path().to_string_lossy().to_string();
    let cli_bin = env!("CARGO_BIN_EXE_meshy-dcc");
    let envs = [
        ("MESHY_DCC_REGISTRY_DIR", registry_s.as_str()),
        ("MESHY_DCC_GATEWAY_IDLE_TIMEOUT_SECS", "1"),
    ];
    let _cleanup = AutoGatewayCleanup {
        host: "127.0.0.1",
        port,
        envs: &envs,
    };

    let output = {
        let mut command = cli_command();
        command.args([
            "--base-url",
            &base_url,
            "--auto-gateway-bin",
            cli_bin,
            "--auto-gateway-timeout-secs",
            "15",
            "list",
        ]);
        for (key, value) in &envs {
            command.env(key, value);
        }
        output_within(command, Duration::from_secs(60))
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stderr.contains("auto-started gateway"),
        "list should auto-start the local gateway before inventory: {stderr}"
    );
    let inventory: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(inventory["gateway"]["current"]["host"], "127.0.0.1");
    assert_eq!(inventory["gateway"]["current"]["port"], json!(port));
    assert!(inventory["instances"].as_array().is_some());
}

/// The login item runs `meshy-dcc gateway` in the foreground and keeps its
/// stderr as the gateway log, so the process must write its own log there.
#[test]
fn a_foreground_gateway_logs_to_stderr() {
    let port = unused_loopback_port();
    let root = TempDir::new().unwrap();
    let log_path = root.path().join("gateway.stderr.log");
    let mut command = cli_command();
    command
        .args(["gateway", "--host", "127.0.0.1", "--port"])
        .arg(port.to_string())
        .env("HOME", root.path())
        .env("MESHY_DCC_DATA_DIR", root.path().join("data"))
        .env("MESHY_DCC_REGISTRY_DIR", root.path().join("registry"))
        .env(
            "MESHY_DCC_GATEWAY_ADMIN_DB",
            root.path().join("admin.sqlite"),
        )
        .env("MESHY_DCC_TELEMETRY", "0")
        .env("MESHY_DCC_GATEWAY_IDLE_TIMEOUT_SECS", "30")
        .env_remove("MESHY_DCC_LOG_LEVEL")
        .env_remove("MCP_LOG_LEVEL")
        .env_remove("RUST_LOG")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::fs::File::create(&log_path).unwrap());
    let mut child = command.spawn().unwrap();

    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let mut log = String::new();
    while std::time::Instant::now() < deadline {
        log = std::fs::read_to_string(&log_path).unwrap_or_default();
        if log.contains("standalone gateway running") {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let _ = child.kill();
    let _ = child.wait();

    assert!(
        log.contains("standalone gateway running"),
        "the foreground gateway should log its start to stderr, got: {log:?}"
    );
    assert!(
        !log.contains(" DEBUG "),
        "the default level should leave out debug lines: {log}"
    );
}
