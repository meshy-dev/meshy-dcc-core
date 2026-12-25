//! CLI process restarts recover launch ownership from Core's authoritative store.

use meshy_dcc::application::instance_launch::LifecycleStore;
use meshy_dcc::domain::start_instance::LifecycleOperation;
use meshy_dcc_transport::discovery::file_registry::FileRegistry;
use meshy_dcc_transport::discovery::types::ServiceEntry;
use serde_json::json;

#[test]
fn list_recovers_the_same_owned_launch_in_fresh_cli_processes() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    std::fs::create_dir(&project).unwrap();
    let operation_id = uuid::Uuid::new_v4().to_string();
    let mut entry = ServiceEntry::new("godot", "127.0.0.1", 18080);
    entry.pid = Some(std::process::id());
    entry.host_pid = entry.pid;
    entry
        .metadata
        .insert("meshy_dcc_operation_id".into(), operation_id.clone());
    entry
        .metadata
        .insert("meshy_dcc_project".into(), project.display().to_string());
    let registry = FileRegistry::new(root.path()).unwrap();
    registry.register(entry.clone()).unwrap();
    let mut operation = LifecycleOperation::new(
        operation_id.clone(),
        "godot",
        &project,
        &project.join("Godot"),
        None,
    );
    operation.pid = entry.host_pid;
    operation.instance_id = Some(entry.instance_id.to_string());
    operation.owned = true;
    operation.launched = true;
    let store = LifecycleStore::new(root.path());
    store.save(&operation).unwrap();

    let registry = root.path().to_string_lossy();
    let args = ["--no-auto-gateway", "--gateway", "local", "list"];
    for _ in 0..2 {
        let inventory =
            crate::support::run_json_with_env(&args, &[("MESHY_DCC_REGISTRY_DIR", &registry)]);
        assert_eq!(inventory["total"], 1);
        assert_eq!(
            inventory["instances"][0]["launch"],
            json!({
                "operation_id": operation_id, "owned": true, "launched": true,
            })
        );
    }

    operation.pid = Some(std::process::id() + 1);
    store.save(&operation).unwrap();
    let inventory =
        crate::support::run_json_with_env(&args, &[("MESHY_DCC_REGISTRY_DIR", &registry)]);
    assert_eq!(inventory["total"], 1);
    assert!(inventory["instances"][0].get("launch").is_none());
}

/// The app of [`an_app_that_never_registered_closes_only_with_consent`]. Does
/// nothing unless a launch started this process.
#[test]
fn fake_host_that_never_registers() {
    if std::env::var_os("MESHY_DCC_START_OPERATION_ID").is_some() {
        std::thread::sleep(std::time::Duration::from_secs(60));
    }
}

#[test]
fn an_app_that_never_registered_closes_only_with_consent() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    std::fs::create_dir(&project).unwrap();
    let plan = root.path().join("plan.json");
    let document = json!({
        "schema_version": 1,
        "dcc_type": "custom-host",
        "executable": std::env::current_exe().unwrap(),
        "argv": [
            "{executable}",
            "--exact",
            "cli_launch_ownership::fake_host_that_never_registers",
        ],
    });
    std::fs::write(&plan, document.to_string()).unwrap();
    // A fresh CLI process each time: only the launch record carries over.
    let cli = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_meshy-dcc"))
            .args([
                "--no-auto-gateway",
                "--gateway",
                "local",
                "--output",
                "json",
            ])
            .args(args)
            .env("MESHY_DCC_REGISTRY_DIR", root.path().join("registry"))
            .output()
            .unwrap()
    };
    let json = |bytes: &[u8]| -> serde_json::Value {
        serde_json::from_slice(bytes)
            .unwrap_or_else(|error| panic!("{error}: {}", String::from_utf8_lossy(bytes)))
    };

    let start = cli(&[
        "start-instance",
        "--dcc-type",
        "custom-host",
        "--project",
        project.to_str().unwrap(),
        "--launch-plan",
        plan.to_str().unwrap(),
        "--timeout-secs",
        "1",
        "--yes",
    ]);
    let report = json(&start.stdout);
    let id = report["operation_id"].as_str().unwrap();
    let refused = cli(&["stop-instance", "--operation-id", id]);
    let closed = cli(&["stop-instance", "--operation-id", id, "--discard-unsaved"]);
    let repeated = cli(&["stop-instance", "--operation-id", id]);

    assert!(!start.status.success());
    assert_eq!(
        report["recovery"]["state"], "awaiting_registration",
        "{report:#}"
    );
    assert!(!refused.status.success());
    let refusal = String::from_utf8_lossy(&refused.stderr);
    assert!(refusal.contains("unsaved_state_unknown"), "{refusal}");
    assert!(refusal.contains("awaiting_registration"), "{refusal}");
    assert!(
        closed.status.success(),
        "{}",
        String::from_utf8_lossy(&closed.stderr)
    );
    let closed = json(&closed.stdout);
    assert_eq!(closed["exited"], true, "{closed:#}");
    assert_eq!(closed["terminated"], true, "{closed:#}");
    assert!(repeated.status.success());
    assert_eq!(json(&repeated.stdout)["terminated"], false);
}
