//! Launch-plan resolution for `meshy-dcc start-instance`.
//!
//! Core consumes adapter-authored launch plans and never synthesizes a
//! DCC-specific command line. Resolution is deterministic and most specific
//! source wins: explicit `--launch-plan` → project receipt → core state registry.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::domain::start_instance::{
    LAUNCH_PLAN_DIR_NAME, LaunchPlan, LaunchPlanDocument, LaunchPlanError, LaunchPlanSource,
    PROJECT_LAUNCH_PLAN_RELATIVE_PATH, StartInstanceRequest,
};

/// Outcome of resolving a launch plan for one DCC type + project.
#[derive(Debug)]
pub enum PlanResolution {
    Resolved(LaunchPlan),
    /// No candidate plan exists. Callers report
    /// `BlockingState::LaunchPlanMissing`.
    Missing,
    /// A candidate exists but is unreadable, malformed, or unsafe.
    Invalid {
        plan_path: Option<PathBuf>,
        error: LaunchPlanError,
    },
}

/// Resolve the launch plan for `request`, bound to the canonical `project`.
///
/// `start-instance` never downloads or installs anything, so a missing plan is a
/// terminal condition rather than a trigger for remediation.
pub fn resolve(request: &StartInstanceRequest, project: &Path) -> PlanResolution {
    if let Some(path) = request.launch_plan.as_deref() {
        return resolve_document_at(
            path,
            project,
            &request.dcc_type,
            request.version.as_deref(),
            LaunchPlanSource::Explicit,
        );
    }

    let receipt = project.join(PROJECT_LAUNCH_PLAN_RELATIVE_PATH);
    if receipt.is_file() {
        return resolve_document_at(
            &receipt,
            project,
            &request.dcc_type,
            request.version.as_deref(),
            LaunchPlanSource::ProjectReceipt,
        );
    }

    let transition = meshy_dcc_paths::transition_registry_dir(&request.registry_dir);
    match state_plan_path(
        &request.registry_dir,
        transition.as_deref(),
        &request.dcc_type,
    ) {
        Some(state_plan) => resolve_document_at(
            &state_plan,
            project,
            &request.dcc_type,
            request.version.as_deref(),
            LaunchPlanSource::StateRegistry,
        ),
        None => PlanResolution::Missing,
    }
}

/// The registry's recorded plan for `dcc_type`, else the one an older install
/// recorded in the `transition` registry (read only). A plan there is used
/// only while it belongs to this user
/// ([`meshy_dcc_paths::transition_path_trusted`]): it names the executable
/// `start-instance` runs.
pub fn state_plan_path(
    registry_dir: &Path,
    transition: Option<&Path>,
    dcc_type: &str,
) -> Option<PathBuf> {
    let file = format!("{}.json", normalized_dcc_key(dcc_type));
    let path = |dir: &Path| dir.join(LAUNCH_PLAN_DIR_NAME).join(&file);
    let own = path(registry_dir);
    if own.is_file() {
        return Some(own);
    }
    let transition = transition?;
    let plan = path(transition);
    if !plan.is_file() {
        return None;
    }
    if !meshy_dcc_paths::transition_path_trusted(transition, &plan) {
        tracing::warn!(
            "ignoring launch plan {} of the previous registry: it is not private to this user",
            plan.display()
        );
        return None;
    }
    Some(plan)
}

/// True when a validated launch plan exists for `dcc_type` + `project`.
///
/// Used by discovery so the zero-instance next action can be `start_instance`
/// instead of a blind install. Never launches anything.
pub fn resolvable(dcc_type: &str, project: &Path, registry_dir: &Path) -> bool {
    let request = StartInstanceRequest {
        dcc_type: dcc_type.to_string(),
        project: project.to_path_buf(),
        launch_plan: None,
        version: None,
        wait_ready: false,
        timeout: Duration::from_secs(0),
        interval: Duration::from_secs(1),
        required: Vec::new(),
        authorized: false,
        dry_run: true,
        registry_dir: registry_dir.to_path_buf(),
        instance_id: None,
        invocation: Default::default(),
    };
    matches!(resolve(&request, project), PlanResolution::Resolved(_))
}

/// Paths a caller can inspect when no plan resolved, for diagnostics only.
pub fn candidate_paths(request: &StartInstanceRequest, project: &Path) -> Vec<PathBuf> {
    vec![
        project.join(PROJECT_LAUNCH_PLAN_RELATIVE_PATH),
        request
            .registry_dir
            .join(LAUNCH_PLAN_DIR_NAME)
            .join(format!("{}.json", normalized_dcc_key(&request.dcc_type))),
    ]
}

fn resolve_document_at(
    path: &Path,
    project: &Path,
    dcc_type: &str,
    version: Option<&str>,
    source: LaunchPlanSource,
) -> PlanResolution {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(_) => {
            return PlanResolution::Invalid {
                plan_path: Some(path.to_path_buf()),
                error: LaunchPlanError::UnreadablePlan(path.to_path_buf()),
            };
        }
    };
    let document: LaunchPlanDocument = match serde_json::from_str(&raw) {
        Ok(document) => document,
        Err(error) => {
            return PlanResolution::Invalid {
                plan_path: Some(path.to_path_buf()),
                error: LaunchPlanError::MalformedPlan(error.to_string()),
            };
        }
    };
    match LaunchPlan::from_document(
        document,
        dcc_type,
        project,
        version,
        source,
        Some(path.to_path_buf()),
    ) {
        Ok(plan) => PlanResolution::Resolved(plan),
        Err(error) => PlanResolution::Invalid {
            plan_path: Some(path.to_path_buf()),
            error,
        },
    }
}

/// First project-binding marker declared by the plan that is absent on disk.
///
/// Markers let Core detect a project that is present on disk but is not the
/// project the adapter was installed for, instead of launching the wrong host.
pub fn missing_project_marker(plan: &LaunchPlan, project: &Path) -> Option<String> {
    plan.project_markers
        .iter()
        .map(|marker| marker.trim().trim_start_matches(['/', '\\']))
        .filter(|marker| !marker.is_empty())
        .find(|marker| !project.join(marker).exists())
        .map(str::to_string)
}

pub fn normalized_dcc_key(dcc_type: &str) -> String {
    dcc_type
        .trim()
        .to_ascii_lowercase()
        .replace([' ', '-'], "_")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::start_instance::{PLACEHOLDER_EXECUTABLE, PLACEHOLDER_PROJECT};

    fn request(project: &Path, registry: &Path) -> StartInstanceRequest {
        StartInstanceRequest {
            dcc_type: "unity".to_string(),
            project: project.to_path_buf(),
            launch_plan: None,
            version: None,
            wait_ready: true,
            timeout: Duration::from_secs(30),
            interval: Duration::from_secs(1),
            required: Vec::new(),
            authorized: true,
            dry_run: false,
            registry_dir: registry.to_path_buf(),
            instance_id: None,
            invocation: Default::default(),
        }
    }

    fn write_plan(_dir: &Path, dcc_type: &str, executable: &Path) -> String {
        serde_json::json!({
            "schema_version": 1,
            "dcc_type": dcc_type,
            "executable": executable.display().to_string(),
            "argv": [PLACEHOLDER_EXECUTABLE, "-projectPath", PLACEHOLDER_PROJECT],
            "version": "2022.3.10f1",
            "project_markers": ["ProjectSettings/ProjectVersion.txt"],
        })
        .to_string()
    }

    #[test]
    fn project_receipt_wins_over_state_registry() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("MyProject");
        std::fs::create_dir_all(project.join(".meshy-dcc")).unwrap();
        std::fs::create_dir_all(project.join("ProjectSettings")).unwrap();
        std::fs::write(project.join("ProjectSettings/ProjectVersion.txt"), b"x").unwrap();
        let receipt_exec = dir.path().join("ReceiptUnity");
        std::fs::write(&receipt_exec, b"x").unwrap();
        std::fs::write(
            project.join(PROJECT_LAUNCH_PLAN_RELATIVE_PATH),
            write_plan(dir.path(), "unity", &receipt_exec),
        )
        .unwrap();

        let registry = dir.path().join("registry");
        let state_exec = dir.path().join("StateUnity");
        std::fs::write(&state_exec, b"x").unwrap();
        std::fs::create_dir_all(registry.join(LAUNCH_PLAN_DIR_NAME)).unwrap();
        std::fs::write(
            registry.join(LAUNCH_PLAN_DIR_NAME).join("unity.json"),
            write_plan(dir.path(), "unity", &state_exec),
        )
        .unwrap();

        let resolved = resolve(&request(&project, &registry), &project);
        let PlanResolution::Resolved(plan) = resolved else {
            panic!("expected a resolved launch plan");
        };

        assert_eq!(plan.source, LaunchPlanSource::ProjectReceipt);
        assert_eq!(plan.executable, receipt_exec);
    }

    #[test]
    fn state_registry_plan_is_used_when_the_project_has_no_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("MyProject");
        std::fs::create_dir_all(&project).unwrap();
        let registry = dir.path().join("registry");
        let state_exec = dir.path().join("StateUnity");
        std::fs::write(&state_exec, b"x").unwrap();
        std::fs::create_dir_all(registry.join(LAUNCH_PLAN_DIR_NAME)).unwrap();
        std::fs::write(
            registry.join(LAUNCH_PLAN_DIR_NAME).join("unity.json"),
            write_plan(dir.path(), "unity", &state_exec),
        )
        .unwrap();

        let resolved = resolve(&request(&project, &registry), &project);
        let PlanResolution::Resolved(plan) = resolved else {
            panic!("expected a resolved launch plan");
        };

        assert_eq!(plan.source, LaunchPlanSource::StateRegistry);
    }

    #[test]
    fn transition_registry_plan_is_read_when_the_registry_has_none() {
        let dir = tempfile::tempdir().unwrap();
        let registry = dir.path().join("registry");
        let legacy = dir.path().join("legacy");
        let write = |root: &Path, name: &str| {
            let executable = dir.path().join(name);
            std::fs::write(&executable, b"x").unwrap();
            std::fs::create_dir_all(root.join(LAUNCH_PLAN_DIR_NAME)).unwrap();
            let plan = root.join(LAUNCH_PLAN_DIR_NAME).join("unity.json");
            std::fs::write(&plan, write_plan(dir.path(), "unity", &executable)).unwrap();
            plan
        };

        assert_eq!(state_plan_path(&registry, Some(&legacy), "Unity"), None);
        let legacy_plan = write(&legacy, "LegacyUnity");
        assert_eq!(
            state_plan_path(&registry, Some(&legacy), "Unity"),
            Some(legacy_plan.clone())
        );
        assert_eq!(state_plan_path(&registry, None, "Unity"), None);
        let current_plan = write(&registry, "CurrentUnity");
        assert_eq!(
            state_plan_path(&registry, Some(&legacy), "Unity"),
            Some(current_plan)
        );
    }

    /// A plan in the transition registry is only read while it, its
    /// directory and the registry belong to this user and nobody else can
    /// write them; a symlink counts by what it resolves to.
    #[cfg(unix)]
    #[test]
    fn transition_registry_plan_must_be_private_to_this_user() {
        use std::os::unix::fs::PermissionsExt;
        let chmod = |path: &Path, mode: u32| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let dir = tempfile::tempdir().unwrap();
        let registry = dir.path().join("registry");
        let legacy = dir.path().join("legacy");
        let plans = legacy.join(LAUNCH_PLAN_DIR_NAME);
        std::fs::create_dir_all(&plans).unwrap();
        let executable = dir.path().join("LegacyUnity");
        std::fs::write(&executable, b"x").unwrap();
        let plan = plans.join("unity.json");
        std::fs::write(&plan, write_plan(dir.path(), "unity", &executable)).unwrap();
        chmod(&legacy, 0o755);
        chmod(&plans, 0o755);
        chmod(&plan, 0o644);
        assert_eq!(
            state_plan_path(&registry, Some(&legacy), "Unity"),
            Some(plan.clone())
        );

        for (path, open, private) in [
            (&legacy, 0o777, 0o755),
            (&legacy, 0o1777, 0o755),
            (&plans, 0o775, 0o755),
            (&plan, 0o666, 0o644),
        ] {
            chmod(path, open);
            assert_eq!(
                state_plan_path(&registry, Some(&legacy), "Unity"),
                None,
                "{} {open:o}",
                path.display()
            );
            chmod(path, private);
        }

        // Linked to a file others can replace.
        let open = dir.path().join("open");
        std::fs::create_dir_all(&open).unwrap();
        chmod(&open, 0o777);
        std::fs::rename(&plan, open.join("unity.json")).unwrap();
        std::os::unix::fs::symlink(open.join("unity.json"), &plan).unwrap();
        assert_eq!(state_plan_path(&registry, Some(&legacy), "Unity"), None);
    }

    #[test]
    fn no_plan_resolves_to_missing() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("MyProject");
        std::fs::create_dir_all(&project).unwrap();
        let registry = dir.path().join("registry");

        assert!(matches!(
            resolve(&request(&project, &registry), &project),
            PlanResolution::Missing
        ));
    }

    #[test]
    fn malformed_plan_is_invalid_not_missing() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("MyProject");
        std::fs::create_dir_all(project.join(".meshy-dcc")).unwrap();
        std::fs::write(
            project.join(PROJECT_LAUNCH_PLAN_RELATIVE_PATH),
            b"{not json",
        )
        .unwrap();
        let registry = dir.path().join("registry");

        let resolved = resolve(&request(&project, &registry), &project);
        let PlanResolution::Invalid { error, .. } = resolved else {
            panic!("expected an invalid launch plan");
        };
        assert!(matches!(error, LaunchPlanError::MalformedPlan(_)));
    }

    #[test]
    fn missing_markers_are_detected() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("MyProject");
        std::fs::create_dir_all(&project).unwrap();
        let plan = LaunchPlan {
            dcc_type: "unity".to_string(),
            executable: dir.path().join("Unity"),
            argv: vec!["Unity".to_string()],
            version: None,
            project_markers: vec!["ProjectSettings/ProjectVersion.txt".to_string()],
            cwd: None,
            source: LaunchPlanSource::Explicit,
            plan_path: None,
        };

        assert_eq!(
            missing_project_marker(&plan, &project),
            Some("ProjectSettings/ProjectVersion.txt".to_string())
        );

        std::fs::create_dir_all(project.join("ProjectSettings")).unwrap();
        std::fs::write(project.join("ProjectSettings/ProjectVersion.txt"), b"x").unwrap();
        assert_eq!(missing_project_marker(&plan, &project), None);
    }
}
