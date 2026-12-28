use serde::{Deserialize, Serialize};

use crate::domain::install::{
    InstallPlan, InstallPlanError, InstallStepAction, normalized_dcc_key,
};
use crate::domain::install_catalog::{CatalogProvenance, CatalogSource};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct InstallExecutionReport {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog: Option<crate::domain::install_catalog::CatalogProvenance>,
    pub schema_version: u8,
    pub status: String,
    pub dcc_type: String,
    pub adapter_version: String,
    pub core_version: String,
    pub stage: String,
    pub exit_code: i32,
    pub steps: Vec<InstallStepReport>,
    pub rollback: InstallRollbackReport,
    pub next_steps: Vec<InstallReportNextStep>,
    pub receipt_path: Option<String>,
    pub verify: InstallVerifyReport,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<InstallExecutionError>,
    /// Where the package was extracted, for the receipt. Never in the JSON
    /// report: it is a local path.
    #[serde(skip)]
    pub package_dir: Option<std::path::PathBuf>,
    /// The host package sets up no project, for the receipt.
    #[serde(skip)]
    pub installs_globally: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct InstallStepReport {
    pub id: String,
    pub status: String,
    pub rollback: InstallStepRollbackReport,
    /// Why the step failed, for the operator or agent to act on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct InstallStepRollbackReport {
    pub attempted: bool,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct InstallRollbackReport {
    pub attempted: bool,
    pub status: String,
    pub failure_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct InstallReportNextStep {
    pub id: String,
    pub description: String,
    pub why: String,
    pub command: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct InstallVerifyReport {
    pub directly_usable: bool,
    pub failure_stage: Option<String>,
    pub failure_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct InstallExecutionError {
    pub code: String,
    pub stage: String,
    pub exit_code: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub primary_code: Option<String>,
    /// Why planning failed. Only catalog-derived plan errors carry one; step
    /// output never does, since it can hold credentials.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// The oldest Meshy DCC Core the catalog entry accepts, when this one is
    /// older (`core_version` in the report).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_core_version: Option<String>,
}

pub(super) fn execution_report_for_plan(plan: &InstallPlan) -> InstallExecutionReport {
    let dcc_type = safe_plan_dcc_type(plan);
    let steps = plan
        .steps
        .iter()
        .enumerate()
        .map(|(index, step)| InstallStepReport {
            id: step
                .action
                .as_ref()
                .map(stable_step_id)
                .unwrap_or_else(|| format!("informational-{}", index + 1)),
            status: "not_run".into(),
            rollback: InstallStepRollbackReport {
                attempted: false,
                status: "not_attempted".into(),
            },
            message: None,
        })
        .collect();
    InstallExecutionReport {
        catalog: plan.catalog.clone(),
        schema_version: 1,
        status: "running".into(),
        dcc_type: dcc_type.clone(),
        adapter_version: plan
            .version
            .as_deref()
            .or(plan.adapter.version.as_deref())
            .map(|value| safe_report_identifier(value, "unknown"))
            .unwrap_or_else(|| "unknown".into()),
        core_version: env!("CARGO_PKG_VERSION").into(),
        stage: "preflight".into(),
        exit_code: 0,
        steps,
        rollback: InstallRollbackReport {
            attempted: false,
            status: "not_attempted".into(),
            failure_count: 0,
        },
        next_steps: failure_next_steps(&dcc_type),
        receipt_path: None,
        verify: InstallVerifyReport {
            directly_usable: false,
            failure_stage: None,
            failure_reason: None,
        },
        error: None,
        package_dir: plan.steps.iter().find_map(|step| match &step.action {
            Some(InstallStepAction::HostPackage { extract_to, .. }) => extract_to.clone(),
            _ => None,
        }),
        installs_globally: plan.steps.iter().any(|step| {
            matches!(&step.action, Some(InstallStepAction::HostPackage { project_steps, .. })
                if project_steps.is_empty())
        }),
    }
}

pub(super) fn empty_execution_report(dcc_type: String) -> InstallExecutionReport {
    InstallExecutionReport {
        catalog: None,
        schema_version: 1,
        status: "running".into(),
        dcc_type: dcc_type.clone(),
        adapter_version: "unknown".into(),
        core_version: env!("CARGO_PKG_VERSION").into(),
        stage: "preflight".into(),
        exit_code: 0,
        steps: Vec::new(),
        rollback: InstallRollbackReport {
            attempted: false,
            status: "not_attempted".into(),
            failure_count: 0,
        },
        next_steps: failure_next_steps(&dcc_type),
        receipt_path: None,
        verify: InstallVerifyReport {
            directly_usable: false,
            failure_stage: None,
            failure_reason: None,
        },
        error: None,
        package_dir: None,
        installs_globally: false,
    }
}

pub(super) fn failed_report(
    mut report: InstallExecutionReport,
    stage: &str,
    exit_code: i32,
    code: &str,
    primary_code: Option<&str>,
) -> InstallExecutionReport {
    report.status = if code == "ROLLBACK_FAILED" {
        "partial".into()
    } else {
        "failed".into()
    };
    report.stage = stage.into();
    report.exit_code = exit_code;
    report.verify.directly_usable = false;
    report.verify.failure_stage = Some(stage.into());
    report.verify.failure_reason = Some(code.into());
    report.error = Some(InstallExecutionError {
        code: code.into(),
        stage: stage.into(),
        exit_code,
        primary_code: primary_code.map(Into::into),
        message: None,
        required_core_version: None,
    });
    report
}

pub(super) fn plan_failure_report(
    dcc_type: String,
    error: &super::InstallError,
) -> InstallExecutionReport {
    let mut report = empty_execution_report(dcc_type);
    let code = if matches!(error, super::InstallError::CatalogRefresh(_)) {
        report.catalog = Some(CatalogProvenance::local(CatalogSource::Unavailable));
        "INSTALL_CATALOG_UNAVAILABLE"
    } else {
        "INSTALL_PLAN_FAILED"
    };
    let mut report = failed_report(report, "preflight", 10, code, None);
    if let (super::InstallError::Plan(plan_error), Some(error)) = (error, report.error.as_mut()) {
        error.message = Some(plan_error.to_string());
        if let InstallPlanError::IncompatibleCoreVersion { required, .. } = plan_error {
            error.required_core_version = Some(required.clone());
            // Where a package manager without one command owns it, `update
            // apply` says how.
            let command = meshy_dcc_updater::package_manager::detect()
                .and_then(|marker| marker.upgrade_command())
                .unwrap_or(&["meshy-dcc", "update", "apply"]);
            report.next_steps.insert(
                0,
                InstallReportNextStep {
                    id: "update-core".into(),
                    description: format!("Update Meshy DCC Core to {required} or newer."),
                    why: "This connector does not work with the installed version.".into(),
                    command: command.iter().copied().map(Into::into).collect(),
                },
            );
        }
    }
    report
}

pub(super) fn safe_report_identifier(value: &str, fallback: &str) -> String {
    let trimmed = value.trim();
    let valid = !trimmed.is_empty()
        && trimmed.chars().count() <= 64
        && trimmed.chars().all(|character| {
            character.is_ascii_alphanumeric()
                || matches!(character, '-' | '_' | '.' | ' ' | '+' | '(' | ')')
        });
    if valid {
        trimmed.into()
    } else {
        fallback.into()
    }
}

pub(super) fn stable_step_id(action: &InstallStepAction) -> String {
    match action {
        InstallStepAction::PipInstall { .. } => "install-pip",
        InstallStepAction::GitClone { .. } => "install-git",
        InstallStepAction::ZipExtract { .. } => "install-zip",
        InstallStepAction::PathCopy { .. } => "install-path",
        InstallStepAction::AdobePluginLink { .. } => "install-adobe-debug-link",
        InstallStepAction::HostPackage { .. } => "install-host-package",
        InstallStepAction::WriteLaunchPlan { .. } => "write-launch-plan",
        InstallStepAction::RegisterDcc { .. } => "register-dcc",
        InstallStepAction::Verify => "verify",
    }
    .into()
}

pub(super) fn action_failure(action: &InstallStepAction) -> (&'static str, i32, &'static str) {
    match action {
        InstallStepAction::GitClone { .. } | InstallStepAction::ZipExtract { .. } => {
            ("acquire", 20, "ACQUIRE_STEP_FAILED")
        }
        InstallStepAction::Verify => ("verify", 40, "VERIFY_FAILED"),
        InstallStepAction::PipInstall { .. }
        | InstallStepAction::HostPackage { .. }
        | InstallStepAction::WriteLaunchPlan { .. }
        | InstallStepAction::PathCopy { .. }
        | InstallStepAction::AdobePluginLink { .. }
        | InstallStepAction::RegisterDcc { .. } => ("install", 30, "INSTALL_STEP_FAILED"),
    }
}

pub(super) fn success_next_steps(dcc_type: &str) -> Vec<InstallReportNextStep> {
    vec![
        InstallReportNextStep {
            id: "inspect-runtime".into(),
            description: "Inspect safe local runtime diagnostics.".into(),
            why: "Diagnostics confirm the installed CLI and local gateway prerequisites.".into(),
            command: vec!["meshy-dcc".into(), "doctor".into()],
        },
        InstallReportNextStep {
            id: "confirm-readiness".into(),
            description: format!("Confirm that a live {dcc_type} adapter becomes ready."),
            why: "Host readiness is separate from local installation success.".into(),
            command: vec![
                "meshy-dcc".into(),
                "wait-ready".into(),
                "--dcc-type".into(),
                dcc_type.into(),
            ],
        },
    ]
}

fn safe_plan_dcc_type(plan: &InstallPlan) -> String {
    let normalized = normalized_dcc_key(&plan.dcc_type);
    plan.adapter
        .dcc
        .iter()
        .find(|candidate| normalized_dcc_key(candidate) == normalized)
        .map(|candidate| safe_report_identifier(candidate, "unknown"))
        .unwrap_or_else(|| safe_report_identifier(&plan.dcc_type, "unknown"))
}

fn failure_next_steps(dcc_type: &str) -> Vec<InstallReportNextStep> {
    vec![
        InstallReportNextStep {
            id: "inspect-runtime".into(),
            description: "Inspect safe local runtime diagnostics.".into(),
            why: "Diagnostics can identify a safe remediation before retrying installation.".into(),
            command: vec!["meshy-dcc".into(), "doctor".into()],
        },
        InstallReportNextStep {
            id: "review-plan".into(),
            description: format!("Review a fresh non-mutating install plan for {dcc_type}."),
            why: "The plan can be reviewed safely before another authorized execution.".into(),
            command: vec![
                "meshy-dcc".into(),
                "install".into(),
                "--dcc-type".into(),
                dcc_type.into(),
                "--json".into(),
            ],
        },
    ]
}
