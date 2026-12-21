//! Local counters shared by the CLI and the management page. Reduce install
//! reports here, before anything reaches the counter file.

use meshy_dcc_lifecycle::application::{
    install::InstallExecutionReport, scene_import::bundled_entries,
};
use meshy_dcc_updater::telemetry::sample;
use serde_json::{Value, json};
use std::time::Instant;

fn host(name: &str) -> String {
    let key = name.trim().to_ascii_lowercase();
    if bundled_entries()
        .iter()
        .flat_map(|e| &e.dcc)
        .any(|dcc| dcc.eq_ignore_ascii_case(&key))
    {
        key
    } else {
        "other".into()
    }
}

fn reason(code: &str) -> Option<&'static str> {
    Some(match code {
        "invalid_project" => "invalid_project",
        "invalid_dcc_path" => "invalid_dcc_path",
        "invalid_dcc_type" => "invalid_dcc_type",
        "install_in_progress" => "install_in_progress",
        "operation_timeout" => "install_timeout",
        "DCC_PATH_REQUIRED" => "dcc_path_required",
        "INSTALL_STEP_FAILED" | "VERIFY_FAILED" | "ACQUIRE_STEP_FAILED" | "ROLLBACK_FAILED" => {
            "install_step_failed"
        }
        "NO_EXECUTABLE_STEPS"
        | "INSTALL_CATALOG_UNAVAILABLE"
        | "INSTALL_CATALOG_EXPIRED"
        | "INSTALL_PLAN_FAILED"
        | "AUTO_INSTALL_DISABLED"
        | "CONSENT_DENIED"
        | "CONSENT_INPUT_FAILED"
        | "install_failed" => "install_preflight_failed",
        _ => return None,
    })
}

fn step(id: &str) -> bool {
    matches!(
        id,
        "install-pip"
            | "install-git"
            | "install-zip"
            | "install-path"
            | "install-adobe-debug-link"
            | "install-host-package"
            | "write-launch-plan"
            | "register-dcc"
            | "verify"
    )
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FormAction {
    FormOpened,
    FormCancelled,
    RestartDeclined,
}

pub fn form(dcc: &str, action: FormAction) {
    let outcome = match action {
        FormAction::FormOpened => "form_opened",
        FormAction::FormCancelled => "form_cancelled",
        FormAction::RestartDeclined => "restart_declined",
    };
    sample(&format!("install|admin_ui|{}|{outcome}||", host(dcc)), None);
}

pub struct Attempt {
    prefix: String,
    started: Instant,
}

impl Attempt {
    pub fn submitted(dcc: &str, cli: bool) -> Self {
        let source = if cli { "cli" } else { "admin_ui" };
        let prefix = format!("install|{source}|{}", host(dcc));
        sample(&format!("{prefix}|submitted||"), None);
        Self {
            prefix,
            started: Instant::now(),
        }
    }

    pub fn failed(&self, code: &str) {
        let code = if reason(code).is_some() {
            code
        } else {
            "install_failed"
        };
        self.finish(
            "error",
            reason(code).unwrap_or("install_preflight_failed"),
            &format!("install:{code}"),
            "",
        );
    }

    pub fn report(&self, report: &InstallExecutionReport) {
        let version = &report.adapter_version;
        let Some(error) = &report.error else {
            if matches!(report.status.as_str(), "ok" | "partial") {
                self.finish("ok", "", "", version);
            } else {
                self.failed("install_failed");
            }
            return;
        };
        let code = error.code.as_str();
        let Some(reason) = reason(code) else {
            return self.failed("install_failed");
        };
        let raw = if matches!(
            code,
            "INSTALL_STEP_FAILED" | "ACQUIRE_STEP_FAILED" | "VERIFY_FAILED"
        ) && let Some(failed) = report
            .steps
            .iter()
            .find(|s| s.status == "failed" && step(&s.id))
        {
            format!("step:{}:exit_{}", failed.id, error.exit_code)
        } else {
            format!("install:{code}")
        };
        self.finish("error", reason, &raw, version);
    }

    fn finish(&self, outcome: &str, reason: &str, raw: &str, version: &str) {
        let version = numeric_version(version).unwrap_or_default();
        sample(
            &format!("{}|{outcome}|{reason}|{raw}|{version}", self.prefix),
            Some(self.started.elapsed().as_millis() as u64),
        );
    }
}

// Installation catalogs can be user-supplied. Keep only release numbers.
fn numeric_version(version: &str) -> Option<&str> {
    (version.split('.').count() <= 4
        && version
            .split('.')
            .all(|part| (1..=6).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_digit())))
    .then_some(version)
}

pub fn decode(parts: &[&str]) -> Option<Value> {
    let [
        source @ ("admin_ui" | "cli"),
        dcc,
        outcome,
        why,
        raw,
        ref rest @ ..,
    ] = *parts
    else {
        return None;
    };
    let version = match rest {
        [] => None,
        [v] => numeric_version(v),
        _ => return None,
    };
    match outcome {
        "form_opened" | "form_cancelled" | "restart_declined" if source == "admin_ui" => {}
        "ok" | "submitted" => {}
        "error" => {
            let expected = if let Some(code) = raw.strip_prefix("install:") {
                reason(code)?
            } else {
                let (id, exit) = raw.strip_prefix("step:")?.split_once(":exit_")?;
                if !step(id) || !matches!(exit, "20" | "30" | "40") {
                    return None;
                }
                "install_step_failed"
            };
            if why != expected {
                return None;
            }
        }
        _ => return None,
    }
    if outcome != "error" && (!why.is_empty() || !raw.is_empty()) {
        return None;
    }
    Some(json!({
        "source": source,
        "dcc_type": host(dcc),
        "outcome": outcome,
        "adapter_version": version,
        "fail_stage": (outcome == "error").then_some("install"),
        "fail_reason": (!why.is_empty()).then_some(why),
        "raw_error": (!raw.is_empty()).then_some(raw),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_known_install_codes_and_steps_reach_rows() {
        for (code, reason) in [
            ("install:DCC_PATH_REQUIRED", "dcc_path_required"),
            ("install:INSTALL_PLAN_FAILED", "install_preflight_failed"),
            (
                "install:INSTALL_CATALOG_UNAVAILABLE",
                "install_preflight_failed",
            ),
            (
                "install:INSTALL_CATALOG_EXPIRED",
                "install_preflight_failed",
            ),
            ("install:NO_EXECUTABLE_STEPS", "install_preflight_failed"),
            ("install:AUTO_INSTALL_DISABLED", "install_preflight_failed"),
            ("install:ROLLBACK_FAILED", "install_step_failed"),
            ("step:install-pip:exit_30", "install_step_failed"),
            ("install:install_in_progress", "install_in_progress"),
            ("install:operation_timeout", "install_timeout"),
        ] {
            let row = decode(&["admin_ui", "unity", "error", reason, code, "1.2.3"]).unwrap();
            assert_eq!(row["raw_error"], code);
            assert_eq!(row["fail_stage"], "install");
            assert_eq!(row["adapter_version"], "1.2.3");
        }
        for code in [
            "step:private:exit_30",
            "step:install-pip:exit_30:secret",
            "install:private",
        ] {
            assert!(decode(&["cli", "unity", "error", "install_step_failed", code]).is_none());
        }
    }
}
