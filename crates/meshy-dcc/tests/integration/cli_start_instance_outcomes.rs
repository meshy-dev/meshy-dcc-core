//! `start-instance` tells a refused project path, which starts nothing, from a
//! launched host that was not seen ready in time.

use std::path::Path;

use serde_json::{Value, json};

struct Outcome {
    exit_code: i32,
    report: Value,
    stderr: String,
}

impl Outcome {
    fn error(&self) -> Value {
        let line = self.stderr.lines().last().unwrap_or_default();
        serde_json::from_str::<Value>(line)
            .unwrap_or_else(|error| panic!("{error}: {}", self.stderr))["error"]
            .clone()
    }
}

fn isolated_cli(root: &Path) -> std::process::Command {
    let mut command = crate::support::cli_command();
    command
        .env("HOME", root)
        .env("USERPROFILE", root)
        .env("CFFIXED_USER_HOME", root)
        .env("MESHY_DCC_DATA_DIR", root.join("data"))
        .env(
            "MESHY_DCC_GATEWAY_PROFILES_FILE",
            root.join("profiles.json"),
        )
        .env("MESHY_DCC_DISABLE_UPDATE_CHECK", "1")
        .env("MESHY_DCC_TELEMETRY", "0")
        .env("MESHY_DCC_REGISTRY_DIR", root.join("registry"))
        .env_remove("MESHY_DCC_CLI_NO_AUTO_GATEWAY")
        .env(
            "MESHY_DCC_GATEWAY_PORT",
            crate::support::unused_loopback_port().to_string(),
        );
    command
}

/// Start the fake host of `plan` for `project`. With `gateway`, the command
/// may bring up a gateway, whose binary does not exist: trying to is reported.
fn start(root: &Path, project: &Path, plan: &Path, gateway: bool) -> Outcome {
    let base_url = format!(
        "http://127.0.0.1:{}",
        crate::support::unused_loopback_port()
    );
    let mut command = isolated_cli(root);
    command.args(["--output", "json", "--base-url", &base_url]);
    if gateway {
        command
            .arg("--auto-gateway-bin")
            .arg(root.join("no-such-gateway"));
    } else {
        command.args(["--no-auto-gateway", "--require-gateway"]);
    }
    let output = command
        .args(["start-instance", "--dcc-type", "custom-host", "--project"])
        .arg(project)
        .arg("--launch-plan")
        .arg(plan)
        .args(["--timeout-secs", "1", "--wait-ready", "--yes"])
        .output()
        .unwrap();
    Outcome {
        exit_code: output.status.code().unwrap(),
        report: serde_json::from_slice(&output.stdout).unwrap(),
        stderr: String::from_utf8(output.stderr).unwrap(),
    }
}

/// A launch plan whose host leaves `started` behind and never registers.
fn fake_host(root: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let started = root.join("started");
    let plan = root.join("plan.json");
    std::fs::write(
        &plan,
        json!({
            "schema_version": 1,
            "dcc_type": "custom-host",
            "executable": "/bin/sh",
            "argv": ["{executable}", "-c", ": > \"$1\"; exec sleep 5", "host", started],
        })
        .to_string(),
    )
    .unwrap();
    (plan, started)
}

#[test]
fn a_refused_project_path_is_invalid_input_and_starts_nothing() {
    let root = tempfile::tempdir().unwrap();
    let (plan, started) = fake_host(root.path());
    let file = root.path().join("scene.blend");
    std::fs::write(&file, b"scene").unwrap();

    #[cfg(unix)]
    let link = root.path().join("loop");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&link, &link).unwrap();
    for (project, reason) in [
        (root.path().join("missing"), "project_not_found"),
        (file, "project_not_directory"),
        #[cfg(unix)]
        (link, "project_inaccessible"),
    ] {
        let outcome = start(root.path(), &project, &plan, true);
        let error = outcome.error();

        assert_eq!(outcome.exit_code, 2, "{error}");
        assert_eq!(error["code"], "INVALID_INPUT");
        assert_eq!(error["exit_code"], 2);
        assert_eq!(error["retryable"], false);
        assert_eq!(error["details"]["category"], "invalid_input");
        assert_eq!(error["details"]["reason"], reason);
        assert_eq!(
            error["details"]["input"],
            json!({"field": "project", "expected": "existing_directory"})
        );
        assert_eq!(error["details"]["launched"], false);
        assert!(error["details"].get("operation_id").is_none());
        assert!(!error.to_string().contains(&json!(project).to_string()));
        // The report on stdout keeps its earlier fields and names the same cause.
        assert_eq!(outcome.report["blocking_state"], "project_not_found");
        assert_eq!(outcome.report["next_action"]["id"], "fix_project_path");
        for field in ["category", "reason", "input"] {
            assert_eq!(outcome.report[field], error["details"][field]);
        }

        assert!(!started.exists(), "the host was started");
        assert!(!root.path().join("registry/start-instance").exists());
        // Only the error itself: no gateway was started or tried either.
        assert_eq!(outcome.stderr.lines().count(), 1, "{}", outcome.stderr);
    }
}

#[cfg(unix)]
#[test]
fn a_launch_that_times_out_is_unknown_and_never_suggests_another_start() {
    let root = tempfile::tempdir().unwrap();
    let (plan, started) = fake_host(root.path());
    let project = root.path().join("project");
    std::fs::create_dir(&project).unwrap();

    let first = start(root.path(), &project, &plan, false);
    assert!(started.exists());
    std::fs::remove_file(&started).unwrap();
    // The host still runs, so the same command waits for it instead of
    // starting another, and its answer is as cautious.
    let second = start(root.path(), &project, &plan, false);
    assert!(!started.exists(), "a second host was started");

    for (outcome, launched, blocking_state) in [
        (&first, true, "timeout"),
        (&second, false, "adapter_bootstrap"),
    ] {
        let error = outcome.error();
        assert_eq!(outcome.exit_code, 3, "{error}");
        assert_eq!(error["code"], "UNAVAILABLE");
        assert_eq!(error["retryable"], false);
        assert_eq!(error["details"]["category"], "outcome_unknown");
        assert_eq!(error["details"]["reason"], "outcome_unknown");
        assert_eq!(error["details"]["blocking_state"], blocking_state);
        assert_eq!(error["details"]["launched"], launched);
        assert!(error["details"]["operation_id"].is_string());
        assert!(error["details"].get("input").is_none());

        assert_eq!(outcome.report["retryable"], false);
        assert_eq!(outcome.report["next_action"]["id"], "check_running_host");
        let command = outcome.report["next_action"]["command"].to_string();
        assert!(command.contains("\"list\""), "{command}");
        assert!(!command.contains("start-instance"), "{command}");
        assert!(!command.contains("--base-url"), "{command}");
        assert!(command.contains("--no-auto-gateway"), "{command}");
    }
    // Run the suggested command verbatim, with a conflicting profile and
    // transport in the environment. Only the launch machine can observe it.
    let args = first.report["next_action"]["command"].as_array().unwrap();
    let output = isolated_cli(root.path())
        .env("MESHY_DCC_GATEWAY_PROFILE", "other-machine")
        .env("MESHY_DCC_CLI_REQUIRE_GATEWAY", "true")
        .env("MESHY_DCC_CLI_TRANSPORT", "rest")
        .args(args.iter().skip(1).map(|arg| arg.as_str().unwrap()))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let list: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(list["source"], "local_registry");
    assert_eq!(list["registry_dir"], json!(root.path().join("registry")));
    assert!(first.error()["details"]["pid"].is_u64());
    assert_eq!(
        second.error()["details"]["converged_on_operation_id"],
        first.report["operation_id"]
    );
}
