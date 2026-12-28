//! The website's own request and response shapes on `/webapp/v1`: the
//! checks of an import request, how its instance is picked, the job and
//! cancel bodies, `legacy_fallback`, non-interactive imports, the routes the
//! website no longer has, and what no response shows.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use serde_json::{Value, json};

use meshy_dcc_cloud::SignIn;
use meshy_dcc_cloud::redeem::{DownloadRefusal, RedeemFailure};
use meshy_dcc_gateway::GatewayState;
use meshy_dcc_gateway::import::testing::{
    ContractFixture, MockAnswer, MockRedeemer, gateway_state, send, ticket,
};
use meshy_dcc_gateway::import::{ConflictPolicy, ImportService, import_routes};
use meshy_dcc_transport::discovery::types::{ServiceEntry, ServiceKey};

use super::api::{LEGACY_FALLBACK_CODES, legacy_fallback};
use super::tests::{browser, loopback_router, read};
use super::{IMPORT_NOT_ENABLED, WebappBridge};

/// The fixture's live instances.
pub(crate) const BLENDER_ID: &str = "11111111-1111-4111-8111-111111111111";
pub(crate) const PAINTER_ID: &str = "22222222-2222-4222-8222-222222222222";
pub(crate) const HOUDINI_A_ID: &str = "33330000-0000-4000-8000-000000000001";

/// The keys an error body may have.
const ERROR_KEYS: [&str; 10] = [
    "status",
    "code",
    "message",
    "retryable",
    "legacy_fallback",
    "candidates",
    "can_auto_launch",
    "command",
    "host_version",
    "adapter_version",
];

/// The keys a job may have.
const JOB_KEYS: [&str; 19] = [
    "job_id",
    "request_id",
    "status",
    "stage",
    "duration_ms",
    "instance_id",
    "account_issue",
    "format",
    "code",
    "message",
    "retryable",
    "legacy_fallback",
    "details",
    "readback",
    "command",
    "supported_formats",
    "available_formats",
    "host_version",
    "adapter_version",
];

/// The HTTP status, `retryable` and `legacy_fallback` of each error code a
/// `/webapp/v1` route answers with at once. `host_not_running` is retryable
/// when Meshy DCC can start the DCC; see [`assert_error`].
fn sync_error(code: &str) -> (u16, bool, bool) {
    match code {
        "invalid_payload"
        | "unknown_field"
        | "forbidden_field"
        | "invalid_dcc_type"
        | "missing_ticket"
        | "invalid_ticket"
        | "invalid_request_id"
        | "invalid_instance_id"
        | "invalid_name"
        | "invalid_auto_launch_confirmed" => (400, false, false),
        "request_id_conflict" => (409, false, false),
        "origin_not_allowed" | "host_not_allowed" => (403, false, false),
        "import_not_enabled" => (403, false, true),
        "instance_not_found" => (404, true, false),
        "ambiguous_instance" => (409, true, false),
        "adapter_not_installed" => (404, false, true),
        "adapter_upgrade_required" | "adapter_capability_invalid" | "core_upgrade_required" => {
            (409, false, true)
        }
        "import_not_supported" | "project_host_not_running" => (409, false, false),
        "host_not_running" => (409, false, false),
        "job_not_found" => (404, false, false),
        "job_not_cancellable" => (409, false, false),
        other => panic!("{other} is not a synchronous error"),
    }
}

/// `body` is the contract's error `code` with its status, `retryable`,
/// `legacy_fallback` and no other keys than the contract's.
#[track_caller]
pub(crate) fn assert_error(status: u16, body: &Value, code: &str) {
    let (http, mut retryable, fallback) = sync_error(code);
    if code == "host_not_running" {
        retryable = body["can_auto_launch"] == true;
        assert!(body["can_auto_launch"].is_boolean(), "{body}");
    }
    assert_eq!(status, http, "{code}: {body}");
    assert_eq!(body["status"], "error", "{body}");
    assert_eq!(body["code"], code, "{body}");
    assert!(body["message"].is_string(), "{body}");
    assert_eq!(body["retryable"], retryable, "{code}: {body}");
    assert_eq!(body["legacy_fallback"], fallback, "{code}: {body}");
    for key in body.as_object().unwrap().keys() {
        assert!(ERROR_KEYS.contains(&key.as_str()), "{key} in {body}");
    }
    assert!(!body.to_string().contains("mdt_"), "{body}");
}

/// A gateway with the website routes on the fixture: Blender, Painter and
/// two Houdini instances live, Maya, Unity, ZBrush and a test host installed.
pub(crate) struct Site {
    pub gs: GatewayState,
    pub fx: ContractFixture,
    pub redeemer: Arc<MockRedeemer>,
    /// The import service under the website routes, as the bridge has it.
    pub service: ImportService,
    pub app: Router,
    _dir: tempfile::TempDir,
}

impl Site {
    pub(crate) async fn start() -> Self {
        Self::start_with(|service| service).await
    }

    /// `adjust` changes the import service before the bridge takes it.
    pub(crate) async fn start_with(adjust: impl FnOnce(ImportService) -> ImportService) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let gs = gateway_state(dir.path());
        let fx = ContractFixture::start(&gs).await;
        let redeemer = MockRedeemer::signed_in();
        let service = adjust(
            fx.import_service(&gs)
                .with_ticket_redeemer(redeemer.clone()),
        );
        let app = loopback_router(
            &gs,
            WebappBridge::new(true).with_import_service(service.clone()),
        );
        Self {
            gs,
            fx,
            redeemer,
            service,
            app,
            _dir: dir,
        }
    }

    /// The website routes with imports `enabled`, on the same jobs.
    pub(crate) fn app(&self, enabled: bool) -> Router {
        loopback_router(
            &self.gs,
            WebappBridge::new(enabled).with_import_service(self.service.clone()),
        )
    }

    pub(crate) async fn import(&self, body: &Value) -> (u16, Value) {
        send(&self.app, Method::POST, "/webapp/v1/import", Some(body)).await
    }

    pub(crate) async fn job(&self, job_id: &str) -> Value {
        let (status, job) = send(
            &self.app,
            Method::GET,
            &format!("/webapp/v1/jobs/{job_id}"),
            None,
        )
        .await;
        assert_eq!(status, 200, "{job}");
        job
    }

    pub(crate) async fn cancel(&self, job_id: &str) -> (u16, Value) {
        send(
            &self.app,
            Method::POST,
            &format!("/webapp/v1/jobs/{job_id}/cancel"),
            None,
        )
        .await
    }

    /// Poll job `job_id` until `done` says so.
    pub(crate) async fn wait(&self, job_id: &str, done: impl Fn(&Value) -> bool) -> Value {
        let give_up = Instant::now() + Duration::from_secs(30);
        loop {
            let job = self.job(job_id).await;
            if done(&job) {
                return job;
            }
            assert!(Instant::now() < give_up, "{job_id}: {job}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    pub(crate) async fn ended(&self, job_id: &str) -> Value {
        self.wait(job_id, |job| job["status"] != "running").await
    }

    pub(crate) async fn in_stage(&self, job_id: &str, stage: &str) -> Value {
        let job = self
            .wait(job_id, |job| {
                job["stage"] == stage || job["status"] != "running"
            })
            .await;
        assert_eq!(job["status"], "running", "{job}");
        assert_eq!(job["stage"], stage, "{job}");
        job
    }

    /// Import ticket `n` into the fixture's Blender; returns the job ID.
    pub(crate) async fn blender(&self, n: u32, name: &str) -> String {
        let (status, accepted) = self
            .import(&json!({
                "request_id": format!("req-{n}"),
                "dcc_type": "blender",
                "instance_id": BLENDER_ID,
                "ticket": ticket(n),
                "name": name,
            }))
            .await;
        assert_eq!(status, 202, "{accepted}");
        accepted["job_id"].as_str().unwrap().to_string()
    }
}

/// An instance registered `age` ago, declaring `capabilities`.
fn live(dcc: &str, id: &str, age: Duration, capabilities: Option<Value>) -> ServiceEntry {
    let mut entry = ServiceEntry::new(dcc, "127.0.0.1", 9);
    entry.instance_id = uuid::Uuid::parse_str(id).unwrap();
    entry.registered_at = SystemTime::now() - age;
    entry.display_name = Some(format!("{dcc} {}", &id[..4]));
    entry.version = Some("1.0".to_string());
    if let Some(capabilities) = capabilities {
        entry.extras.insert("capabilities".into(), capabilities);
    }
    entry
}

fn keys(value: &Value) -> BTreeSet<&str> {
    value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect()
}

/// `legacy_fallback` is `true` for exactly the contract's six codes.
#[test]
fn legacy_fallback_is_true_for_six_codes() {
    assert_eq!(
        LEGACY_FALLBACK_CODES,
        [
            IMPORT_NOT_ENABLED,
            "adapter_not_installed",
            "adapter_upgrade_required",
            "adapter_capability_invalid",
            "core_upgrade_required",
            "host_restart_required",
        ]
    );
    for code in [
        "invalid_payload",
        "unknown_field",
        "forbidden_field",
        "request_id_conflict",
        "origin_not_allowed",
        "host_not_allowed",
        "instance_not_found",
        "ambiguous_instance",
        "import_not_supported",
        "project_host_not_running",
        "host_not_running",
        "job_not_found",
        "job_not_cancellable",
        "launch_failed",
        "launch_timeout",
        "instance_offline",
        "account_not_linked",
        "account_reauth_required",
        "account_mismatch",
        "ticket_expired",
        "no_common_format",
        "animation_not_supported",
        "multiple_animations_not_supported",
        "download_not_allowed",
        "download_failed",
        "invalid_url",
        "file_too_large",
        "blocked_redirect",
        "unsafe_archive",
        "decompression_bomb",
        "asset_format_mismatch",
        "staging_io_error",
        "outcome_unknown",
        "import_failed",
        "readback_empty",
        "project_already_open",
        "cancelled",
        "internal_error",
    ] {
        assert!(!legacy_fallback(code), "{code}");
    }
    for code in LEGACY_FALLBACK_CODES {
        assert!(legacy_fallback(code), "{code}");
    }
}

/// `/import` takes only its own fields: the format, the animation and what
/// to do with an open project are not the website's to send
/// (`unknown_field`); a URL, a path or code to run is refused in every
/// environment (`forbidden_field`); every other field is checked. Nothing
/// starts.
#[tokio::test]
async fn an_import_request_has_only_the_websites_fields() {
    let site = Site::start().await;
    let valid = || json!({"dcc_type": "blender", "ticket": ticket(1)});
    let with = |key: &str, value: Value| {
        let mut body = valid();
        body[key] = value;
        body
    };

    for key in [
        "format",
        "animation",
        "conflict_policy",
        "frame_rate",
        "sim_ready",
        "extra",
    ] {
        let (status, error) = site.import(&with(key, json!("glb"))).await;
        assert_error(status, &error, "unknown_field");
        assert_eq!(error["message"], format!("unknown field '{key}'"), "{key}");
    }
    // A key that could be a secret is not repeated.
    let (status, error) = site.import(&with(&ticket(9), json!(1))).await;
    assert_error(status, &error, "unknown_field");
    assert_eq!(error["message"], "unknown field");

    for key in [
        "url",
        "tool",
        "tool_slug",
        "path",
        "local_path",
        "file_path",
        "script",
        "code",
        "command",
        "arguments",
    ] {
        for value in [json!("https://assets.meshy.ai/a.glb"), Value::Null] {
            let (status, error) = site.import(&with(key, value.clone())).await;
            assert_error(status, &error, "forbidden_field");
            // Also next to a field it does not know.
            let mut body = with(key, value);
            body["format"] = json!("glb");
            let (status, error) = site.import(&body).await;
            assert_error(status, &error, "forbidden_field");
        }
    }

    let long = "x".repeat(129);
    for (body, code) in [
        (json!({"dcc_type": "blender"}), "missing_ticket"),
        (
            json!({"dcc_type": "blender", "ticket": null}),
            "missing_ticket",
        ),
        (with("ticket", json!("mdt_short")), "invalid_ticket"),
        (with("ticket", json!(7)), "invalid_ticket"),
        (
            with("ticket", json!(ticket(1).replace("mdt_", "MDT_"))),
            "invalid_ticket",
        ),
        (json!({"ticket": ticket(1)}), "invalid_dcc_type"),
        (with("dcc_type", json!("../blender")), "invalid_dcc_type"),
        (with("dcc_type", json!(3)), "invalid_dcc_type"),
        (with("request_id", json!(5)), "invalid_request_id"),
        (with("request_id", json!(" ")), "invalid_request_id"),
        (with("request_id", json!(long)), "invalid_request_id"),
        (with("instance_id", json!("abc")), "invalid_instance_id"),
        (with("instance_id", json!(11)), "invalid_instance_id"),
        (with("name", json!("a/b")), "invalid_name"),
        (with("name", json!("..")), "invalid_name"),
        (with("name", json!(5)), "invalid_name"),
        (
            with("auto_launch_confirmed", json!("yes")),
            "invalid_auto_launch_confirmed",
        ),
        (json!([valid()]), "invalid_payload"),
        (json!("not json"), "invalid_payload"),
    ] {
        let (status, error) = site.import(&body).await;
        assert_error(status, &error, code);
    }
    // Not sent as JSON.
    let (status, _, error) = read(
        &site.app,
        Request::builder()
            .method(Method::POST)
            .uri("/webapp/v1/import")
            .header(header::HOST, "127.0.0.1:19765")
            .header(header::CONTENT_TYPE, "text/plain")
            .body(Body::from(valid().to_string()))
            .unwrap(),
    )
    .await;
    assert_error(status.as_u16(), &error, "invalid_payload");

    assert!(site.redeemer.redeemed().is_empty());
    assert!(!site.service.is_busy());
}

/// Each row of the contract's table for picking the instance, through the
/// website's route.
#[tokio::test]
async fn the_instance_is_picked_as_the_table_says() {
    let site = Site::start().await;
    for (id, capabilities) in [
        ("44440000-0000-4000-8000-000000000001", None),
        (
            "44441111-0000-4000-8000-000000000002",
            Some(
                json!({"scene_import": {"version": 1, "skill": "", "tool": "t", "formats": ["glb"]}}),
            ),
        ),
        (
            "44442222-0000-4000-8000-000000000003",
            Some(
                json!({"scene_import": {"version": 2, "skill": "s", "tool": "t", "formats": ["glb"]}}),
            ),
        ),
        (
            "44443333-0000-4000-8000-000000000004",
            Some(json!({"scene_import": false})),
        ),
    ] {
        site.gs
            .registry
            .register(live("c4d", id, Duration::from_secs(120), capabilities))
            .unwrap();
    }
    let mut n = 100;
    let mut import = |dcc: &str, instance: Option<&str>, confirmed: bool| {
        n += 1;
        let mut body = json!({"dcc_type": dcc, "ticket": ticket(n)});
        if let Some(instance) = instance {
            body["instance_id"] = json!(instance);
        }
        if confirmed {
            body["auto_launch_confirmed"] = json!(true);
        }
        body
    };

    // One instance matches: the full ID, the short ID, a unique prefix, or
    // the only live instance.
    for instance in [Some(BLENDER_ID), Some("11111111"), Some("1111"), None] {
        let (status, accepted) = site.import(&import("blender", instance, false)).await;
        assert_eq!(status, 202, "{instance:?}: {accepted}");
        assert_eq!(
            keys(&accepted),
            BTreeSet::from(["job_id", "request_id", "status", "stage"])
        );
        assert_eq!(accepted["status"], "running");
        assert_eq!(accepted["stage"], "downloading");
    }

    let (status, error) = site
        .import(&import("blender", Some("deadbeef"), false))
        .await;
    assert_error(status, &error, "instance_not_found");

    // Several match: a prefix too short, or no ID and two live instances.
    for instance in [Some("3333"), None] {
        let (status, error) = site.import(&import("houdini", instance, false)).await;
        assert_error(status, &error, "ambiguous_instance");
        let candidates = error["candidates"].as_array().unwrap();
        assert_eq!(candidates.len(), 2, "{error}");
        for candidate in candidates {
            assert_eq!(
                keys(candidate),
                BTreeSet::from([
                    "instance_id",
                    "instance_short",
                    "display_name",
                    "host_version",
                    "adapter_version",
                    "status"
                ]),
                "the shape of /status instances: {candidate}"
            );
        }
    }

    // The instance picked cannot import.
    for (id, code, command) in [
        ("44440000", "adapter_upgrade_required", true),
        ("44441111", "adapter_capability_invalid", true),
        ("44442222", "core_upgrade_required", false),
        ("44443333", "import_not_supported", false),
    ] {
        let (status, error) = site.import(&import("c4d", Some(id), false)).await;
        assert_error(status, &error, code);
        // The versions of the instance picked; it registered no connector
        // version.
        assert_eq!(error["host_version"], "1.0", "{error}");
        assert!(error.get("adapter_version").is_none(), "{error}");
        if command {
            let command = error["command"].as_str().unwrap();
            assert!(
                command.starts_with("meshy-dcc install --dcc-type c4d ")
                    && command.ends_with(" --execute"),
                "{error}"
            );
        } else {
            assert!(error.get("command").is_none(), "{error}");
        }
    }

    // Nothing live.
    let (status, error) = site.import(&import("unity", None, true)).await;
    assert_error(status, &error, "project_host_not_running");
    let (status, error) = site.import(&import("maya", None, false)).await;
    assert_error(status, &error, "host_not_running");
    assert_eq!(error["can_auto_launch"], true);
    assert_eq!(error["retryable"], true);
    for confirmed in [false, true] {
        let (status, error) = site.import(&import("zbrush", None, confirmed)).await;
        assert_error(status, &error, "host_not_running");
        assert_eq!(error["can_auto_launch"], false);
    }
    let (status, accepted) = site.import(&import("testhost", None, true)).await;
    assert_eq!(status, 202, "{accepted}");
    assert_eq!(accepted["stage"], "launching_host");
    let (status, error) = site.import(&import("godot", None, false)).await;
    assert_error(status, &error, "adapter_not_installed");
    // No Linux connector is published yet, so there is no command for one.
    #[cfg(not(target_os = "linux"))]
    assert!(
        error["command"]
            .as_str()
            .unwrap()
            .starts_with("meshy-dcc install --dcc-type godot "),
        "{error}"
    );
    let (status, error) = site.import(&import("maxwell", None, false)).await;
    assert_error(status, &error, "adapter_not_installed");
    assert!(error.get("command").is_none(), "{error}");
}

/// The same request ID again is the same import; with another ticket,
/// target or DCC it is a conflict.
#[tokio::test]
async fn a_request_id_names_one_import() {
    let site = Site::start().await;
    site.redeemer
        .answer(&ticket(1), MockAnswer::Url(site.fx.cdn_url("/hero.glb")));
    let body = json!({
        "request_id": "req-same", "dcc_type": "blender", "instance_id": BLENDER_ID,
        "ticket": ticket(1), "name": "Hero"
    });
    let (status, first) = site.import(&body).await;
    assert_eq!(status, 202, "{first}");
    site.ended(first["job_id"].as_str().unwrap()).await;
    let (status, again) = site.import(&body).await;
    assert_eq!(status, 202, "{again}");
    assert_eq!(again["job_id"], first["job_id"]);
    assert_eq!(again["status"], "ok");
    assert_eq!(again["stage"], "completed");
    // The name is not part of it.
    let mut renamed = body.clone();
    renamed["name"] = json!("Other");
    let (status, again) = site.import(&renamed).await;
    assert_eq!(status, 202, "{again}");
    assert_eq!(again["job_id"], first["job_id"]);
    assert_eq!(site.fx.adapter_calls().len(), 1);

    for (key, value) in [
        ("ticket", json!(ticket(2))),
        ("instance_id", json!("11111111")),
        ("dcc_type", json!("houdini")),
    ] {
        let mut changed = body.clone();
        changed[key] = value;
        let (status, error) = site.import(&changed).await;
        assert_error(status, &error, "request_id_conflict");
    }
    assert_eq!(site.redeemer.redeemed(), vec![ticket(1)]);
}

/// The website learns how many animations arrived, and that a connector
/// which would lose some has to be updated, not replaced by the older plugin.
#[tokio::test]
async fn a_job_says_what_became_of_the_animations() {
    let site = Site::start().await;
    let maya = "44440000-0000-4000-8000-000000000001";
    site.fx.register_host(&site.gs, "maya", maya, None);
    for n in 1..=3 {
        site.redeemer.answer(
            &ticket(n),
            MockAnswer::Skinned {
                url: site.fx.cdn_url("/hero.glb"),
                format: "glb".into(),
                animations: vec!["Walking".into(), "Running".into()],
            },
        );
    }
    let all = site.blender(1, "Hero").await;
    let job = site.ended(&all).await;
    assert_eq!(
        job["readback"],
        json!({
            "imported_nodes": ["Hero"], "imported_count": 1, "warnings": [],
            "imported_animations": ["Walking", "Running"],
            "imported_animation_count": 2, "expected_animation_count": 2
        })
    );
    let partial = site.blender(2, "Partial").await;
    let job = site.ended(&partial).await;
    assert_eq!(job["status"], "ok", "{job}");
    assert_eq!(job["readback"]["warnings"][0]["code"], "missing_animations");
    assert_eq!(job["readback"]["imported_animation_count"], 1);
    assert_eq!(job["readback"]["expected_animation_count"], 2);

    let (_, accepted) = site
        .import(&json!({"dcc_type": "maya", "ticket": ticket(3)}))
        .await;
    let job = site.ended(accepted["job_id"].as_str().unwrap()).await;
    assert_eq!(job["code"], "multiple_animations_not_supported", "{job}");
    assert_eq!(job["retryable"], false);
    assert_eq!(job["legacy_fallback"], false);
    assert_eq!(
        job["command"],
        "meshy-dcc install --dcc-type maya --execute"
    );
    assert!(!job.to_string().contains("Walking"), "{job}");
}

/// Every field a job may carry, in the stage or ending it belongs to, and
/// no other.
#[tokio::test]
async fn a_job_carries_the_contracts_fields() {
    let site = Site::start().await;
    let fx = &site.fx;
    let r = &site.redeemer;
    r.answer(
        &ticket(1),
        MockAnswer::Asset {
            url: fx.cdn_url("/bundle.zip"),
            format: "fbx".into(),
            animation: false,
        },
    );
    r.answer(&ticket(2), MockAnswer::Preparing(Duration::from_secs(5)));
    r.answer(
        &ticket(3),
        MockAnswer::Fail(RedeemFailure::NoCommonFormat {
            available_formats: Some(vec!["usdz".into()]),
        }),
    );
    r.answer(
        &ticket(4),
        MockAnswer::Fail(RedeemFailure::DownloadNotAllowed {
            reason: DownloadRefusal::RateLimited,
            retry_after_ms: Some(60_000),
        }),
    );
    r.answer(&ticket(5), MockAnswer::Fail(RedeemFailure::Unavailable));

    let ok = site.blender(1, "Hero").await;
    let preparing = site.blender(2, "Hero").await;
    let no_format = site.blender(3, "Hero").await;
    let refused = site.blender(4, "Hero").await;
    let failed = site.blender(5, "Hero").await;

    let job = site.ended(&ok).await;
    assert_eq!(job["status"], "ok", "{job}");
    assert_eq!(job["stage"], "completed");
    assert_eq!(job["format"], "fbx");
    assert_eq!(job["instance_id"], BLENDER_ID);
    assert_eq!(job["readback"]["imported_nodes"], json!(["Hero"]));
    assert_eq!(job["readback"]["imported_count"], 1);
    assert_eq!(job["readback"]["warnings"], json!([]));
    for absent in ["code", "retryable", "legacy_fallback", "details"] {
        assert!(job.get(absent).is_none(), "{absent}: {job}");
    }

    let job = site.in_stage(&preparing, "preparing").await;
    for absent in ["code", "retryable", "legacy_fallback", "format", "readback"] {
        assert!(job.get(absent).is_none(), "{absent}: {job}");
    }
    let (status, job) = site.cancel(&preparing).await;
    assert_eq!(status, 200, "{job}");

    let job = site.ended(&no_format).await;
    assert_eq!(job["code"], "no_common_format", "{job}");
    assert_eq!(job["retryable"], false);
    assert_eq!(job["legacy_fallback"], false);
    assert_eq!(job["supported_formats"], json!(["glb", "fbx"]));
    assert_eq!(job["available_formats"], json!(["usdz"]));

    let job = site.ended(&refused).await;
    assert_eq!(job["code"], "download_not_allowed", "{job}");
    assert_eq!(
        job["details"],
        json!({"reason": "rate_limited", "retry_after_ms": 60_000})
    );
    assert_eq!(job["retryable"], false);
    assert_eq!(job["legacy_fallback"], false);

    // Two retries, 2 and 5 seconds apart.
    let job = site.ended(&failed).await;
    assert_eq!(job["code"], "download_failed", "{job}");
    assert_eq!(job["details"], json!({"stage": "redeem"}));
    assert_eq!(job["retryable"], true);
    assert_eq!(job["legacy_fallback"], false);

    // Waiting for an account.
    r.set_sign_in(SignIn::SignedOut);
    let waiting = site.blender(6, "Hero").await;
    let job = site.in_stage(&waiting, "awaiting_account").await;
    assert_eq!(job["account_issue"], "account_not_linked");
    site.cancel(&waiting).await;

    // Also before the host it would start is started.
    let (status, accepted) = site
        .import(&json!({
            "request_id": "req-unstarted", "dcc_type": "testhost",
            "ticket": ticket(7), "auto_launch_confirmed": true
        }))
        .await;
    assert_eq!(status, 202, "{accepted}");
    assert_eq!(accepted["stage"], "launching_host");
    let unstarted = accepted["job_id"].as_str().unwrap().to_string();
    let job = site.in_stage(&unstarted, "awaiting_account").await;
    assert_eq!(job["account_issue"], "account_not_linked");
    assert!(job.get("instance_id").is_none(), "{job}");
    let (status, job) = site.cancel(&unstarted).await;
    assert_eq!(status, 200, "{job}");
    assert_eq!(job["code"], "cancelled");
    assert_eq!(job["stage"], "awaiting_account");

    for job_id in [
        &ok, &preparing, &no_format, &refused, &failed, &waiting, &unstarted,
    ] {
        let job = site.job(job_id).await;
        for key in keys(&job) {
            assert!(JOB_KEYS.contains(&key), "{key} in {job}");
        }
        assert!(!job.to_string().contains("mdt_"), "{job}");
    }
}

/// An instance moments after it registered is taken; the job waits for its
/// declaration. One that never declares needs a connector upgrade, which
/// sends the website to its older plugin with the command; one that closes
/// while the job waits ends the job as offline.
#[tokio::test]
async fn an_instance_that_just_registered_is_waited_for() {
    let site = Site::start().await;
    let late = "55550000-0000-4000-8000-000000000001";
    let gone = "55551111-0000-4000-8000-000000000002";
    // Its grace ends in about a second.
    site.gs
        .registry
        .register(live("c4d", late, Duration::from_secs(9), None))
        .unwrap();
    site.gs
        .registry
        .register(live("maya", gone, Duration::from_secs(1), None))
        .unwrap();

    let (_, status) = send(&site.app, Method::GET, "/webapp/v1/status", None).await;
    let entry = status["dccs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|dcc| dcc["dcc_type"] == "c4d")
        .unwrap();
    assert_eq!(entry["action"], "import", "{entry}");
    assert_eq!(entry["instances"][0]["status"], "booting", "{entry}");
    assert_eq!(entry["formats"], Value::Null);

    let mut jobs = Vec::new();
    for (dcc, id, n) in [("c4d", late, 1), ("maya", gone, 2)] {
        let (status, accepted) = site
            .import(&json!({"dcc_type": dcc, "instance_id": id, "ticket": ticket(n)}))
            .await;
        assert_eq!(status, 202, "{accepted}");
        assert_eq!(accepted["stage"], "launching_host");
        jobs.push(accepted["job_id"].as_str().unwrap().to_string());
    }
    site.gs
        .registry
        .deregister(&ServiceKey {
            dcc_type: "maya".into(),
            instance_id: uuid::Uuid::parse_str(gone).unwrap(),
        })
        .unwrap();

    let job = site.ended(&jobs[0]).await;
    assert_eq!(job["code"], "adapter_upgrade_required", "{job}");
    assert_eq!(job["stage"], "launching_host");
    assert_eq!(job["retryable"], false);
    assert_eq!(job["legacy_fallback"], true);
    assert!(
        job["command"]
            .as_str()
            .unwrap()
            .starts_with("meshy-dcc install --dcc-type c4d "),
        "{job}"
    );
    assert_eq!(job["host_version"], "1.0", "{job}");
    let job = site.ended(&jobs[1]).await;
    assert_eq!(job["code"], "instance_offline", "{job}");
    assert_eq!(job["retryable"], true);
    assert_eq!(job["legacy_fallback"], false);
    // It closed before it declared; the job still names its versions.
    assert_eq!(job["details"]["raw_error"], "host:closed_before_declare");
    assert_eq!(job["host_version"], "1.0", "{job}");
    assert!(site.redeemer.redeemed().is_empty());
}

/// Cancelling: a job before its import call ends `cancelled`; an ended job
/// comes back as it is; an import under way is not cancelled; an unknown
/// job is not found; the body is empty or `{}`. Website imports being off
/// does not stop it. Both routes answer within a second.
#[tokio::test]
async fn cancelling_follows_the_table() {
    let site = Site::start().await;
    let fx = &site.fx;
    site.redeemer.answer(&ticket(1), MockAnswer::Hang);
    site.redeemer
        .answer(&ticket(2), MockAnswer::Url(fx.cdn_url("/hero.glb")));
    site.redeemer
        .answer(&ticket(3), MockAnswer::Url(fx.cdn_url("/hero.glb")));
    site.redeemer
        .answer(&ticket(4), MockAnswer::Preparing(Duration::from_secs(5)));

    let hanging = site.blender(1, "Hero").await;
    site.in_stage(&hanging, "downloading").await;
    let started = Instant::now();
    let (status, job) = site.cancel(&hanging).await;
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(status, 200, "{job}");
    assert_eq!(job["status"], "error");
    assert_eq!(job["code"], "cancelled");
    assert_eq!(job["stage"], "downloading");
    assert_eq!(job["retryable"], true);
    assert_eq!(job["legacy_fallback"], false);

    let done = site.blender(2, "Hero").await;
    let ended = site.ended(&done).await;
    assert_eq!(ended["status"], "ok", "{ended}");
    let (status, job) = site.cancel(&done).await;
    assert_eq!(status, 200, "{job}");
    assert_eq!(job["status"], "ok");
    assert_eq!(job["readback"], ended["readback"]);

    // The mock Blender takes three seconds to import `Slow`.
    let slow = site.blender(3, "Slow").await;
    site.in_stage(&slow, "importing").await;
    let (status, error) = site.cancel(&slow).await;
    assert_error(status, &error, "job_not_cancellable");
    assert_eq!(site.ended(&slow).await["status"], "ok");

    let (status, error) = site.cancel("job-unknown").await;
    assert_error(status, &error, "job_not_found");
    let (status, error) = send(&site.app, Method::GET, "/webapp/v1/jobs/job-unknown", None).await;
    assert_error(status, &error, "job_not_found");

    // While website imports are off, and with a body of `{}`.
    let preparing = site.blender(4, "Hero").await;
    site.in_stage(&preparing, "preparing").await;
    let off = site.app(false);
    let path = format!("/webapp/v1/jobs/{preparing}/cancel");
    for body in [json!({"why": "user"}), json!([]), json!("{"), json!(null)] {
        let (status, error) = send(&off, Method::POST, &path, Some(&body)).await;
        assert_error(status, &error, "invalid_payload");
    }
    let (status, _, error) = read(
        &off,
        Request::builder()
            .method(Method::POST)
            .uri(&path)
            .header(header::HOST, "127.0.0.1:19765")
            .header(header::CONTENT_TYPE, "text/plain")
            .body(Body::from("{}"))
            .unwrap(),
    )
    .await;
    assert_error(status.as_u16(), &error, "invalid_payload");
    site.in_stage(&preparing, "preparing").await;
    let started = Instant::now();
    let (status, job) = send(&off, Method::POST, &path, Some(&json!({}))).await;
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(status, 200, "{job}");
    assert_eq!(job["code"], "cancelled");
    assert_eq!(job["stage"], "preparing");
    let started = Instant::now();
    let (status, job) = send(
        &off,
        Method::GET,
        &format!("/webapp/v1/jobs/{preparing}"),
        None,
    )
    .await;
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(status, 200);
    assert_eq!(job["code"], "cancelled");

    // Cancelled jobs ask Meshy no more and leave nothing staged.
    let asked = site.redeemer.redeemed().len();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(site.redeemer.redeemed().len(), asked);
    assert!(
        site.fx.staged_dirs().is_empty(),
        "{:?}",
        site.fx.staged_dirs()
    );
}

/// Nobody answers a question during a website import. Painter with a project
/// open is asked (`ask`) and the job ends with `project_already_open`
/// without waiting; its staged files go. Importing into the open project as
/// a resource instead (`import_resource`) is the one-constant alternative.
/// The management page's import (interactive) still waits for an answer.
#[tokio::test]
async fn a_website_import_never_waits_for_a_decision() {
    let painter = |n: u32| json!({"dcc_type": "substance3d-painter", "instance_id": PAINTER_ID, "ticket": ticket(n), "name": "Orb"});

    let site = Site::start().await;
    site.redeemer
        .answer(&ticket(1), MockAnswer::Url(site.fx.cdn_url("/hero.glb")));
    let (status, accepted) = site.import(&painter(1)).await;
    assert_eq!(status, 202, "{accepted}");
    let job = site.ended(accepted["job_id"].as_str().unwrap()).await;
    assert_eq!(job["status"], "error", "{job}");
    assert_eq!(job["code"], "project_already_open");
    assert_eq!(job["stage"], "importing");
    assert_eq!(job["retryable"], false);
    assert_eq!(job["legacy_fallback"], false);
    // The question the connector asked, and nothing it said.
    assert_eq!(
        job["details"],
        json!({"raw_error": "needs_action:project_already_open"})
    );
    let calls = site.fx.adapter_calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0]["arguments"]["extra"]["conflict_policy"], "ask");
    assert!(
        site.fx.staged_dirs().is_empty(),
        "{:?}",
        site.fx.staged_dirs()
    );
    assert!(!site.service.is_busy());

    // The management page's import of the same model waits for the user.
    let admin_service = site
        .fx
        .import_service(&site.gs)
        .with_ticket_redeemer(site.redeemer.clone());
    let admin = Router::new().nest(
        "/admin/api/imports",
        import_routes(admin_service, "/admin/api/imports", None),
    );
    site.redeemer
        .answer(&ticket(2), MockAnswer::Url(site.fx.cdn_url("/hero.glb")));
    let mut body = painter(2);
    body["conflict_policy"] = json!("ask");
    let (status, accepted) = send(
        &admin,
        Method::POST,
        "/admin/api/imports/import",
        Some(&body),
    )
    .await;
    assert_eq!(status, 202, "{accepted}");
    let path = format!(
        "/admin/api/imports/jobs/{}",
        accepted["job_id"].as_str().unwrap()
    );
    let mut job = Value::Null;
    for _ in 0..500 {
        job = send(&admin, Method::GET, &path, None).await.1;
        if job["status"] != "running" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(job["status"], "needs_action", "{job}");
    assert_eq!(job["code"], "project_already_open");
    assert_eq!(site.fx.staged_dirs().len(), 1, "the staged files are kept");

    // The other choice: import into the open project as a resource.
    let resource = Site::start_with(|service| {
        service.with_non_interactive_policy(ConflictPolicy::ImportResource)
    })
    .await;
    resource.redeemer.answer(
        &ticket(3),
        MockAnswer::Url(resource.fx.cdn_url("/hero.glb")),
    );
    let (status, accepted) = resource.import(&painter(3)).await;
    assert_eq!(status, 202, "{accepted}");
    let job = resource.ended(accepted["job_id"].as_str().unwrap()).await;
    assert_eq!(job["status"], "ok", "{job}");
    assert_eq!(job["readback"]["imported_nodes"], json!(["Material_01"]));
    let calls = resource.fx.adapter_calls();
    assert_eq!(
        calls[0]["arguments"]["extra"]["conflict_policy"],
        "import_resource"
    );
}

/// `/webapp/v1/targets`, `/webapp/v1/jobs/{job_id}/resolve` and
/// `/webapp/v1/account/link` are gone, with website imports on or off.
#[tokio::test]
async fn the_removed_routes_are_not_found() {
    let site = Site::start().await;
    site.redeemer.answer(&ticket(1), MockAnswer::Hang);
    let job_id = site.blender(1, "Hero").await;
    let creds = tempfile::tempdir().unwrap();
    let account = super::tests::signed_out_account(creds.path());
    for enabled in [true, false] {
        let app = loopback_router(
            &site.gs,
            WebappBridge::new(enabled)
                .with_import_service(site.service.clone())
                .with_account(account.clone()),
        );
        for (method, uri, body) in [
            (Method::GET, "/webapp/v1/targets".to_string(), ""),
            (
                Method::POST,
                format!("/webapp/v1/jobs/{job_id}/resolve"),
                r#"{"conflict_policy":"cancel"}"#,
            ),
            (
                Method::POST,
                "/webapp/v1/account/link".to_string(),
                r#"{"region":"global"}"#,
            ),
        ] {
            for origin in [None, Some("https://www.meshy.ai")] {
                let mut request = browser(method.clone(), &uri, origin.unwrap_or("x"), body);
                if origin.is_none() {
                    request.headers_mut().remove(header::ORIGIN);
                }
                let (status, headers, answer) = read(&app, request).await;
                // The path is no longer the website's, so with the website's
                // origin the gateway's own origin check answers first.
                let expected = if origin.is_some() {
                    StatusCode::FORBIDDEN
                } else {
                    StatusCode::NOT_FOUND
                };
                assert_eq!(
                    status, expected,
                    "enabled={enabled} {method} {uri} {origin:?}: {answer}"
                );
                assert!(
                    !headers.contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN),
                    "{uri}: {headers:?}"
                );
            }
        }
    }
    assert!(!account.link_pending(), "a sign-in was started");
    let job = site.job(&job_id).await;
    assert_eq!(job["status"], "running", "{job}");
    site.cancel(&job_id).await;
}

/// No website response shows a ticket, the address a ticket was redeemed
/// for, or a staged path; the fields that are new to the website carry only
/// codes and format names.
#[tokio::test]
async fn website_responses_show_no_ticket_or_address() {
    let site = Site::start().await;
    let fx = &site.fx;
    let r = &site.redeemer;
    let answers = [
        MockAnswer::Asset {
            url: fx.cdn_url("/bundle.zip"),
            format: "fbx".into(),
            animation: false,
        },
        MockAnswer::Preparing(Duration::from_secs(5)),
        MockAnswer::Fail(RedeemFailure::NoCommonFormat {
            available_formats: Some(vec!["usdz".into(), "obj".into()]),
        }),
        MockAnswer::Fail(RedeemFailure::DownloadNotAllowed {
            reason: DownloadRefusal::QuotaExhausted,
            retry_after_ms: None,
        }),
        MockAnswer::Fail(RedeemFailure::AccountMismatch),
        MockAnswer::Fail(RedeemFailure::TicketExpired),
        MockAnswer::Url(fx.cdn_url("/redirect.glb")),
        MockAnswer::Url(fx.cdn_url("/traversal.zip")),
    ];
    let mut bodies = Vec::new();
    let mut jobs = Vec::new();
    for (n, answer) in (1..).zip(answers) {
        r.answer(&ticket(n), answer);
        jobs.push(site.blender(n, "Hero").await);
    }
    r.answer(&ticket(20), MockAnswer::Url(fx.cdn_url("/hero.glb")));
    let (_, accepted) = site
        .import(&json!({"dcc_type": "substance3d-painter", "ticket": ticket(20)}))
        .await;
    jobs.push(accepted["job_id"].as_str().unwrap().to_string());
    bodies.push(accepted);

    site.in_stage(&jobs[1], "preparing").await;
    site.in_stage(&jobs[4], "awaiting_account").await;
    bodies.push(site.job(&jobs[1]).await);
    bodies.push(site.job(&jobs[4]).await);
    for job_id in [&jobs[1], &jobs[4]] {
        bodies.push(site.cancel(job_id).await.1);
    }
    for job_id in &jobs {
        bodies.push(site.ended(job_id).await);
    }
    // Refusals of requests that carry a ticket.
    for body in [
        json!({"dcc_type": "blender", "ticket": ticket(1), "format": "glb"}),
        json!({"dcc_type": "blender", "ticket": ticket(1), "url": fx.cdn_url("/hero.glb")}),
        json!({"dcc_type": "blender", "ticket": format!("{}!", ticket(1))}),
        json!({"dcc_type": "houdini", "ticket": ticket(1)}),
        json!({"dcc_type": "maya", "ticket": ticket(1)}),
        json!({"request_id": "req-1", "dcc_type": "blender", "ticket": ticket(30)}),
    ] {
        bodies.push(site.import(&body).await.1);
    }

    let staging = fx.staged_dirs();
    for body in &bodies {
        let text = body.to_string();
        for secret in [
            "mdt_",
            "127.0.0.1",
            "hero.glb",
            "bundle.zip",
            "redirect.glb",
            "traversal.zip",
            "http",
        ] {
            assert!(!text.contains(secret), "{secret} in {text}");
        }
        for dir in &staging {
            assert!(!text.contains(&dir.display().to_string()), "{text}");
        }
        if let Some(fallback) = body.get("legacy_fallback") {
            assert!(fallback.is_boolean(), "{body}");
        }
        if let Some(issue) = body.get("account_issue") {
            assert!(
                [
                    "account_not_linked",
                    "account_reauth_required",
                    "account_mismatch"
                ]
                .contains(&issue.as_str().unwrap()),
                "{body}"
            );
        }
        if let Some(reason) = body.pointer("/details/reason") {
            assert!(
                [
                    "quota_exhausted",
                    "paywall",
                    "moderation",
                    "not_found",
                    "rate_limited",
                    "other"
                ]
                .contains(&reason.as_str().unwrap()),
                "{body}"
            );
        }
        let format_name = |value: &Value| {
            value.as_str().is_some_and(|f| {
                !f.is_empty()
                    && f.len() <= 16
                    && f.bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            })
        };
        if let Some(format) = body.get("format") {
            assert!(format_name(format), "{body}");
        }
        for key in ["supported_formats", "available_formats"] {
            if let Some(list) = body.get(key) {
                assert!(list.as_array().unwrap().iter().all(format_name), "{body}");
            }
        }
    }
    let codes: BTreeSet<_> = bodies
        .iter()
        .filter_map(|body| body["code"].as_str())
        .collect();
    for code in [
        "cancelled",
        "no_common_format",
        "download_not_allowed",
        "ticket_expired",
        "blocked_redirect",
        "unsafe_archive",
        "project_already_open",
        "unknown_field",
        "forbidden_field",
        "invalid_ticket",
        "ambiguous_instance",
        "host_not_running",
        "request_id_conflict",
    ] {
        assert!(codes.contains(code), "{code} not reached: {codes:?}");
    }
}
