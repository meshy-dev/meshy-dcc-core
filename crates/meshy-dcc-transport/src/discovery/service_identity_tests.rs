//! Regression tests for the identity / lineage envelope.
//!
//! The hard constraint these pin: rows written **without** the envelope (every
//! released connector) must behave exactly as they did before it existed —
//! same parse, same wire shape, no new keys. Rows written **with** it must
//! survive `services.json`.

use super::{
    ProcessVariable, ServiceRole, known_start_time, observe_running_process, process_variable,
    running_process_started_at, system_time_to_unix_secs,
};
use crate::discovery::file_registry::FileRegistry;
use crate::discovery::types::{ServiceEntry, ServiceKey};
use std::time::{Duration, SystemTime};

/// A row with exactly the keys a released Blender connector writes: struct
/// timestamps, the project binding and launch operation in metadata, and no
/// identity envelope.
fn released_connector_row() -> serde_json::Value {
    serde_json::json!({
        "schema_version": 1,
        "dcc_type": "blender",
        "instance_id": "00000000-0000-0000-0000-000000000001",
        "host": "127.0.0.1",
        "port": 18812,
        "version": "5.0.1",
        "adapter_dcc": "blender",
        "scene": "",
        "pid": 4321,
        "sentinel_path": "/tmp/registry/sentinels/blender-1.lock",
        "metadata": {
            "gateway_guardian_enabled": "true",
            "gateway_recovery_driver": "sidecar",
            "gateway_runtime_mode": "standalone",
            "meshy_dcc_instance_type": "gui",
            "meshy_dcc_operation_id": "00000000-0000-0000-0000-0000000000aa",
            "meshy_dcc_project": "/projects/demo",
            "meshy_dcc_server_version": "0.2.4",
            "registration_refresh_mode": "heartbeat",
        },
        "registered_at": {"secs_since_epoch": 1_712_345_678, "nanos_since_epoch": 500_000_000},
        "last_heartbeat": {"secs_since_epoch": 1_712_345_690, "nanos_since_epoch": 0},
        "status": "available",
    })
}

/// Legacy multi-document row from a second host family, written by a Python
/// bridge plugin with float timestamps and no envelope.
fn legacy_bridge_row() -> serde_json::Value {
    serde_json::json!({
        "dcc_type": "photoshop",
        "instance_id": "00000000-0000-0000-0000-000000000002",
        "host": "127.0.0.1",
        "port": 18813,
        "scene": "/jobs/poster.psd",
        "documents": ["/jobs/poster.psd", "/jobs/hero.psd"],
        "pid": 9001,
        "display_name": "PS-Marketing",
        "registered_at": 1712345678,
        "last_heartbeat": 1712345699,
        "status": "busy",
    })
}

fn parse_row(row: serde_json::Value) -> ServiceEntry {
    serde_json::from_value(row).expect("legacy row must deserialize")
}

fn envelope_keys() -> [&'static str; 4] {
    ["launch_id", "parent_pid", "role", "started_at"]
}

#[test]
fn released_connector_row_deserializes_with_unknown_envelope() {
    let entry = parse_row(released_connector_row());

    assert_eq!(entry.launch_id, None);
    assert_eq!(entry.parent_pid, None);
    assert_eq!(entry.role, None);
    assert_eq!(entry.started_at, None);
    // Everything the row *did* carry is untouched.
    assert_eq!(entry.dcc_type, "blender");
    assert_eq!(entry.pid, Some(4321));
    assert_eq!(entry.version.as_deref(), Some("5.0.1"));
    assert_eq!(
        entry.metadata.get("meshy_dcc_project").map(String::as_str),
        Some("/projects/demo")
    );
    let registered = entry
        .registered_at
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap();
    assert_eq!(registered.as_secs(), 1_712_345_678);
    assert_eq!(registered.subsec_nanos(), 500_000_000);
}

#[test]
fn legacy_rows_keep_their_wire_shape_after_a_read_write_cycle() {
    // Reading a legacy row and writing it back must not grow the payload.
    // `skip_serializing_if` keeps the four keys out.
    for row in [released_connector_row(), legacy_bridge_row()] {
        let original: Vec<String> = row.as_object().unwrap().keys().cloned().collect();
        let written = serde_json::to_value(parse_row(row)).unwrap();
        for key in envelope_keys() {
            assert!(
                written.get(key).is_none(),
                "legacy row must not gain `{key}`: {written}"
            );
        }
        for key in original {
            assert!(written.get(&key).is_some(), "legacy row lost `{key}`");
        }
    }
    let written = serde_json::to_value(parse_row(legacy_bridge_row())).unwrap();
    assert_eq!(
        written["documents"],
        serde_json::json!(["/jobs/poster.psd", "/jobs/hero.psd"])
    );
}

#[test]
fn a_stamped_row_still_parses_when_a_reader_ignores_the_envelope() {
    // A reader built before the envelope sees the four keys as unknown fields.
    // The row must not be rejected for carrying keys a reader does not know.
    let mut row = released_connector_row();
    row["launch_id"] = serde_json::json!("launch-7f3c");
    row["parent_pid"] = serde_json::json!(4242);
    row["role"] = serde_json::json!("host");
    row["started_at"] = serde_json::json!(1_712_345_600);
    row["some_future_field"] = serde_json::json!({"nested": true});

    let entry = parse_row(row);
    assert_eq!(entry.launch_id.as_deref(), Some("launch-7f3c"));
    assert_eq!(entry.role, Some(ServiceRole::Host));
    assert_eq!(entry.pid, Some(4321));
}

#[test]
fn legacy_rows_are_never_the_same_launch() {
    let blender = parse_row(released_connector_row());
    let photoshop = parse_row(legacy_bridge_row());
    let other_blender = parse_row(released_connector_row());

    // Absence is *unknown*, not evidence of a shared launch — collapsing on
    // `None` would merge unrelated sessions from pre-envelope adapters.
    assert!(!blender.same_launch(&other_blender));
    assert!(!blender.same_launch(&photoshop));
}

#[test]
fn constructors_leave_the_envelope_unset() {
    for entry in [
        ServiceEntry::new("maya", "127.0.0.1", 18812),
        ServiceEntry::with_address(
            "maya",
            crate::ipc::TransportAddress::named_pipe("meshy-dcc-maya-1"),
        ),
    ] {
        assert_eq!(entry.launch_id, None);
        assert_eq!(entry.parent_pid, None);
        assert_eq!(entry.role, None);
        assert_eq!(entry.started_at, None);

        let json = serde_json::to_string(&entry).unwrap();
        for key in envelope_keys() {
            assert!(
                !json.contains(&format!("\"{key}\"")),
                "unset `{key}` must be skipped: {json}"
            );
        }
    }
}

#[test]
fn builders_stamp_the_envelope_and_round_trip() {
    let started_at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_712_345_600);
    let entry = ServiceEntry::new("maya", "127.0.0.1", 18812)
        .with_launch_id("launch-7f3c")
        .with_parent_pid(4242)
        .with_role(ServiceRole::Host)
        .with_started_at(started_at);

    let json = serde_json::to_string(&entry).unwrap();
    assert!(json.contains("\"launch_id\":\"launch-7f3c\""), "{json}");
    assert!(json.contains("\"parent_pid\":4242"), "{json}");
    assert!(json.contains("\"role\":\"host\""), "{json}");

    let parsed: ServiceEntry = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed.launch_id.as_deref(), Some("launch-7f3c"));
    assert_eq!(parsed.parent_pid, Some(4242));
    assert_eq!(parsed.role, Some(ServiceRole::Host));
    assert_eq!(parsed.started_at, Some(started_at));
    assert_eq!(system_time_to_unix_secs(started_at), Some(1_712_345_600));
}

#[test]
fn role_accepts_strings_and_serializes_as_plain_lowercase_strings() {
    for (role, wire) in [
        (ServiceRole::Host, "host"),
        (ServiceRole::Launcher, "launcher"),
        (ServiceRole::Sidecar, "sidecar"),
    ] {
        let entry = ServiceEntry::new("blender", "127.0.0.1", 18765).with_role(wire);
        assert_eq!(entry.role, Some(role.clone()));
        assert_eq!(entry.role.as_ref().map(ServiceRole::as_str), Some(wire));

        let json = serde_json::to_string(&entry).unwrap();
        assert!(json.contains(&format!("\"role\":\"{wire}\"")), "{json}");
    }
}

#[test]
fn unknown_role_survives_a_round_trip_verbatim() {
    // A newer producer publishing a role this build does not know must not be
    // rejected, and must not be rewritten to something lossy — only surrounding
    // whitespace is trimmed, the spelling is kept.
    let entry = ServiceEntry::new("blender", "127.0.0.1", 18765).with_role("Gateway-Sidecar");
    assert_eq!(
        entry.role,
        Some(ServiceRole::Custom("Gateway-Sidecar".to_string()))
    );

    let json = serde_json::to_string(&entry).unwrap();
    assert!(json.contains("\"role\":\"Gateway-Sidecar\""), "{json}");

    let parsed: ServiceEntry = serde_json::from_str(&json).unwrap();
    assert_eq!(
        parsed.role.as_ref().map(ServiceRole::as_str),
        Some("Gateway-Sidecar")
    );
    assert_eq!(parsed.role, entry.role);
}

#[test]
fn known_roles_match_case_insensitively() {
    // Matching is lenient; the stored wire value is the canonical one.
    for raw in ["Host", " HOST ", "host"] {
        let role = ServiceRole::from(raw);
        assert_eq!(role, ServiceRole::Host);
        assert_eq!(role.as_str(), "host");
    }
    assert_eq!(ServiceRole::from("  SiDeCaR"), ServiceRole::Sidecar);
    assert_eq!(ServiceRole::from("Launcher"), ServiceRole::Launcher);
}

#[test]
fn malformed_envelope_values_degrade_to_none_instead_of_failing_the_row() {
    // A row that fails to deserialize would quarantine the whole
    // `services.json`, dropping every registered instance. The envelope is
    // lineage metadata nobody routes on, so a bad value must not do that.
    for (key, bad) in [
        ("launch_id", serde_json::json!({"nested": true})),
        ("parent_pid", serde_json::json!(-1)),
        ("parent_pid", serde_json::json!("1234")),
        ("role", serde_json::json!(1)),
        ("started_at", serde_json::json!("not-a-timestamp")),
        // Values of the right type that still carry no lineage: a negative
        // timestamp would otherwise read as the epoch, and a blank label as
        // an identity every blank row shares.
        ("started_at", serde_json::json!(-100)),
        ("started_at", serde_json::json!(-0.5)),
        ("launch_id", serde_json::json!("")),
        ("launch_id", serde_json::json!("   ")),
        ("role", serde_json::json!("")),
        ("role", serde_json::json!("   ")),
    ] {
        let mut row = released_connector_row();
        row[key] = bad.clone();
        let entry = parse_row(row);
        let written = serde_json::to_value(&entry).unwrap();
        assert!(
            written.get(key).is_none(),
            "{key} = {bad} must not be written back: {written}"
        );
        assert_eq!(
            (
                entry.launch_id,
                entry.parent_pid,
                entry.role,
                entry.started_at
            ),
            (None, None, None, None),
            "{key} = {bad}"
        );
        assert_eq!(entry.dcc_type, "blender");
        assert_eq!(entry.pid, Some(4321));
    }
}

#[test]
fn labels_are_read_without_surrounding_whitespace() {
    let mut row = released_connector_row();
    row["launch_id"] = serde_json::json!("  launch-9  ");
    row["role"] = serde_json::json!(" Host ");
    let entry = parse_row(row);
    assert_eq!(entry.launch_id.as_deref(), Some("launch-9"));
    assert_eq!(entry.role, Some(ServiceRole::Host));
    let sibling = ServiceEntry::new("blender", "127.0.0.1", 18813).with_launch_id("launch-9");
    assert!(entry.same_launch(&sibling));
}

#[test]
fn started_at_accepts_float_and_struct_timestamp_shapes() {
    let mut row = legacy_bridge_row();
    row["started_at"] = serde_json::json!(1_712_345_678.5);
    let float_entry = parse_row(row);
    assert_eq!(
        float_entry.started_at.map(system_time_to_unix_secs),
        Some(Some(1_712_345_678))
    );

    let mut row = legacy_bridge_row();
    row["started_at"] =
        serde_json::json!({"secs_since_epoch": 1_712_345_600, "nanos_since_epoch": 0});
    let struct_entry = parse_row(row);
    assert_eq!(
        struct_entry.started_at.map(system_time_to_unix_secs),
        Some(Some(1_712_345_600))
    );
}

#[test]
fn same_launch_pairs_rows_from_one_process_tree() {
    // A launcher and the sidecar it spawned: different rows, one launch.
    let launcher = ServiceEntry::new("blender", "127.0.0.1", 18765)
        .with_launch_id("launch-abc")
        .with_role(ServiceRole::Launcher);
    let sidecar = ServiceEntry::new("blender", "127.0.0.1", 18766)
        .with_launch_id("launch-abc")
        .with_parent_pid(std::process::id())
        .with_role(ServiceRole::Sidecar);
    let other_launch = ServiceEntry::new("blender", "127.0.0.1", 18767)
        .with_launch_id("launch-def")
        .with_role(ServiceRole::Sidecar);
    let unknown = ServiceEntry::new("blender", "127.0.0.1", 18768);

    assert!(launcher.same_launch(&sidecar));
    assert!(sidecar.same_launch(&launcher));
    assert!(!launcher.same_launch(&other_launch));
    assert!(!launcher.same_launch(&unknown));
    assert!(!unknown.same_launch(&unknown));
}

#[test]
fn envelope_survives_a_file_registry_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let started_at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_712_345_600);
    let entry = ServiceEntry::new("houdini", "127.0.0.1", 18820)
        .with_launch_id("launch-registry")
        .with_parent_pid(777)
        .with_role("sidecar")
        .with_started_at(started_at);

    let key = entry.key();
    let writer = FileRegistry::new(dir.path()).unwrap();
    writer.register(entry).unwrap();

    let raw = std::fs::read_to_string(dir.path().join("services.json")).unwrap();
    let on_disk: serde_json::Value = serde_json::from_str(&raw).unwrap();
    let row = &on_disk[0];
    assert_eq!(row["launch_id"], serde_json::json!("launch-registry"));
    assert_eq!(row["parent_pid"], serde_json::json!(777));
    assert_eq!(row["role"], serde_json::json!("sidecar"));
    assert_eq!(
        row["started_at"]["secs_since_epoch"],
        serde_json::json!(1_712_345_600)
    );

    let read_back = FileRegistry::new(dir.path())
        .unwrap()
        .get(&key)
        .expect("entry must be readable");
    assert_eq!(read_back.launch_id.as_deref(), Some("launch-registry"));
    assert_eq!(read_back.parent_pid, Some(777));
    assert_eq!(read_back.role, Some(ServiceRole::Sidecar));
    assert_eq!(read_back.started_at, Some(started_at));
}

#[test]
fn released_connector_services_json_reads_without_the_envelope() {
    let dir = tempfile::tempdir().unwrap();
    // Hand-written file the way a released connector leaves it: a bare JSON
    // array, the shape the registry reads.
    std::fs::write(
        dir.path().join("services.json"),
        serde_json::to_string(&serde_json::json!([
            released_connector_row(),
            legacy_bridge_row()
        ]))
        .unwrap(),
    )
    .unwrap();

    let registry = FileRegistry::new(dir.path()).unwrap();
    let entries = registry.list_all();
    assert_eq!(entries.len(), 2);

    for entry in &entries {
        assert_eq!(entry.launch_id, None);
        assert_eq!(entry.parent_pid, None);
        assert_eq!(entry.role, None);
        assert_eq!(entry.started_at, None);
    }

    let key = ServiceKey {
        dcc_type: "blender".to_string(),
        instance_id: "00000000-0000-0000-0000-000000000001".parse().unwrap(),
    };
    let blender = registry.get(&key).expect("connector row must be readable");
    assert_eq!(blender.version.as_deref(), Some("5.0.1"));
    assert_eq!(
        blender
            .metadata
            .get("meshy_dcc_operation_id")
            .map(String::as_str),
        Some("00000000-0000-0000-0000-0000000000aa")
    );
}

#[test]
fn running_process_start_time_identifies_the_live_process() {
    let started =
        running_process_started_at(std::process::id()).expect("the test process is running");
    assert!(started > SystemTime::UNIX_EPOCH && started <= SystemTime::now());

    // A reaped child no longer has a start time: its pid is not running.
    let mut child = std::process::Command::new(if cfg!(windows) { "cmd" } else { "true" })
        .args(if cfg!(windows) {
            &["/c", "exit"][..]
        } else {
            &[][..]
        })
        .spawn()
        .unwrap();
    let pid = child.id();
    child.wait().unwrap();
    assert_eq!(running_process_started_at(pid), None);
}

#[test]
fn only_a_readable_start_time_of_a_live_process_identifies_it() {
    use sysinfo::ProcessStatus;
    let started = 1_712_345_600;
    assert_eq!(
        known_start_time(ProcessStatus::Run, started),
        Some(SystemTime::UNIX_EPOCH + Duration::from_secs(started))
    );
    // An exited process that was not reaped yet still has its pid.
    assert_eq!(known_start_time(ProcessStatus::Zombie, started), None);
    // A start time the OS would not report reads as 0; it identifies nothing.
    assert_eq!(known_start_time(ProcessStatus::Run, 0), None);
    assert_eq!(known_start_time(ProcessStatus::Sleep, 0), None);
}

/// macOS reports a start time of 0 for a process owned by another user, such
/// as launchd (pid 1, root).
#[test]
#[cfg(target_os = "macos")]
fn another_users_process_has_no_known_start_time() {
    assert_eq!(running_process_started_at(1), None);
}

#[test]
#[cfg(unix)]
fn an_unreaped_child_has_no_start_time() {
    let mut child = std::process::Command::new("true").spawn().unwrap();
    let pid = child.id();
    // Wait for the exit without reaping it, so the pid stays a zombie.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let state = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .unwrap();
        if String::from_utf8_lossy(&state.stdout)
            .trim()
            .starts_with('Z')
        {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "child never exited");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(running_process_started_at(pid), None);
    child.wait().unwrap();
}

#[test]
fn a_running_process_is_observed_with_its_executable_and_start_time() {
    let observed = observe_running_process(std::process::id(), "MESHY_DCC_TEST_UNSET").unwrap();
    assert_eq!(
        observed.started_at,
        running_process_started_at(std::process::id())
    );
    assert_eq!(
        observed.executable.unwrap().canonicalize().unwrap(),
        std::env::current_exe().unwrap().canonicalize().unwrap()
    );
    assert_eq!(observed.variable, ProcessVariable::Missing);
}

#[test]
fn an_environment_that_cannot_be_read_is_not_one_without_the_variable() {
    let environment = ["OTHER=1", "MARKER=a=b"].map(std::ffi::OsString::from);
    assert_eq!(
        process_variable(&environment, "MARKER"),
        ProcessVariable::Value("a=b".into())
    );
    assert_eq!(
        process_variable(&environment, "MARK"),
        ProcessVariable::Missing
    );
    assert_eq!(process_variable(&[], "MARKER"), ProcessVariable::Unreadable);
}
