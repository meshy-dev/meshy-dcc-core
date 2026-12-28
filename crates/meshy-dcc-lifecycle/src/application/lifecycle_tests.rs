use super::*;
use meshy_dcc_transport::discovery::file_registry::FileRegistry;
use meshy_dcc_transport::discovery::types::{DispatchStatus, ServiceEntry};

fn caller(owner: &str) -> CallerContext {
    CallerContext {
        owner: owner.into(),
        agent_context: json!({"agent_name":"fixture-client","session_id":owner,"turn_id":"run-1","metadata":{"release":"fixture"}}),
    }
}

fn request(action: &str, project: &Path, request_id: &str) -> LifecycleRequest {
    serde_json::from_value(
        json!({"action":action,"dcc_type":"fixture","project":project,
        "request_id":request_id,"timeout_ms":500}),
    )
    .unwrap()
}

/// A start that claims a launch's late registration and the launch's own
/// caller recording its outcome write the same record at the same time.
/// Neither change may be lost.
#[test]
fn a_late_claim_and_the_launch_outcome_both_survive_concurrent_writes() {
    use std::sync::{Arc, Barrier};
    let temp = tempfile::tempdir().unwrap();
    let registry = temp.path().join("registry");
    let project = temp.path().join("project");
    std::fs::create_dir(&project).unwrap();
    let store = LifecycleStore::new(&registry);
    let entry = ServiceEntry::new("fixture", "127.0.0.1", 18080);
    for round in 0..40 {
        let id = uuid::Uuid::new_v4().to_string();
        let mut launch =
            LifecycleOperation::new(&id, "fixture", &project, Path::new("/bin/sh"), None);
        launch.launched = true;
        launch.owned = true;
        launch.pid = entry.pid;
        launch.management = Some(ManagedOperation {
            request_id: format!("launch-{round}"),
            action: "start".into(),
            owner: "owner".into(),
            payload_digest: "fixture".into(),
            state: "running".into(),
            controller_pid: std::process::id(),
            agent_context: json!({}),
            result: None,
            error: None,
        });
        store.save(&launch).unwrap();

        let start = Arc::new(Barrier::new(2));
        let claim = {
            let (start, registry, id, entry) =
                (start.clone(), registry.clone(), id.clone(), entry.clone());
            std::thread::spawn(move || {
                start.wait();
                instance_launch::claim_late_registration(
                    &LifecycleStore::new(&registry),
                    &id,
                    &entry,
                )
                .unwrap();
            })
        };
        let outcome = {
            let (start, registry, id) = (start.clone(), registry.clone(), id.clone());
            std::thread::spawn(move || {
                start.wait();
                update(&registry, &id, "failed", Some(json!({"ok": false})), None).unwrap();
            })
        };
        claim.join().unwrap();
        outcome.join().unwrap();

        let stored = store.load(&id).unwrap().unwrap();
        assert_eq!(
            stored.instance_id,
            Some(entry.instance_id.to_string()),
            "round {round}: the claim was lost"
        );
        assert_eq!(
            stored.management.unwrap().state,
            "failed",
            "round {round}: the launch outcome was lost"
        );
    }
}

/// An agent launch records its outcome after it released the project, when
/// a newer launch may own the project already.
#[test]
fn a_launch_outcome_does_not_take_the_project_back_from_a_newer_launch() {
    let temp = tempfile::tempdir().unwrap();
    let registry = temp.path().join("registry");
    let project = temp.path().join("project");
    std::fs::create_dir(&project).unwrap();
    let store = LifecycleStore::new(&registry);
    let launch = |id: &str| {
        let mut operation =
            LifecycleOperation::new(id, "fixture", &project, Path::new("/bin/sh"), None);
        operation.launched = true;
        operation.owned = true;
        operation.management = Some(ManagedOperation {
            request_id: id.into(),
            action: "start".into(),
            owner: "owner".into(),
            payload_digest: "fixture".into(),
            state: "running".into(),
            controller_pid: std::process::id(),
            agent_context: json!({}),
            result: None,
            error: None,
        });
        store.save(&operation).unwrap();
    };
    let (older, newer) = (
        uuid::Uuid::new_v4().to_string(),
        uuid::Uuid::new_v4().to_string(),
    );
    launch(&older);
    launch(&newer);

    update(
        &registry,
        &older,
        "failed",
        Some(json!({"ok": false})),
        None,
    )
    .unwrap();

    assert_eq!(
        store
            .load(&older)
            .unwrap()
            .unwrap()
            .management
            .unwrap()
            .state,
        "failed"
    );
    assert_eq!(
        store
            .find_owned("fixture", &project)
            .unwrap()
            .unwrap()
            .operation_id,
        newer
    );
}

#[tokio::test]
async fn admission_is_durable_idempotent_scoped_and_reconciles_without_dispatch_replay() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("native project");
    std::fs::create_dir(&project).unwrap();
    let registry = temp.path().join("registry");
    let request = request("start", &project, "stable-1");
    // No launch plan: the worker must fail before process creation, while
    // still retaining the original accepted handle across reconnect/retry.
    let accepted = submit(&registry, request.clone(), caller("session-a")).unwrap();
    assert_eq!(accepted["state"], "accepted");
    assert_eq!(accepted["agent_context"]["turn_id"], "run-1");
    let store = LifecycleStore::new(&registry);
    assert!(
        store
            .load(accepted["operation_id"].as_str().unwrap())
            .unwrap()
            .is_some()
    );
    assert!(store.find_owned("fixture", &project).unwrap().is_none());
    let duplicate = submit(&registry, request.clone(), caller("session-a")).unwrap();
    assert_eq!(duplicate["operation_id"], accepted["operation_id"]);
    let done = wait_operation(
        &registry,
        &request,
        &caller("session-a"),
        Duration::from_secs(2),
    )
    .await
    .unwrap();
    assert_eq!(done["state"], "failed");
    assert_eq!(done["result"]["blocking_state"], "launch_plan_missing");
    let retried = submit(&registry, request.clone(), caller("session-a")).unwrap();
    assert_eq!(retried, done);
    let mut changed = request.clone();
    changed.timeout_ms = Some(600);
    let error = submit(&registry, changed, caller("session-a")).unwrap_err();
    assert!(
        error.to_string().contains("different arguments"),
        "{error:#}"
    );
    let mut query = request.clone();
    query.operation_id = accepted["operation_id"].as_str().map(str::to_owned);
    assert!(query_operation(&registry, &query, &caller("session-b")).is_err());
    let second = submit(&registry, request, caller("session-b")).unwrap();
    assert_ne!(second["operation_id"], accepted["operation_id"]);
}

#[tokio::test]
async fn expired_admission_and_model_discard_do_not_create_operation_records() {
    let temp = tempfile::tempdir().unwrap();
    let registry = temp.path().join("registry");
    let req = request("start", temp.path(), "expired");
    assert!(submit_before(&registry, req, caller("a"), Some(std::time::Instant::now())).is_err());
    assert!(list_operations(&registry).unwrap().is_empty());
    let mut selected = request("start", temp.path(), "ignored-selector");
    selected.dcc_path = Some(temp.path().join("chosen-host"));
    assert!(
        submit(&registry, selected, caller("a"))
            .unwrap_err()
            .to_string()
            .contains("configure_project")
    );
    assert!(list_operations(&registry).unwrap().is_empty());
    let mut req = request("stop", temp.path(), "discard");
    req.discard_unsaved = true;
    assert!(
        submit(&registry, req, caller("a"))
            .unwrap_err()
            .to_string()
            .contains("explicit operator")
    );
    assert!(list_operations(&registry).unwrap().is_empty());
}

#[tokio::test]
async fn a_refused_project_path_is_not_admitted_and_frees_its_request_id() {
    let temp = tempfile::tempdir().unwrap();
    let registry = temp.path().join("registry");
    let file = temp.path().join("scene.blend");
    std::fs::write(&file, b"scene").unwrap();
    for action in ["start", "configure_project"] {
        for (project, reason, expected) in [
            (
                temp.path().join("missing"),
                "project_not_found",
                "existing_directory",
            ),
            (file.clone(), "project_not_directory", "existing_directory"),
            (
                PathBuf::from("relative"),
                "project_not_absolute",
                "absolute_path",
            ),
        ] {
            let error =
                submit(&registry, request(action, &project, "same-id"), caller("a")).unwrap_err();
            let refusal = error.downcast_ref::<ProjectPathError>().unwrap();
            assert_eq!(refusal.reason(), reason);
            assert_eq!(
                refusal.input(),
                json!({"field":"project","expected":expected})
            );
            assert!(list_operations(&registry).unwrap().is_empty());
        }
    }
    let corrected = submit(
        &registry,
        request("start", temp.path(), "same-id"),
        caller("a"),
    )
    .unwrap();
    assert_eq!(corrected["state"], "accepted");
}

#[tokio::test]
async fn admission_contention_cannot_outlive_the_callers_budget_and_dispatch_later() {
    let temp = tempfile::tempdir().unwrap();
    let registry = temp.path().join("registry");
    let dir = LifecycleStore::new(&registry).dir().to_path_buf();
    std::fs::create_dir_all(&dir).unwrap();
    let held = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(".admission.lock"))
        .unwrap();
    held.lock().unwrap();
    let result = submit_before(
        &registry,
        request("start", temp.path(), "contended"),
        caller("a"),
        Some(std::time::Instant::now() + Duration::from_millis(5)),
    );
    assert!(result.is_err());
    drop(held);
    assert!(list_operations(&registry).unwrap().is_empty());
}

#[tokio::test]
async fn legacy_unrelated_backend_does_not_poison_scoped_idle_but_relevant_unknown_does() {
    let temp = tempfile::tempdir().unwrap();
    let registry = FileRegistry::new(temp.path()).unwrap();
    let mut entry = ServiceEntry::new("fixture", "127.0.0.1", 9);
    entry.pid = Some(std::process::id());
    entry
        .metadata
        .insert("dispatch_status".into(), DispatchStatus::Ready.to_string());
    registry.register(entry.clone()).unwrap();
    let scope = meshy_dcc_models::CallerFilter {
        agent_name: Some("fixture-client".into()),
        ..Default::default()
    };
    let unrelated = active_work_scoped(temp.path(), Some(0), &scope, &[], &[]).await;
    assert_eq!(unrelated["state"], "idle");
    assert_eq!(
        unrelated["unobserved_instances"].as_array().unwrap().len(),
        1
    );
    let relevant = active_work_scoped(
        temp.path(),
        Some(0),
        &scope,
        &[super::super::local_instance::mcp_url(&entry)],
        &[],
    )
    .await;
    assert_eq!(relevant["state"], "unknown");
    let disconnected = active_work_scoped(temp.path(), None, &scope, &[], &[]).await;
    assert_eq!(disconnected["state"], "unknown");
}

#[cfg(unix)]
#[tokio::test]
async fn reuse_cannot_adopt_another_callers_owned_process_and_projects_stay_exact() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("project");
    std::fs::create_dir_all(project.join(".meshy-dcc")).unwrap();
    std::fs::write(
        project.join(".meshy-dcc/launch-plan.json"),
        json!({"schema_version":1,"dcc_type":"fixture",
        "executable":"/bin/sh","argv":["{executable}","-c","exit 0"],"project_markers":[]})
        .to_string(),
    )
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let router = axum::Router::new().route(
        "/v1/readyz",
        axum::routing::get(|| async {
            axum::Json(json!({"process":true,"dcc":true,"skill_catalog":true,"dispatcher":true}))
        }),
    );
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    let registry_path = temp.path().join("registry");
    let registry = FileRegistry::new(&registry_path).unwrap();
    let mut entry = ServiceEntry::new("fixture", "127.0.0.1", port);
    entry.pid = Some(std::process::id());
    entry
        .metadata
        .insert("project".into(), project.to_string_lossy().into_owned());
    entry
        .metadata
        .insert("dispatch_status".into(), DispatchStatus::Ready.to_string());
    registry.register(entry.clone()).unwrap();
    let mut original = LifecycleOperation::new(
        uuid::Uuid::new_v4().to_string(),
        "fixture",
        &project,
        Path::new("/bin/sh"),
        None,
    );
    original.launched = true;
    original.owned = true;
    original.pid = entry.pid;
    original.instance_id = Some(entry.instance_id.to_string());
    original.management = Some(ManagedOperation {
        request_id: "original".into(),
        action: "start".into(),
        owner: "owner-a".into(),
        payload_digest: "fixture".into(),
        state: "completed".into(),
        controller_pid: std::process::id(),
        agent_context: caller("owner-a").agent_context,
        result: Some(json!({"ok":true})),
        error: None,
    });
    LifecycleStore::new(&registry_path).save(&original).unwrap();
    let req = request("start", &project, "reuse");
    submit(&registry_path, req.clone(), caller("owner-b")).unwrap();
    let done = wait_operation(
        &registry_path,
        &req,
        &caller("owner-b"),
        Duration::from_secs(2),
    )
    .await
    .unwrap();
    assert_eq!(done["state"], "completed");
    assert_eq!(done["result"]["reused"], true);
    assert_eq!(done["result"]["owned"], false);
    assert_eq!(done["result"]["launched"], false);
    let associations = instance_associations(&registry_path, &entry);
    assert!(
        associations
            .iter()
            .any(|a| a["agent_context"]["session_id"] == "owner-b")
    );
    assert_eq!(
        LifecycleStore::new(&registry_path)
            .find_owned("fixture", &project)
            .unwrap()
            .unwrap()
            .operation_id,
        original.operation_id
    );
    let mut stop = request("stop", &project, "stop-foreign");
    stop.operation_id = done["operation_id"].as_str().map(str::to_owned);
    assert!(submit(&registry_path, stop, caller("owner-b")).is_err());
    server.abort();
}

#[tokio::test]
async fn safe_stop_reconciles_one_callback_and_refuses_changed_launch_identity() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("project");
    std::fs::create_dir(&project).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let count = Arc::new(AtomicUsize::new(0));
    let seen = count.clone();
    let router = axum::Router::new().route(
        "/stop",
        axum::routing::post(move |axum::Json(value): axum::Json<Value>| {
            let seen = seen.clone();
            async move {
                assert_eq!(value["discard_unsaved"], false);
                seen.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(250)).await;
                axum::Json(json!({"ok":true}))
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let registry_path = temp.path().join("registry");
    let registry = FileRegistry::new(&registry_path).unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    let mut entry = ServiceEntry::new("fixture", "127.0.0.1", port);
    entry.pid = Some(std::process::id());
    entry
        .metadata
        .insert("project".into(), project.display().to_string());
    entry
        .metadata
        .insert("meshy_dcc_operation_id".into(), id.clone());
    entry.metadata.insert(
        "safe_stop_url".into(),
        format!("http://127.0.0.1:{port}/stop"),
    );
    entry
        .metadata
        .insert("dispatch_status".into(), DispatchStatus::Ready.to_string());
    registry.register(entry.clone()).unwrap();
    let mut original =
        LifecycleOperation::new(&id, "fixture", &project, Path::new("fixture"), None);
    original.launched = true;
    original.owned = true;
    original.pid = entry.pid;
    original.instance_id = Some(entry.instance_id.to_string());
    original.management = Some(ManagedOperation {
        request_id: "launch".into(),
        action: "start".into(),
        owner: "owner".into(),
        payload_digest: "fixture".into(),
        state: "completed".into(),
        controller_pid: std::process::id(),
        agent_context: caller("owner").agent_context,
        result: Some(json!({"ok":true})),
        error: None,
    });
    let store = LifecycleStore::new(&registry_path);
    store.save(&original).unwrap();
    let mut stop = request("stop", &project, "stable-stop");
    stop.timeout_ms = Some(100);
    stop.operation_id = Some(id.clone());
    stop.instance_id = Some(entry.instance_id.to_string());
    let accepted = submit(&registry_path, stop.clone(), caller("owner")).unwrap();
    let mut query = stop.clone();
    query.operation_id = accepted["operation_id"].as_str().map(str::to_owned);
    let uncertain = wait_operation(
        &registry_path,
        &query,
        &caller("owner"),
        Duration::from_secs(2),
    )
    .await
    .unwrap();
    assert_eq!(uncertain["state"], "outcome_unknown");
    assert_eq!(
        submit(&registry_path, stop.clone(), caller("owner")).unwrap()["operation_id"],
        accepted["operation_id"]
    );
    let done = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let value = query_operation(&registry_path, &query, &caller("owner")).unwrap();
            if value["state"] == "completed" {
                break value;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(done["state"], "completed");
    assert_eq!(done["result"]["stop_scope"], "owned_operation");
    assert_eq!(
        submit(&registry_path, stop.clone(), caller("owner")).unwrap()["operation_id"],
        accepted["operation_id"]
    );
    assert_eq!(count.load(Ordering::SeqCst), 1);
    assert!(store.is_stopping(&entry.instance_id));
    assert_eq!(
        store
            .find_owned("fixture", &project)
            .unwrap()
            .unwrap()
            .operation_id,
        id
    );
    original.pid = Some(std::process::id() + 1);
    store.save(&original).unwrap();
    stop.request_id = Some("refuse-changed-pid".into());
    assert!(submit(&registry_path, stop, caller("owner")).is_err());
    assert_eq!(count.load(Ordering::SeqCst), 1);
    server.abort();
}

/// A start whose host never registers ends as `failed` while the host still
/// runs. Its caller reads the live state from the same operation; closing the
/// host stays an operator decision outside MCP.
#[tokio::test]
async fn a_failed_start_reports_how_to_recover_its_running_host() {
    let temp = tempfile::tempdir().unwrap();
    let registry = temp.path().join("registry");
    let project = temp.path().join("project");
    std::fs::create_dir(&project).unwrap();
    let plans = registry.join(crate::domain::start_instance::LAUNCH_PLAN_DIR_NAME);
    std::fs::create_dir_all(&plans).unwrap();
    let plan = json!({
        "schema_version": 1,
        "dcc_type": "fixture",
        "executable": std::env::current_exe().unwrap(),
        "argv": [
            "{executable}",
            "--exact",
            "application::instance_launch::recovery::tests::fake_host_that_never_registers",
        ],
    });
    std::fs::write(plans.join("fixture.json"), plan.to_string()).unwrap();

    let start = request("start", &project, "launch");
    submit(&registry, start.clone(), caller("owner")).unwrap();
    // The operation deadline can report an unknown outcome just before the
    // start itself ends.
    let failed = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let value = query_operation(&registry, &start, &caller("owner")).unwrap();
            if value["state"] == "failed" {
                break value;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let id = failed["operation_id"].as_str().unwrap().to_owned();

    let mut stop = request("stop", &project, "close");
    stop.operation_id = Some(id.clone());
    let refused = submit(&registry, stop.clone(), caller("owner"))
        .unwrap_err()
        .to_string();
    stop.request_id = Some("close-discarding".into());
    stop.discard_unsaved = true;
    let consent = submit(&registry, stop, caller("owner")).is_err();
    let foreign = query_operation(&registry, &start, &caller("someone-else")).is_err();
    let still_waiting = query_operation(&registry, &start, &caller("owner")).unwrap();
    assert_eq!(failed["recovery"]["can_close"], false);
    assert!(!failed["recovery"].to_string().contains("discard"));
    let rows = FileRegistry::new(&registry).unwrap();
    let mut late = ServiceEntry::new("fixture", "127.0.0.1", 18080);
    late.host_pid = failed["recovery"]["pid"].as_u64().map(|pid| pid as u32);
    late.metadata
        .insert("meshy_dcc_operation_id".into(), id.clone());
    late.metadata
        .insert("meshy_dcc_project".into(), project.display().to_string());
    rows.register(late.clone()).unwrap();
    let live = query_operation(&registry, &start, &caller("owner")).unwrap();
    assert_eq!(live["recovery"]["state"], "registered");
    assert_eq!(
        live["recovery"]["instance_id"],
        late.instance_id.to_string()
    );
    assert_eq!(live["result"], failed["result"]);

    // Reuse can bind the instance even if the original controller exited
    // before saving a result. The owner still needs a live observation.
    let store = LifecycleStore::new(&registry);
    let original = store.load(&id).unwrap().unwrap();
    let mut interrupted = original.clone();
    interrupted.blocking_state = None;
    let managed = interrupted.management.as_mut().unwrap();
    managed.state = "running".into();
    managed.controller_pid = i32::MAX as u32;
    managed.result = None;
    store.save(&interrupted).unwrap();
    instance_launch::claim_late_registration(&store, &id, &late).unwrap();
    let recovered = query_operation(&registry, &start, &caller("owner")).unwrap();
    assert_eq!(recovered["state"], "outcome_unknown");
    assert!(recovered.get("result").is_none());
    assert_eq!(recovered["recovery"], live["recovery"]);

    store.save(&original).unwrap();
    std::fs::write(project.join("finish"), b"").unwrap();
    let after = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let value = query_operation(&registry, &start, &caller("owner")).unwrap();
            if value["recovery"]["state"] == "exited" {
                break value;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        failed["recovery"]["state"], "awaiting_registration",
        "{failed}"
    );
    assert_eq!(failed["recovery"]["operation_id"], id);
    assert!(refused.contains("Nothing was stopped"), "{refused}");
    assert!(consent, "MCP must not accept consent to lose work");
    assert!(foreign, "another caller must not see this launch");
    assert_eq!(still_waiting["recovery"]["state"], "awaiting_registration");
    assert_eq!(
        after["result"]["recovery"]["state"],
        "awaiting_registration"
    );
    assert_eq!(after["recovery"]["state"], "exited", "{after}");
}
