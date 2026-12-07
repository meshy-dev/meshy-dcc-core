//! The import service: request validation, exact-instance selection and jobs.

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::Value;
use uuid::Uuid;

use meshy_dcc_cloud::asset::AssetFetcher;
use meshy_dcc_cloud::import_params::{
    MAX_IDENTIFIER_LEN, MAX_TEXT_LEN, is_format, is_frame_rate, is_identifier, is_safe_name,
};

use crate::gateway::extension::ActivityProbe;
use crate::gateway::state::GatewayState;

use super::host::{GatewayImportHost, ImportHost};
use super::installed::normalize_dcc;
use super::jobs::{
    ImportJobStore, spawn_auto_launch_import_job, spawn_import_job, spawn_resolve_job,
};
use super::targets::discover_targets;
use super::types::{
    CandidateInstance, ConflictPolicy, IMPORT_PROTOCOL_VERSION, ImportAcceptedResponse,
    ImportErrorResponse, ImportTarget, JobStatus, JobStatusResponse, TargetsResponse,
    ValidatedImportRequest,
};

const ALLOWED_IMPORT_KEYS: &[&str] = &[
    "request_id",
    "dcc_type",
    "instance_id",
    "url",
    "format",
    "name",
    "animation",
    "frame_rate",
    "sim_ready",
    "conflict_policy",
    "auto_launch_confirmed",
];

const FORBIDDEN_IMPORT_KEYS: &[&str] = &[
    "tool_slug",
    "tool",
    "path",
    "local_path",
    "file_path",
    "script",
    "code",
    "command",
    "arguments",
];

/// A refused import request: the HTTP status and the error body.
#[derive(Debug, Clone)]
pub struct ImportRejection {
    pub status: StatusCode,
    pub body: ImportErrorResponse,
}

impl ImportRejection {
    fn new(status: StatusCode, body: ImportErrorResponse) -> Self {
        Self { status, body }
    }

    fn bad_request(code: &str, message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::BAD_REQUEST,
            ImportErrorResponse::new(code, message),
        )
    }

    fn job_not_found(job_id: &str) -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            ImportErrorResponse::new("job_not_found", format!("job '{job_id}' was not found")),
        )
    }
}

/// Imports a Meshy CDN asset into one exact live DCC instance, as a tracked
/// job. Clones share the same jobs.
#[derive(Clone)]
pub struct ImportService {
    host: Arc<dyn ImportHost>,
    fetcher: AssetFetcher,
    jobs: ImportJobStore,
    ui_url: Option<String>,
}

impl ImportService {
    /// A service with its own job store.
    #[must_use]
    pub fn new(host: Arc<dyn ImportHost>, fetcher: AssetFetcher) -> Self {
        Self {
            host,
            fetcher,
            jobs: ImportJobStore::new(),
            ui_url: None,
        }
    }

    /// A service for the gateway `state`, downloading only from the Meshy CDN.
    #[must_use]
    pub fn for_gateway(state: &GatewayState) -> Self {
        Self::new(
            Arc::new(GatewayImportHost::new(state.clone())),
            AssetFetcher::new(),
        )
        .with_ui_url(gateway_ui_url(state.own_port))
    }

    /// Report `ui_url` (the gateway's management page) on `targets`.
    #[must_use]
    pub fn with_ui_url(mut self, ui_url: Option<String>) -> Self {
        self.ui_url = ui_url;
        self
    }

    /// The gateway's management page, when the gateway's port is known.
    #[must_use]
    pub fn ui_url(&self) -> Option<String> {
        self.ui_url.clone()
    }

    #[cfg(test)]
    pub(crate) fn jobs(&self) -> &ImportJobStore {
        &self.jobs
    }

    /// Whether an accepted import is still running or waiting for the user.
    #[must_use]
    pub fn is_busy(&self) -> bool {
        self.jobs.has_unfinished()
    }

    /// An activity probe reporting [`Self::is_busy`]. It holds only the job
    /// store, so registering it on the gateway does not keep the gateway alive.
    #[must_use]
    pub fn activity_probe(&self) -> ActivityProbe {
        let jobs = self.jobs.clone();
        Arc::new(move || jobs.has_unfinished())
    }

    /// Live targets and installed hosts.
    pub async fn targets(&self) -> TargetsResponse {
        TargetsResponse {
            protocol_version: IMPORT_PROTOCOL_VERSION,
            instances: discover_targets(self.host.as_ref()).await,
            installed_dccs: self.host.installed_hosts(),
            ui_url: self.ui_url(),
        }
    }

    /// Validate `raw`, pick its target instance and start the import job.
    /// `surface` is the route prefix the request came through, used only in
    /// error messages.
    ///
    /// # Errors
    ///
    /// The request is invalid, names no single live instance, or needs the
    /// user to start or confirm the host first.
    pub async fn submit(
        &self,
        raw: &Value,
        surface: &str,
    ) -> Result<ImportAcceptedResponse, ImportRejection> {
        let validated = self.validate_import_payload(raw, surface)?;

        let targets = discover_targets(self.host.as_ref()).await;
        let matching: Vec<ImportTarget> = targets
            .into_iter()
            .filter(|t| t.dcc_type == validated.dcc_type)
            .collect();

        if let Some(ref requested_id) = validated.instance_id {
            let needle = requested_id.trim().to_ascii_lowercase();
            if needle.len() < 4 {
                return Err(ImportRejection::bad_request(
                    "invalid_instance_id",
                    "instance_id must be at least 4 characters",
                ));
            }
            let mut narrowed: Vec<ImportTarget> = matching
                .into_iter()
                .filter(|t| {
                    let id_lc = t.instance_id.to_ascii_lowercase();
                    let short_lc = t.instance_short.to_ascii_lowercase();
                    id_lc == needle || short_lc == needle || id_lc.starts_with(&needle)
                })
                .collect();
            return match narrowed.len() {
                0 => Err(ImportRejection::new(
                    StatusCode::NOT_FOUND,
                    ImportErrorResponse::new(
                        "instance_not_found",
                        format!(
                            "no live {} instance matches instance_id '{requested_id}'",
                            validated.dcc_type
                        ),
                    ),
                )),
                1 => Ok(self.admit_target_import(narrowed.remove(0), validated)),
                _ => {
                    let mut err = ImportErrorResponse::new(
                        "ambiguous_instance",
                        format!(
                            "multiple {} instances match instance_id prefix '{requested_id}'; specify a full instance_id",
                            validated.dcc_type
                        ),
                    );
                    err.candidates = Some(narrowed.iter().map(CandidateInstance::from).collect());
                    Err(ImportRejection::new(StatusCode::CONFLICT, err))
                }
            };
        }

        let mut matching = matching;
        match matching.len() {
            0 => self.handle_no_live_instance(validated),
            1 => Ok(self.admit_target_import(matching.remove(0), validated)),
            _ => {
                let mut err = ImportErrorResponse::new(
                    "ambiguous_instance",
                    format!(
                        "multiple {} instances are connected; select an explicit instance_id",
                        validated.dcc_type
                    ),
                );
                err.candidates = Some(matching.iter().map(CandidateInstance::from).collect());
                Err(ImportRejection::new(StatusCode::CONFLICT, err))
            }
        }
    }

    /// The current state of job `job_id`.
    ///
    /// # Errors
    ///
    /// No job with that ID is known.
    pub fn job(&self, job_id: &str) -> Result<JobStatusResponse, ImportRejection> {
        self.jobs
            .get(job_id)
            .map(|job| job.to_response())
            .ok_or_else(|| ImportRejection::job_not_found(job_id))
    }

    /// Resume a job waiting for the user (`needs_action`) with
    /// `conflict_policy`, reusing its downloaded asset.
    ///
    /// # Errors
    ///
    /// The policy is not a resolution, the job is unknown or not waiting, or
    /// its downloaded asset is gone.
    pub fn resolve(
        &self,
        job_id: &str,
        conflict_policy: &str,
    ) -> Result<ImportAcceptedResponse, ImportRejection> {
        let policy = match ConflictPolicy::parse_str(conflict_policy) {
            Some(p @ (ConflictPolicy::CloseAndNew | ConflictPolicy::ImportResource)) => p,
            _ => {
                return Err(ImportRejection::bad_request(
                    "invalid_conflict_policy",
                    "conflict_policy must be 'close_and_new' or 'import_resource'",
                ));
            }
        };

        let Some(job) = self.jobs.get(job_id) else {
            return Err(ImportRejection::job_not_found(job_id));
        };

        if job.status != JobStatus::NeedsAction {
            return Err(ImportRejection::new(
                StatusCode::CONFLICT,
                ImportErrorResponse::new(
                    "job_not_awaiting_action",
                    format!("job '{job_id}' is not awaiting conflict resolution"),
                ),
            ));
        }

        let (Some(target), Some(staged)) = (job.target.clone(), job.staged_asset.clone()) else {
            return Err(ImportRejection::new(
                StatusCode::CONFLICT,
                ImportErrorResponse::new(
                    "staged_asset_unavailable",
                    "job cannot be resumed because its staged asset is no longer available",
                ),
            ));
        };

        if !staged.primary_file.is_file() {
            return Err(ImportRejection::new(
                StatusCode::CONFLICT,
                ImportErrorResponse::new(
                    "staged_asset_missing",
                    "staged asset file is no longer present on disk",
                ),
            ));
        }

        let request_id = job.request_id.clone();
        spawn_resolve_job(
            self.jobs.clone(),
            self.host.clone(),
            job_id.to_string(),
            target,
            job.request,
            staged,
            policy,
        );

        Ok(ImportAcceptedResponse {
            job_id: job_id.to_string(),
            request_id,
            status: JobStatus::Running,
            stage: "importing".to_string(),
        })
    }

    fn handle_no_live_instance(
        &self,
        validated: ValidatedImportRequest,
    ) -> Result<ImportAcceptedResponse, ImportRejection> {
        let installed = self.host.installed_hosts();
        let Some(info) = installed
            .into_iter()
            .find(|dcc| dcc.dcc_type == validated.dcc_type && dcc.installed)
        else {
            return Err(ImportRejection::new(
                StatusCode::NOT_FOUND,
                ImportErrorResponse::new(
                    "adapter_not_installed",
                    format!("no {} adapter is installed or running", validated.dcc_type),
                ),
            ));
        };

        if info.per_project {
            let mut err = ImportErrorResponse::new(
                "project_host_not_running",
                format!(
                    "{} is a per-project host and is not currently running; open the target project first",
                    info.display_name
                ),
            );
            err.per_project = Some(true);
            return Err(ImportRejection::new(StatusCode::CONFLICT, err));
        }

        if info.can_auto_launch {
            if !validated.auto_launch_confirmed {
                let mut err = ImportErrorResponse::new(
                    "host_not_running",
                    format!(
                        "{} is installed but not running; confirm auto-launch to start it",
                        info.display_name
                    ),
                );
                err.can_auto_launch = Some(true);
                return Err(ImportRejection::new(StatusCode::CONFLICT, err));
            }

            let request_id = validated.request_id.clone();
            let (job_id, stage) = spawn_auto_launch_import_job(
                self.jobs.clone(),
                self.fetcher.clone(),
                self.host.clone(),
                validated,
            );
            return Ok(ImportAcceptedResponse {
                job_id,
                request_id,
                status: JobStatus::Running,
                stage,
            });
        }

        let mut err = ImportErrorResponse::new(
            "host_not_running",
            format!(
                "{} is installed but not currently running; open it and retry",
                info.display_name
            ),
        );
        err.can_auto_launch = Some(false);
        Err(ImportRejection::new(StatusCode::CONFLICT, err))
    }

    fn admit_target_import(
        &self,
        target: ImportTarget,
        validated: ValidatedImportRequest,
    ) -> ImportAcceptedResponse {
        let request_id = validated.request_id.clone();
        let (job_id, stage) = spawn_import_job(
            self.jobs.clone(),
            self.fetcher.clone(),
            self.host.clone(),
            target,
            validated,
        );
        ImportAcceptedResponse {
            job_id,
            request_id,
            status: JobStatus::Running,
            stage,
        }
    }

    fn validate_import_payload(
        &self,
        raw: &Value,
        surface: &str,
    ) -> Result<ValidatedImportRequest, ImportRejection> {
        let Some(obj) = raw.as_object() else {
            return Err(bad_request(
                "invalid_payload",
                "request body must be a JSON object",
            ));
        };

        for key in obj.keys() {
            if FORBIDDEN_IMPORT_KEYS.contains(&key.as_str()) {
                return Err(bad_request(
                    "forbidden_field",
                    format!("field '{key}' is not permitted on {surface}/import"),
                ));
            }
            if !ALLOWED_IMPORT_KEYS.contains(&key.as_str()) {
                return Err(bad_request(
                    "unknown_field",
                    format!("unknown field '{key}'"),
                ));
            }
        }

        let dcc_type = obj
            .get("dcc_type")
            .and_then(Value::as_str)
            .map(normalize_dcc)
            .filter(|s| is_identifier(s, MAX_IDENTIFIER_LEN))
            .ok_or_else(|| {
                bad_request(
                    "invalid_dcc_type",
                    "dcc_type is required and must be a valid identifier",
                )
            })?;

        let format = obj
            .get("format")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| is_format(s))
            .ok_or_else(|| {
                bad_request(
                    "invalid_format",
                    "format is required and must be a valid asset format",
                )
            })?;

        let url_raw = obj
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| bad_request("missing_url", "url is required"))?;

        if let Err(err) = self.fetcher.validate_url(url_raw) {
            return Err(bad_request(err.error_code(), err.to_string()));
        }

        let request_id = match obj.get("request_id") {
            None | Some(Value::Null) => Uuid::new_v4().to_string(),
            Some(Value::String(s)) => {
                let trimmed = s.trim();
                if trimmed.is_empty()
                    || trimmed.len() > MAX_TEXT_LEN
                    || trimmed.chars().any(char::is_control)
                {
                    return Err(bad_request(
                        "invalid_request_id",
                        "request_id must be 1..=128 printable characters",
                    ));
                }
                trimmed.to_string()
            }
            Some(_) => {
                return Err(bad_request(
                    "invalid_request_id",
                    "request_id must be a string",
                ));
            }
        };

        let instance_id = match obj.get("instance_id") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
            Some(Value::String(_)) => None,
            Some(_) => {
                return Err(bad_request(
                    "invalid_instance_id",
                    "instance_id must be a string",
                ));
            }
        };

        let name = match obj.get("name") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    None
                } else if !is_safe_name(trimmed) {
                    return Err(bad_request(
                        "invalid_name",
                        "name must not contain path separators or traversal sequences",
                    ));
                } else {
                    Some(trimmed.to_string())
                }
            }
            Some(_) => return Err(bad_request("invalid_name", "name must be a string")),
        };

        let animation = match obj.get("animation") {
            None | Some(Value::Null) => None,
            Some(Value::Bool(b)) => Some(*b),
            Some(_) => {
                return Err(bad_request(
                    "invalid_animation",
                    "animation must be a boolean",
                ));
            }
        };

        let frame_rate = match obj.get("frame_rate") {
            None | Some(Value::Null) => None,
            Some(Value::Number(n)) => match n.as_f64().filter(|f| is_frame_rate(*f)) {
                Some(v) => Some(v),
                None => {
                    return Err(bad_request(
                        "invalid_frame_rate",
                        "frame_rate must be a finite number in (0, 240]",
                    ));
                }
            },
            Some(_) => {
                return Err(bad_request(
                    "invalid_frame_rate",
                    "frame_rate must be a number",
                ));
            }
        };

        let sim_ready = match obj.get("sim_ready") {
            None | Some(Value::Null) => None,
            Some(Value::Bool(b)) => Some(Value::Bool(*b)),
            Some(Value::Object(map)) => {
                if map.len() > 32
                    || serde_json::to_string(map)
                        .map(|s| s.len() > 4096)
                        .unwrap_or(true)
                {
                    return Err(bad_request(
                        "invalid_sim_ready",
                        "sim_ready object exceeds maximum allowed size",
                    ));
                }
                Some(Value::Object(map.clone()))
            }
            Some(_) => {
                return Err(bad_request(
                    "invalid_sim_ready",
                    "sim_ready must be a boolean or object",
                ));
            }
        };

        let conflict_policy = match obj.get("conflict_policy") {
            None | Some(Value::Null) => ConflictPolicy::Ask,
            Some(Value::String(s)) => ConflictPolicy::parse_str(s).ok_or_else(|| {
                bad_request(
                    "invalid_conflict_policy",
                    "conflict_policy must be 'ask', 'close_and_new', or 'import_resource'",
                )
            })?,
            Some(_) => {
                return Err(bad_request(
                    "invalid_conflict_policy",
                    "conflict_policy must be a string",
                ));
            }
        };

        let auto_launch_confirmed = match obj.get("auto_launch_confirmed") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => {
                return Err(bad_request(
                    "invalid_auto_launch_confirmed",
                    "auto_launch_confirmed must be a boolean",
                ));
            }
        };

        Ok(ValidatedImportRequest {
            request_id,
            dcc_type,
            instance_id,
            url: url_raw.to_string(),
            format,
            name,
            animation,
            frame_rate,
            sim_ready,
            conflict_policy,
            auto_launch_confirmed,
        })
    }
}

fn bad_request(code: &str, message: impl Into<String>) -> ImportRejection {
    ImportRejection::bad_request(code, message)
}

fn gateway_ui_url(port: u16) -> Option<String> {
    (port != 0).then(|| format!("http://127.0.0.1:{port}/admin"))
}
