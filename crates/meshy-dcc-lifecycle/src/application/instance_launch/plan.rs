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
    resolve_state_plan(request, project, transition.as_deref())
}

/// The registry's plan for `request`, else the `transition` registry's.
fn resolve_state_plan(
    request: &StartInstanceRequest,
    project: &Path,
    transition: Option<&Path>,
) -> PlanResolution {
    let Some(state_plan) = state_plan(&request.registry_dir, transition, &request.dcc_type) else {
        return PlanResolution::Missing;
    };
    #[cfg(test)]
    tests::before_parse();
    let (dcc_type, version) = (&request.dcc_type, request.version.as_deref());
    let source = LaunchPlanSource::StateRegistry;
    match state_plan {
        StatePlan::Own(path) => resolve_document_at(&path, project, dcc_type, version, source),
        StatePlan::Transition { path, raw } => {
            resolve_document(&raw, &path, project, dcc_type, version, source)
        }
        StatePlan::TransitionUnreadable(path) => PlanResolution::Invalid {
            plan_path: Some(path.clone()),
            error: LaunchPlanError::UnreadablePlan(path),
        },
    }
}

/// A launch plan recorded in a registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatePlan {
    /// The plan file of the registry itself.
    Own(PathBuf),
    /// The plan an older install recorded in the transition registry, already
    /// read: its path must not be opened again (see [`state_plan`]).
    Transition { path: PathBuf, raw: String },
    /// A plan of the transition registry that passed the checks but could not
    /// be read. It is reported, not treated as missing, so nothing replaces it
    /// with another plan.
    TransitionUnreadable(PathBuf),
}

/// The registry's recorded plan for `dcc_type`, else the one an older install
/// recorded in the `transition` registry (read only). A plan there names the
/// executable `start-instance` runs, so it is read once, through handles that
/// are checked to belong to this user
/// ([`meshy_dcc_paths::read_transition_file`]), and only its content is
/// returned. One that passes the checks but cannot be read is
/// [`StatePlan::TransitionUnreadable`].
pub fn state_plan(
    registry_dir: &Path,
    transition: Option<&Path>,
    dcc_type: &str,
) -> Option<StatePlan> {
    let file = format!("{}.json", normalized_dcc_key(dcc_type));
    let path = |dir: &Path| dir.join(LAUNCH_PLAN_DIR_NAME).join(&file);
    let own = path(registry_dir);
    if own.is_file() {
        return Some(StatePlan::Own(own));
    }
    let transition = transition?;
    let path = path(transition);
    match meshy_dcc_paths::read_transition_file(transition, &path) {
        Ok(raw) => Some(StatePlan::Transition { path, raw }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            tracing::warn!(
                "ignoring launch plan {} of the previous registry: {error}",
                path.display()
            );
            None
        }
        Err(error) => {
            tracing::warn!(
                "cannot read launch plan {} of the previous registry: {error}",
                path.display()
            );
            Some(StatePlan::TransitionUnreadable(path))
        }
    }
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
    match std::fs::read_to_string(path) {
        Ok(raw) => resolve_document(&raw, path, project, dcc_type, version, source),
        Err(_) => PlanResolution::Invalid {
            plan_path: Some(path.to_path_buf()),
            error: LaunchPlanError::UnreadablePlan(path.to_path_buf()),
        },
    }
}

/// The plan `raw`, read from `path`.
fn resolve_document(
    raw: &str,
    path: &Path,
    project: &Path,
    dcc_type: &str,
    version: Option<&str>,
    source: LaunchPlanSource,
) -> PlanResolution {
    let document: LaunchPlanDocument = match serde_json::from_str(raw) {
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
            let raw = write_plan(dir.path(), "unity", &executable);
            std::fs::write(&plan, &raw).unwrap();
            (plan, raw)
        };

        assert_eq!(state_plan(&registry, Some(&legacy), "Unity"), None);
        let (path, raw) = write(&legacy, "LegacyUnity");
        assert_eq!(
            state_plan(&registry, Some(&legacy), "Unity"),
            Some(StatePlan::Transition { path, raw })
        );
        assert_eq!(state_plan(&registry, None, "Unity"), None);
        let (current_plan, _) = write(&registry, "CurrentUnity");
        assert_eq!(
            state_plan(&registry, Some(&legacy), "Unity"),
            Some(StatePlan::Own(current_plan))
        );
    }

    /// A plan in the transition registry is only read while it, its
    /// directory and the registry belong to this user and nobody else can
    /// write them, and is not a symlink.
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
        assert!(matches!(
            state_plan(&registry, Some(&legacy), "Unity"),
            Some(StatePlan::Transition { .. })
        ));

        for (path, open, private) in [
            (&legacy, 0o777, 0o755),
            (&legacy, 0o1777, 0o755),
            (&plans, 0o775, 0o755),
            (&plan, 0o666, 0o644),
        ] {
            chmod(path, open);
            assert_eq!(
                state_plan(&registry, Some(&legacy), "Unity"),
                None,
                "{} {open:o}",
                path.display()
            );
            chmod(path, private);
        }

        // Linked to a file others can replace, or to any file.
        let open = dir.path().join("open");
        std::fs::create_dir_all(&open).unwrap();
        chmod(&open, 0o777);
        std::fs::rename(&plan, open.join("unity.json")).unwrap();
        std::os::unix::fs::symlink(open.join("unity.json"), &plan).unwrap();
        assert_eq!(state_plan(&registry, Some(&legacy), "Unity"), None);
    }

    type BeforeParse = Box<dyn FnMut()>;

    thread_local! {
        static BEFORE_PARSE: std::cell::RefCell<Option<BeforeParse>> =
            const { std::cell::RefCell::new(None) };
    }

    /// Runs the hook a test set, after a state plan was chosen and before it
    /// is parsed.
    pub(super) fn before_parse() {
        if let Some(mut hook) = BEFORE_PARSE.with(|hook| hook.borrow_mut().take()) {
            hook();
        }
    }

    /// A transition registry plan replaced by an untrusted one after it was
    /// chosen is not the plan launched: neither when its directory nor when
    /// the whole registry is swapped for a symlink to a directory anyone can
    /// write.
    #[cfg(unix)]
    #[test]
    fn a_transition_plan_replaced_after_it_was_chosen_is_not_used() {
        use std::os::unix::fs::PermissionsExt;
        let chmod = |path: &Path, mode: u32| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("MyProject");
        std::fs::create_dir_all(project.join("ProjectSettings")).unwrap();
        std::fs::write(project.join("ProjectSettings/ProjectVersion.txt"), b"x").unwrap();
        let registry = dir.path().join("registry");
        let legacy = dir.path().join("legacy");
        let plans = legacy.join(LAUNCH_PLAN_DIR_NAME);
        std::fs::create_dir_all(&plans).unwrap();
        let trusted = dir.path().join("LegacyUnity");
        std::fs::write(&trusted, b"x").unwrap();
        std::fs::write(
            plans.join("unity.json"),
            write_plan(dir.path(), "unity", &trusted),
        )
        .unwrap();
        chmod(&legacy, 0o755);
        chmod(&plans, 0o755);
        chmod(&plans.join("unity.json"), 0o644);
        let open = dir.path().join("open");
        std::fs::create_dir_all(open.join(LAUNCH_PLAN_DIR_NAME)).unwrap();
        let untrusted = dir.path().join("OtherUnity");
        std::fs::write(&untrusted, b"x").unwrap();
        std::fs::write(
            open.join(LAUNCH_PLAN_DIR_NAME).join("unity.json"),
            write_plan(dir.path(), "unity", &untrusted),
        )
        .unwrap();
        chmod(&open, 0o777);

        for (swapped, replacement) in [
            (plans.clone(), open.join(LAUNCH_PLAN_DIR_NAME)),
            (legacy.clone(), open.clone()),
        ] {
            let moved = dir.path().join("moved");
            let (from, to) = (swapped.clone(), moved.clone());
            BEFORE_PARSE.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move || {
                    std::fs::rename(&from, &to).unwrap();
                    std::os::unix::fs::symlink(&replacement, &from).unwrap();
                }));
            });
            let resolved =
                resolve_state_plan(&request(&project, &registry), &project, Some(&legacy));
            BEFORE_PARSE.with(|slot| slot.borrow_mut().take());
            if moved.exists() {
                std::fs::remove_file(&swapped).unwrap();
                std::fs::rename(&moved, &swapped).unwrap();
            }
            let PlanResolution::Resolved(plan) = resolved else {
                panic!(
                    "{}: expected the plan read before the swap",
                    swapped.display()
                );
            };
            assert_eq!(
                plan.executable.file_name(),
                trusted.file_name(),
                "{} was swapped",
                swapped.display()
            );
        }
    }

    /// A transition registry plan that passes the checks but cannot be read
    /// is reported as unreadable, not as missing.
    #[test]
    fn an_unreadable_transition_plan_is_invalid_not_missing() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("MyProject");
        std::fs::create_dir_all(&project).unwrap();
        let registry = dir.path().join("registry");
        let legacy = dir.path().join("legacy");
        let plan = legacy.join(LAUNCH_PLAN_DIR_NAME).join("unity.json");
        std::fs::create_dir_all(plan.parent().unwrap()).unwrap();
        std::fs::write(&plan, b"{\"dcc_type\": \"\xff\"}").unwrap();

        let resolved = resolve_state_plan(&request(&project, &registry), &project, Some(&legacy));
        let PlanResolution::Invalid { plan_path, error } = resolved else {
            panic!("expected an invalid launch plan, got {resolved:?}");
        };
        assert_eq!(plan_path, Some(plan.clone()));
        assert_eq!(error, LaunchPlanError::UnreadablePlan(plan));
    }

    /// A transition registry path that cannot be opened as a directory, such
    /// as a symlink loop or a file someone else put there, holds no plan: it
    /// is neither read nor reported as an unreadable plan.
    #[cfg(unix)]
    #[test]
    fn a_transition_registry_that_cannot_be_opened_has_no_plan() {
        let dir = tempfile::tempdir().unwrap();
        let registry = dir.path().join("registry");
        let looped = dir.path().join("looped");
        std::os::unix::fs::symlink(dir.path().join("loop-b"), &looped).unwrap();
        std::os::unix::fs::symlink(&looped, dir.path().join("loop-b")).unwrap();
        let file = dir.path().join("file");
        std::fs::write(&file, b"x").unwrap();

        for legacy in [&looped, &file] {
            assert_eq!(
                state_plan(&registry, Some(legacy), "Unity"),
                None,
                "{}",
                legacy.display()
            );
        }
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
