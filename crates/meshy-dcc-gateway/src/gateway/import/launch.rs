//! Starting an installed host for an import, through the lifecycle crate.
//!
//! The launch logic is unchanged from earlier releases; tightening it is
//! separate work.

use std::path::{Path, PathBuf};
use std::time::Duration;

use meshy_dcc_lifecycle::application::instance_launch::plan::{StatePlan, state_plan};
use meshy_dcc_lifecycle::domain::start_instance::StartInstanceRequest;
use serde_json::Value;

use super::installed::{catalog_launch_template, launch_plan_file};

/// Start the installed host `dcc_type`: through its recorded launch plan when
/// one exists, otherwise through the bundled catalog's launch template.
pub(crate) async fn launch_host(
    registry_dir: &Path,
    dcc_type: &str,
) -> Result<Option<String>, (&'static str, String, bool)> {
    let transition = meshy_dcc_paths::transition_registry_dir(registry_dir);
    if let Some(launch_request) =
        recorded_launch_request(registry_dir, transition.as_deref(), dcc_type)
    {
        // Fast path when a launch plan file is already published (either by
        // `meshy-dcc install`, an older install in the transition registry,
        // or an isolated test fixture).
        launch_via_lifecycle_or_plan(launch_request).await
    } else {
        // Real-host path when `/tmp` registry launch plans were cleared or not yet
        // written: resolve the host binary via the bundled catalog & invoke
        // `meshy_dcc_lifecycle::application::instance_launch::start_instance`.
        launch_global_host_via_lifecycle(registry_dir, dcc_type).await
    }
}

fn recorded_launch_request(
    registry_dir: &Path,
    transition: Option<&Path>,
    dcc_type: &str,
) -> Option<StartInstanceRequest> {
    let launch_plan = match state_plan(registry_dir, transition, dcc_type)? {
        StatePlan::Own(path) => Some(path),
        // `start_instance` reads the transition registry's plan itself, through
        // checked handles, and reports one it cannot read; its path is not
        // handed on to be opened.
        StatePlan::Transition { .. } | StatePlan::TransitionUnreadable(_) => None,
    };
    Some(start_instance_request(registry_dir, dcc_type, launch_plan))
}

/// Launch via `meshy_dcc_lifecycle::application::instance_launch::start_instance`
/// when `plan_path` conforms to `LaunchPlanDocument`, falling back to `launch_from_plan`
/// only for lightweight test fixtures without `schema_version` in the registry
/// itself. A transition registry plan is always resolved by `start_instance`.
async fn launch_via_lifecycle_or_plan(
    request: StartInstanceRequest,
) -> Result<Option<String>, (&'static str, String, bool)> {
    let Some(plan_path) = request.launch_plan.as_deref() else {
        return run_lifecycle_start_instance(request).await;
    };
    let has_schema_version = std::fs::read_to_string(plan_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|doc| doc.get("schema_version").and_then(Value::as_u64))
        .is_some();

    if !has_schema_version {
        launch_from_plan(plan_path).map_err(|err| ("launch_failed", err, false))?;
        return Ok(None);
    }

    run_lifecycle_start_instance(request).await
}

/// Discover the installed host binary from the bundled catalog's `dcc_paths`,
/// write a canonical `LaunchPlanDocument`, and invoke Core's `start_instance`.
async fn launch_global_host_via_lifecycle(
    registry_dir: &std::path::Path,
    dcc_type: &str,
) -> Result<Option<String>, (&'static str, String, bool)> {
    let Some(argv) = catalog_launch_template(dcc_type) else {
        return Err((
            "launch_failed",
            format!("no auto-launch template is declared in the catalog for '{dcc_type}'"),
            false,
        ));
    };

    let target_key =
        meshy_dcc_lifecycle::application::instance_launch::plan::normalized_dcc_key(dcc_type);
    let observed = tokio::task::spawn_blocking(move || {
        meshy_dcc_lifecycle::application::install::InstallService::bundled().observe_software(None)
    })
    .await
    .map_err(|err| {
        (
            "launch_failed",
            format!("host detection task failed: {err}"),
            false,
        )
    })?
    .map_err(|err| {
        (
            "launch_failed",
            format!("host detection failed: {err}"),
            false,
        )
    })?;

    let executable = observed
        .get("software")
        .and_then(Value::as_array)
        .and_then(|rows| {
            rows.iter().find(|row| {
                row.get("dcc_type")
                    .and_then(Value::as_str)
                    .is_some_and(|d| {
                        meshy_dcc_lifecycle::application::instance_launch::plan::normalized_dcc_key(
                            d,
                        ) == target_key
                    })
            })
        })
        .and_then(|row| row.get("candidates").and_then(Value::as_array))
        .and_then(|cands| {
            cands.iter().find_map(|cand| {
                let p = cand.get("path").and_then(Value::as_str)?;
                let path = std::path::PathBuf::from(p);
                path.is_file().then_some(path)
            })
        })
        .ok_or_else(|| {
            (
                "launch_failed",
                format!(
                    "could not locate an installed executable for '{dcc_type}'; open {dcc_type} manually and retry"
                ),
                false,
            )
        })?;

    let plan_path = launch_plan_file(registry_dir, dcc_type);
    if let Some(parent) = plan_path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| {
            (
                "launch_failed",
                format!("failed to create launch-plans directory: {err}"),
                false,
            )
        })?;
    }
    let document = serde_json::json!({
        "schema_version": meshy_dcc_lifecycle::domain::start_instance::LAUNCH_PLAN_SCHEMA_VERSION,
        "dcc_type": dcc_type,
        "executable": executable,
        "argv": argv,
        "project_markers": [],
    });
    let payload = serde_json::to_string_pretty(&document).map_err(|err| {
        (
            "launch_failed",
            format!("failed to serialize launch plan: {err}"),
            false,
        )
    })?;
    std::fs::write(&plan_path, payload).map_err(|err| {
        (
            "launch_failed",
            format!("failed to write launch plan: {err}"),
            false,
        )
    })?;

    run_lifecycle_start_instance(start_instance_request(
        registry_dir,
        dcc_type,
        Some(plan_path),
    ))
    .await
}

fn start_instance_request(
    registry_dir: &Path,
    dcc_type: &str,
    launch_plan: Option<PathBuf>,
) -> StartInstanceRequest {
    StartInstanceRequest {
        dcc_type: dcc_type.to_string(),
        // Directory name kept from earlier releases: it identifies the
        // lifecycle project of hosts those releases started.
        project: registry_dir.join("webapp-auto-launch"),
        launch_plan,
        version: None,
        wait_ready: true,
        timeout: Duration::from_secs(90),
        interval: Duration::from_millis(500),
        required: Vec::new(),
        authorized: true,
        dry_run: false,
        registry_dir: registry_dir.to_path_buf(),
        instance_id: None,
        invocation: Default::default(),
    }
}

async fn run_lifecycle_start_instance(
    request: StartInstanceRequest,
) -> Result<Option<String>, (&'static str, String, bool)> {
    std::fs::create_dir_all(&request.project).map_err(|err| {
        (
            "launch_failed",
            format!("failed to prepare auto-launch workspace directory: {err}"),
            false,
        )
    })?;
    let report = meshy_dcc_lifecycle::application::instance_launch::start_instance(request)
        .await
        .map_err(|err| {
            (
                "launch_failed",
                format!("host auto-launch failed: {err}"),
                false,
            )
        })?;

    if report.get("ok").and_then(Value::as_bool) == Some(true) {
        let instance_id = report
            .pointer("/instance/instance_id")
            .or_else(|| report.get("instance_id"))
            .and_then(Value::as_str)
            .map(str::to_string);
        return Ok(instance_id);
    }

    let blocking = report
        .get("blocking_state")
        .and_then(Value::as_str)
        .unwrap_or("launch_failed");
    let message = report
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("failed to launch host")
        .to_string();
    if blocking == "timeout" {
        Err(("launch_timeout", message, true))
    } else {
        Err(("launch_failed", message, false))
    }
}

fn launch_from_plan(plan_path: &std::path::Path) -> Result<(), String> {
    let raw = std::fs::read_to_string(plan_path)
        .map_err(|_| "no published launch plan found for this host".to_string())?;
    let doc: Value =
        serde_json::from_str(&raw).map_err(|err| format!("malformed launch plan: {err}"))?;
    let executable = doc
        .get("executable")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "launch plan missing executable".to_string())?;
    let argv: Vec<String> = doc
        .get("argv")
        .and_then(Value::as_array)
        .ok_or_else(|| "launch plan missing argv".to_string())?
        .iter()
        .filter_map(Value::as_str)
        .map(|token| token.replace("{executable}", executable))
        .collect();
    if argv.is_empty() {
        return Err("launch plan argv is empty".to_string());
    }
    if !std::path::Path::new(executable).exists() {
        return Err("recorded host executable is missing".to_string());
    }
    let mut cmd = std::process::Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    cmd.spawn()
        .map_err(|err| format!("failed to launch host process: {err}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::installed::launch_plan_file;
    use super::recorded_launch_request;

    #[test]
    fn auto_launch_request_uses_the_plan_from_the_transition_registry() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("registry");
        let transition = dir.path().join("legacy");
        let legacy_plan = launch_plan_file(&transition, "blender");
        std::fs::create_dir_all(legacy_plan.parent().unwrap()).unwrap();
        std::fs::write(&legacy_plan, "{}").unwrap();

        let request = recorded_launch_request(&primary, Some(&transition), "blender")
            .expect("a plan in the transition registry must take the fast path");
        assert_eq!(request.launch_plan, None);
        assert_eq!(request.registry_dir, primary);
        assert!(!primary.exists());

        let own_plan = launch_plan_file(&primary, "blender");
        std::fs::create_dir_all(own_plan.parent().unwrap()).unwrap();
        std::fs::write(&own_plan, "{}").unwrap();
        let request = recorded_launch_request(&primary, Some(&transition), "blender").unwrap();
        assert_eq!(request.launch_plan, Some(own_plan));
    }

    /// A transition registry plan that passes the checks but cannot be read
    /// still takes the fast path, where the launch reports it, instead of the
    /// catalog path writing a plan to the registry that would shadow it.
    #[test]
    fn an_unreadable_transition_plan_is_not_replaced_by_a_catalog_plan() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("registry");
        let transition = dir.path().join("legacy");
        let legacy_plan = launch_plan_file(&transition, "blender");
        std::fs::create_dir_all(legacy_plan.parent().unwrap()).unwrap();
        std::fs::write(&legacy_plan, b"{\"dcc_type\": \"\xff\"}").unwrap();

        assert!(
            recorded_launch_request(&primary, Some(&transition), "blender").is_some(),
            "an unreadable plan must not look missing"
        );
        assert!(!primary.exists());
    }

    /// The auto-launch request does not name the transition registry's plan
    /// for the launch to open again: a plan swapped for an untrusted one after
    /// the request was made is not what the launch resolves.
    #[cfg(unix)]
    #[test]
    fn auto_launch_does_not_reopen_a_swapped_transition_plan() {
        use meshy_dcc_lifecycle::application::instance_launch::plan::{PlanResolution, resolve};
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("registry");
        let transition = dir.path().join("legacy");
        let plan = |executable: &std::path::Path| {
            std::fs::write(executable, b"x").unwrap();
            serde_json::json!({
                "schema_version": 1,
                "dcc_type": "blender",
                "executable": executable.display().to_string(),
                "argv": ["{executable}"],
            })
            .to_string()
        };
        let legacy_plan = launch_plan_file(&transition, "blender");
        std::fs::create_dir_all(legacy_plan.parent().unwrap()).unwrap();
        std::fs::write(&legacy_plan, plan(&dir.path().join("Blender"))).unwrap();
        let open = dir.path().join("open");
        std::fs::create_dir_all(&open).unwrap();
        std::fs::write(open.join("blender.json"), plan(&dir.path().join("Other"))).unwrap();
        std::fs::set_permissions(&open, std::os::unix::fs::PermissionsExt::from_mode(0o777))
            .unwrap();

        let request = recorded_launch_request(&primary, Some(&transition), "blender")
            .expect("a plan in the transition registry must take the fast path");
        let plans = legacy_plan.parent().unwrap();
        std::fs::rename(plans, dir.path().join("moved")).unwrap();
        std::os::unix::fs::symlink(&open, plans).unwrap();

        std::fs::create_dir_all(&request.project).unwrap();
        if let PlanResolution::Resolved(plan) = resolve(&request, &request.project) {
            assert_eq!(
                plan.executable.file_name().unwrap(),
                "Blender",
                "the swapped plan was launched"
            );
        }
    }
}
