//! `GET /webapp/v1/status` through the gateway's loopback mount: the
//! protocol 3 shape, the per-DCC conclusion, the connector's formats, the
//! commands shown to users, the local account and the time it takes.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

use axum::http::Method;
use serde_json::{Value, json};

use meshy_dcc_gateway::account::{AccountConfig, GatewayAccount, Region};
use meshy_dcc_gateway::import::testing::{gateway_state, send};
use meshy_dcc_gateway::import::{
    AssetFetcher, GatewayImportHost, ImportService, InstallCommand, InstalledDccInfo,
};
use meshy_dcc_transport::discovery::types::{ServiceEntry, ServiceStatus};

use super::WebappBridge;
use super::tests::loopback_router;

/// The local state `/status` reads: website imports on or off, live
/// instances, installed connectors and the connectors this system can
/// install.
#[derive(Clone)]
struct Scenario {
    enabled: bool,
    instances: Vec<ServiceEntry>,
    installed: Vec<InstalledDccInfo>,
    catalog: Vec<InstallCommand>,
}

impl Scenario {
    fn on() -> Self {
        Self {
            enabled: true,
            instances: Vec::new(),
            installed: Vec::new(),
            catalog: Vec::new(),
        }
    }

    fn off() -> Self {
        Self {
            enabled: false,
            ..Self::on()
        }
    }

    fn live(mut self, entry: ServiceEntry) -> Self {
        self.instances.push(entry);
        self
    }

    fn installed(mut self, dcc: &str, per_project: bool, can_auto_launch: bool) -> Self {
        self.installed.push(InstalledDccInfo {
            dcc_type: dcc.to_string(),
            display_name: dcc.to_string(),
            adapter_version: Some("0.1.3".to_string()),
            per_project,
            can_auto_launch,
            installed: true,
        });
        self
    }

    fn published(mut self, dcc: &str, per_project: bool) -> Self {
        self.catalog.push(published(dcc, per_project));
        self
    }

    /// `/webapp/v1` over this state (download URLs accepted), and the
    /// directories it lives in.
    fn app(&self) -> (axum::Router, [tempfile::TempDir; 3]) {
        let dirs = [(); 3].map(|()| tempfile::tempdir().unwrap());
        let [dir, staging, creds] = &dirs;
        let gs = gateway_state(dir.path());
        for entry in &self.instances {
            gs.registry.register(entry.clone()).unwrap();
        }
        let installed = self.installed.clone();
        let host = GatewayImportHost::new(gs.clone())
            .with_installed_hosts(Arc::new(move || installed.clone()));
        let service = ImportService::new(Arc::new(host), offline_fetcher(staging.path()));
        let app = loopback_router(
            &gs,
            WebappBridge::new(self.enabled)
                .allowing_urls(true)
                .with_import_service(service)
                .with_account(account_at(creds.path()))
                .with_installable_connectors(self.catalog.clone()),
        );
        (app, dirs)
    }

    /// The `/status` body.
    async fn status(&self) -> Value {
        let (app, _dirs) = self.app();
        let (status, body) = send(&app, Method::GET, "/webapp/v1/status", None).await;
        assert_eq!(status, 200, "{body}");
        body
    }
}

fn published(dcc: &str, per_project: bool) -> InstallCommand {
    let project = if per_project {
        " --project <project-folder>"
    } else {
        ""
    };
    InstallCommand {
        dcc_type: dcc.to_string(),
        per_project,
        install_command: format!("meshy-dcc install --dcc-type {dcc}{project} --execute"),
    }
}

/// A fetcher that never downloads: nothing on the loopback test CDN.
fn offline_fetcher(staging: &std::path::Path) -> AssetFetcher {
    AssetFetcher::for_loopback_test(
        vec!["127.0.0.1".to_string()],
        Some(vec![9]),
        staging.to_path_buf(),
        1024,
        1024,
    )
}

/// An account with its credentials in `dir`; ignores `MESHY_API_KEY`.
fn account_at(dir: &std::path::Path) -> GatewayAccount {
    GatewayAccount::new(AccountConfig {
        token_store_dir: Some(dir.to_path_buf()),
        disable_env_api_key: true,
        ..AccountConfig::default()
    })
}

/// A live instance of `dcc` registered long enough ago that a missing
/// declaration is final.
fn live(dcc: &str, id: &str, capabilities: Option<Value>) -> ServiceEntry {
    let mut entry = ServiceEntry::new(dcc, "127.0.0.1", 9);
    entry.registered_at = SystemTime::now() - Duration::from_secs(120);
    entry.instance_id = uuid::Uuid::parse_str(id).unwrap();
    entry.version = Some("4.5.1".to_string());
    entry.display_name = Some(format!("{dcc} ({id})"));
    if let Some(capabilities) = capabilities {
        entry.extras.insert("capabilities".into(), capabilities);
    }
    entry
}

/// A live instance that registered just now and has not declared yet.
fn just_registered(dcc: &str, id: &str) -> ServiceEntry {
    let mut entry = live(dcc, id, None);
    entry.registered_at = SystemTime::now();
    entry
}

fn declares(formats: &[&str], accepts_animation: bool) -> Option<Value> {
    Some(json!({"scene_import": {
        "version": 1,
        "skill": "x-import-to-scene",
        "tool": "x_import_to_scene__import_to_scene",
        "formats": formats,
        "accepts_animation": accepts_animation
    }}))
}

fn invalid_declaration() -> Option<Value> {
    Some(json!({"scene_import": {"version": 1, "skill": "", "tool": "t", "formats": ["glb"]}}))
}

fn newer_declaration() -> Option<Value> {
    Some(json!({"scene_import": {
        "version": 2, "skill": "s", "tool": "t", "formats": ["glb"]
    }}))
}

fn no_import() -> Option<Value> {
    Some(json!({"scene_import": false}))
}

const ID_A: &str = "aaaaaaaa-0000-4000-8000-000000000001";
const ID_B: &str = "bbbbbbbb-0000-4000-8000-000000000002";
const ID_C: &str = "cccccccc-0000-4000-8000-000000000003";

fn entry_of<'a>(body: &'a Value, dcc_type: &str) -> Option<&'a Value> {
    body["dccs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|dcc| dcc["dcc_type"] == dcc_type)
}

fn instance_ids(dcc: &Value) -> Vec<&str> {
    dcc["instances"]
        .as_array()
        .unwrap()
        .iter()
        .map(|instance| instance["instance_id"].as_str().unwrap())
        .collect()
}

fn keys(value: &Value) -> Vec<&str> {
    let mut keys: Vec<&str> = value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    keys
}

/// `protocol_version` 3, `core_version`, `account_connected` and `dccs`, and
/// nothing of the protocol 2 response.
#[tokio::test]
async fn status_has_the_protocol_3_shape() {
    let body = Scenario::on()
        .live(live("blender", ID_A, declares(&["glb"], true)))
        .live(just_registered("blender", ID_B))
        .installed("maya", false, true)
        .published("3dsmax", false)
        .status()
        .await;
    assert_eq!(
        keys(&body),
        [
            "account_connected",
            "core_version",
            "dccs",
            "protocol_version"
        ]
    );
    assert_eq!(body["protocol_version"], 3);
    assert_eq!(body["core_version"], "0.2.4");
    assert_eq!(body["account_connected"], false);
    let dccs = body["dccs"].as_array().unwrap();
    assert_eq!(dccs.len(), 3, "{body}");
    for dcc in dccs {
        assert_eq!(
            keys(dcc),
            [
                "accepts_animation",
                "action",
                "command",
                "dcc_type",
                "display_name",
                "formats",
                "instances",
                "reason"
            ],
            "{dcc}"
        );
    }
    let blender = entry_of(&body, "blender").unwrap();
    assert_eq!(blender["display_name"], "Blender");
    assert_eq!(
        entry_of(&body, "3dsmax").unwrap()["display_name"],
        "3ds Max"
    );
    for instance in blender["instances"].as_array().unwrap() {
        // No `accepts_animation` per instance any more.
        assert_eq!(
            keys(instance),
            [
                "display_name",
                "host_version",
                "instance_id",
                "instance_short",
                "status"
            ],
            "{instance}"
        );
    }
}

/// What one table row expects for its DCC.
struct Expected {
    action: &'static str,
    reason: Option<&'static str>,
    command: Option<&'static str>,
    instances: &'static [&'static str],
}

const fn expect(
    action: &'static str,
    reason: Option<&'static str>,
    command: Option<&'static str>,
    instances: &'static [&'static str],
) -> Expected {
    Expected {
        action,
        reason,
        command,
        instances,
    }
}

async fn check(name: &str, scenario: &Scenario, dcc_type: &str, expected: Option<&Expected>) {
    let body = scenario.status().await;
    let entry = entry_of(&body, dcc_type);
    let Some(expected) = expected else {
        assert!(entry.is_none(), "{name}: {dcc_type} is listed: {body}");
        return;
    };
    let entry = entry.unwrap_or_else(|| panic!("{name}: {dcc_type} missing: {body}"));
    assert_eq!(entry["action"], expected.action, "{name}: {entry}");
    assert_eq!(entry["reason"], json!(expected.reason), "{name}: {entry}");
    assert_eq!(entry["command"], json!(expected.command), "{name}: {entry}");
    assert_eq!(instance_ids(entry), expected.instances, "{name}: {entry}");
}

/// The five steps of the conclusion, in order; the first that applies wins.
#[tokio::test]
async fn each_step_of_the_conclusion() {
    let blender_import = || live("blender", ID_A, declares(&["glb", "fbx"], true));
    let off = Scenario::off()
        .live(blender_import())
        .live(live("maya", ID_B, None))
        .installed("houdini", false, true)
        .installed("unity", true, false)
        .published("3dsmax", false)
        .published("houdini", false);
    let not_enabled = expect("legacy", Some("import_not_enabled"), None, &[]);
    let rows: Vec<(&str, Scenario, &str, Option<Expected>)> = vec![
        // 1. Website imports are off: every DCC, whatever its state.
        ("1/off-live", off.clone(), "blender", Some(not_enabled)),
        (
            "1/off-old-connector",
            off.clone(),
            "maya",
            Some(expect("legacy", Some("import_not_enabled"), None, &[])),
        ),
        (
            "1/off-installed",
            off.clone(),
            "houdini",
            Some(expect("legacy", Some("import_not_enabled"), None, &[])),
        ),
        (
            "1/off-project",
            off.clone(),
            "unity",
            Some(expect("legacy", Some("import_not_enabled"), None, &[])),
        ),
        (
            "1/off-not-installed",
            off,
            "3dsmax",
            Some(expect("legacy", Some("import_not_enabled"), None, &[])),
        ),
        // 2. A live instance that imports, or one still in its grace period.
        (
            "2/declared",
            Scenario::on()
                .live(blender_import())
                .installed("blender", false, true),
            "blender",
            Some(expect("import", None, None, &[ID_A])),
        ),
        (
            "2/registering",
            Scenario::on().live(just_registered("blender", ID_A)),
            "blender",
            Some(expect("import", None, None, &[ID_A])),
        ),
        (
            "2/only-the-instances-that-import",
            Scenario::on()
                .live(blender_import())
                .live(live("blender", ID_B, None))
                .live(live("blender", ID_C, no_import())),
            "blender",
            Some(expect("import", None, None, &[ID_A])),
        ),
        // 3. Live instances, none of which imports.
        (
            "3/old-connector",
            Scenario::on()
                .live(live("maya", ID_A, None))
                .installed("maya", false, true),
            "maya",
            Some(expect(
                "legacy",
                Some("adapter_upgrade_required"),
                Some("meshy-dcc install --dcc-type maya --execute"),
                &[],
            )),
        ),
        (
            "3/invalid-declaration",
            Scenario::on().live(live("maya", ID_A, invalid_declaration())),
            "maya",
            Some(expect(
                "legacy",
                Some("adapter_capability_invalid"),
                Some("meshy-dcc install --dcc-type maya --execute"),
                &[],
            )),
        ),
        (
            "3/newer-connector",
            Scenario::on().live(live("maya", ID_A, newer_declaration())),
            "maya",
            Some(expect("legacy", Some("core_upgrade_required"), None, &[])),
        ),
        (
            "3/per-project-old-connector",
            Scenario::on()
                .live(live("unity", ID_A, None))
                .published("unity", true),
            "unity",
            Some(expect(
                "legacy",
                Some("adapter_upgrade_required"),
                Some("meshy-dcc install --dcc-type unity --project <project-folder> --execute"),
                &[],
            )),
        ),
        (
            "3/does-not-import",
            Scenario::on()
                .live(live("openscad", ID_A, no_import()))
                .installed("openscad", true, false)
                .published("openscad", true),
            "openscad",
            None,
        ),
        // 4. No live instance, installed.
        (
            "4/per-project",
            Scenario::on()
                .installed("unity", true, false)
                .published("unity", true),
            "unity",
            Some(expect("open", Some("project_host_not_running"), None, &[])),
        ),
        (
            "4/launchable",
            Scenario::on()
                .installed("houdini", false, true)
                .published("houdini", false),
            "houdini",
            Some(expect("launch", Some("host_not_running"), None, &[])),
        ),
        (
            "4/not-launchable",
            Scenario::on().installed("zbrush", false, false),
            "zbrush",
            Some(expect("open", Some("host_not_running"), None, &[])),
        ),
        // 5. Not installed.
        (
            "5/not-installed",
            Scenario::on().published("3dsmax", false),
            "3dsmax",
            Some(expect(
                "legacy",
                Some("adapter_not_installed"),
                Some("meshy-dcc install --dcc-type 3dsmax --execute"),
                &[],
            )),
        ),
        (
            "5/not-installed-per-project",
            Scenario::on().published("godot", true),
            "godot",
            Some(expect(
                "legacy",
                Some("adapter_not_installed"),
                Some("meshy-dcc install --dcc-type godot --project <project-folder> --execute"),
                &[],
            )),
        ),
    ];
    for (name, scenario, dcc_type, expected) in &rows {
        check(name, scenario, dcc_type, expected.as_ref()).await;
    }
}

/// Live instances that cannot import: the first of `core_upgrade_required`,
/// `adapter_capability_invalid`, `adapter_upgrade_required` among them; a
/// DCC whose instances all decline imports is not listed.
#[tokio::test]
async fn legacy_reasons_follow_their_priority() {
    let upgrade = || live("maya", ID_A, None);
    let invalid = || live("maya", ID_B, invalid_declaration());
    let newer = || live("maya", ID_C, newer_declaration());
    let declines = |id| live("maya", id, no_import());
    let maya = "meshy-dcc install --dcc-type maya --execute";
    let rows: Vec<(&str, Scenario, Option<Expected>)> = vec![
        (
            "all three",
            Scenario::on().live(upgrade()).live(invalid()).live(newer()),
            Some(expect("legacy", Some("core_upgrade_required"), None, &[])),
        ),
        (
            "invalid before upgrade",
            Scenario::on().live(upgrade()).live(invalid()),
            Some(expect(
                "legacy",
                Some("adapter_capability_invalid"),
                Some(maya),
                &[],
            )),
        ),
        (
            "newer before upgrade",
            Scenario::on().live(upgrade()).live(newer()),
            Some(expect("legacy", Some("core_upgrade_required"), None, &[])),
        ),
        (
            "declining instances do not count",
            Scenario::on().live(upgrade()).live(declines(ID_B)),
            Some(expect(
                "legacy",
                Some("adapter_upgrade_required"),
                Some(maya),
                &[],
            )),
        ),
        (
            "declining and invalid",
            Scenario::on().live(declines(ID_A)).live(invalid()),
            Some(expect(
                "legacy",
                Some("adapter_capability_invalid"),
                Some(maya),
                &[],
            )),
        ),
        (
            "all decline",
            Scenario::on()
                .live(declines(ID_A))
                .live(declines(ID_B))
                .installed("maya", false, true)
                .published("maya", false),
            None,
        ),
    ];
    for (name, scenario, expected) in &rows {
        check(name, scenario, "maya", expected.as_ref()).await;
    }
}

/// `formats` and `accepts_animation` come from the declarations of the
/// instances listed for import, only when every one of them has declared and
/// they all agree.
#[tokio::test]
async fn formats_need_one_declaration_from_every_listed_instance() {
    let blender =
        |id, formats: &[&str], animation| live("blender", id, declares(formats, animation));
    let rows: Vec<(&str, Scenario, Value, Value)> = vec![
        (
            "every instance declares the same",
            Scenario::on()
                .live(blender(ID_A, &[" GLB", "fbx", "glb", "OBJ "], true))
                .live(blender(ID_B, &["glb", "FBX", "obj"], true))
                // Declines imports: not listed, not counted.
                .live(live("blender", ID_C, no_import())),
            json!(["glb", "fbx", "obj"]),
            json!(true),
        ),
        (
            "not import",
            Scenario::on().live(live("blender", ID_A, None)),
            Value::Null,
            Value::Null,
        ),
        (
            "an instance still registering",
            Scenario::on()
                .live(blender(ID_A, &["glb"], true))
                .live(just_registered("blender", ID_B)),
            Value::Null,
            Value::Null,
        ),
        (
            "different formats",
            Scenario::on()
                .live(blender(ID_A, &["glb", "fbx"], true))
                .live(blender(ID_B, &["fbx", "glb"], true)),
            Value::Null,
            Value::Null,
        ),
        (
            "different animation",
            Scenario::on()
                .live(blender(ID_A, &["glb"], true))
                .live(blender(ID_B, &["glb"], false)),
            Value::Null,
            Value::Null,
        ),
        (
            "no instance",
            Scenario::on()
                .installed("blender", false, true)
                .published("blender", false),
            Value::Null,
            Value::Null,
        ),
    ];
    for (name, scenario, formats, animation) in rows {
        let body = scenario.status().await;
        let entry = entry_of(&body, "blender").unwrap_or_else(|| panic!("{name}: {body}"));
        assert_eq!(entry["formats"], formats, "{name}: {entry}");
        assert_eq!(entry["accepts_animation"], animation, "{name}: {entry}");
    }
}

/// Every command matches the pattern the website accepts, and names the
/// entry's own `dcc_type`; a DCC type no command can carry gets none.
#[tokio::test]
async fn commands_match_the_contract_pattern_and_name_their_dcc() {
    let pattern = regex::Regex::new(
        r"^meshy-dcc install --dcc-type [a-z0-9_-]+( --project <project-folder>)? --execute$",
    )
    .unwrap();
    let mut scenario = Scenario::on()
        // Spelled differently by the connector and by the catalog.
        .live(live("Substance3D-Painter", ID_A, None))
        // A DCC type that no command can carry.
        .live(live("My Host", ID_B, None))
        .live(live("material-maker", ID_C, invalid_declaration()));
    for (dcc, per_project) in [
        ("3dsmax", false),
        ("blender", false),
        ("freecad", true),
        ("material-maker", true),
        ("openusd", true),
        ("roblox", true),
        ("substance3d_painter", false),
        ("touchdesigner", false),
        ("unity", true),
        ("unreal", true),
    ] {
        scenario = scenario.published(dcc, per_project);
    }
    let body = scenario.status().await;
    let dccs = body["dccs"].as_array().unwrap();
    let types: Vec<&str> = dccs
        .iter()
        .map(|dcc| dcc["dcc_type"].as_str().unwrap())
        .collect();
    let mut sorted = types.clone();
    sorted.sort_unstable();
    assert_eq!(types, sorted, "sorted by dcc_type");
    assert_eq!(
        types.iter().filter(|t| t.contains("painter")).count(),
        1,
        "one entry per DCC: {types:?}"
    );
    for dcc in dccs {
        let Some(command) = dcc["command"].as_str() else {
            continue;
        };
        assert!(pattern.is_match(command), "{command}");
        let named = command
            .strip_prefix("meshy-dcc install --dcc-type ")
            .and_then(|rest| rest.split(' ').next())
            .unwrap();
        assert_eq!(named, dcc["dcc_type"], "{dcc}");
    }
    let command = |dcc_type: &str| entry_of(&body, dcc_type).unwrap()["command"].clone();
    assert_eq!(
        command("3dsmax"),
        "meshy-dcc install --dcc-type 3dsmax --execute"
    );
    assert_eq!(
        command("substance3d_painter"),
        "meshy-dcc install --dcc-type substance3d_painter --execute"
    );
    assert_eq!(
        entry_of(&body, "substance3d_painter").unwrap()["reason"],
        "adapter_upgrade_required"
    );
    assert_eq!(
        command("material-maker"),
        "meshy-dcc install --dcc-type material-maker --project <project-folder> --execute"
    );
    let unnamed = entry_of(&body, "my host").unwrap();
    assert_eq!(unnamed["reason"], "adapter_upgrade_required");
    assert_eq!(unnamed["command"], Value::Null);
}

/// The `dcc_type` of an entry is one `/import` takes for that DCC, however
/// the connector and its install spell it.
#[tokio::test]
async fn an_entrys_dcc_type_is_what_import_takes() {
    let import = |dcc_type: &Value, instance_id: Option<&str>| {
        let mut body = json!({
            "dcc_type": dcc_type,
            "url": "http://127.0.0.1:9/model.glb",
            "format": "glb"
        });
        if let Some(id) = instance_id {
            body["instance_id"] = json!(id);
        }
        body
    };

    // Running, registered as `Substance3D-Painter`.
    let running = Scenario::on()
        .live(live(
            "Substance3D-Painter",
            ID_A,
            declares(&["glb", "fbx"], false),
        ))
        .published("substance3d_painter", false);
    let (app, _dirs) = running.app();
    let (_, body) = send(&app, Method::GET, "/webapp/v1/status", None).await;
    let entry = entry_of(&body, "substance3d_painter").unwrap().clone();
    assert_eq!(entry["action"], "import", "{entry}");
    let (status, accepted) = send(
        &app,
        Method::POST,
        "/webapp/v1/import",
        Some(&import(&entry["dcc_type"], Some(ID_A))),
    )
    .await;
    assert_eq!(status, 202, "{accepted}");
    let (status, accepted) = send(
        &app,
        Method::POST,
        "/webapp/v1/import",
        Some(&import(&entry["dcc_type"], None)),
    )
    .await;
    assert_eq!(status, 202, "{accepted}");

    // Installed as `substance3d-painter`, not running.
    let installed = Scenario::on()
        .installed("substance3d-painter", false, true)
        .published("substance3d_painter", false);
    let (app, _dirs) = installed.app();
    let (_, body) = send(&app, Method::GET, "/webapp/v1/status", None).await;
    let entry = entry_of(&body, "substance3d_painter").unwrap().clone();
    assert_eq!(entry["action"], "launch", "{entry}");
    let (status, error) = send(
        &app,
        Method::POST,
        "/webapp/v1/import",
        Some(&import(&entry["dcc_type"], None)),
    )
    .await;
    assert_eq!(status, 409, "{error}");
    assert_eq!(error["code"], "host_not_running", "{error}");
    assert_eq!(error["can_auto_launch"], true, "{error}");
}

const USER: &str = "3f2c9d0e-8a7b-4c1d-9e2f-3a4b5c6d7e8f";

fn credentials(issuer: &str) -> meshy_dcc_cloud::StoredCredentials {
    meshy_dcc_cloud::StoredCredentials {
        region: Region::Global,
        issuer: issuer.to_string(),
        mcp_resource: format!("{issuer}/mcp"),
        client_id: "meshy-dcc".to_string(),
        access_token: "access-SECRET".to_string(),
        refresh_token: Some("refresh-SECRET".to_string()),
        token_type: "Bearer".to_string(),
        scope: None,
        // Long expired: a refresh would be due.
        expires_at: 1,
        generation: 1,
        updated_at: 1,
        user_id: Some(USER.to_string()),
        token_endpoint: None,
    }
}

/// `account_connected` is whether the credential file holds a sign-in (an
/// expired access token counts); nothing else about the account is shown.
#[tokio::test]
async fn account_connected_reads_the_credential_file() {
    let dir = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let creds = tempfile::tempdir().unwrap();
    let account = account_at(creds.path());
    let app = loopback_router(&gs, WebappBridge::new(true).with_account(account.clone()));
    let connected = async || {
        let (status, body) = send(&app, Method::GET, "/webapp/v1/status", None).await;
        assert_eq!(status, 200, "{body}");
        for hidden in ["SECRET", USER, "fingerprint", "acct1_", "region"] {
            assert!(!body.to_string().contains(hidden), "{hidden}: {body}");
        }
        body["account_connected"].clone()
    };

    assert_eq!(connected().await, false);
    let store = account.token_store();
    store.save(&credentials("https://api.meshy.ai")).unwrap();
    assert_eq!(connected().await, true);
    let marker = meshy_dcc_cloud::ReauthMarker {
        reauth_required: true,
        region: Region::Global,
        user_id: Some(USER.to_string()),
        generation: 2,
    };
    std::fs::write(store.auth_path(), serde_json::to_vec(&marker).unwrap()).unwrap();
    assert_eq!(connected().await, false, "the sign-in is no longer valid");
    std::fs::write(store.auth_path(), b"{").unwrap();
    assert_eq!(connected().await, false, "an unreadable file");
}

/// A loopback port that accepts connections, counts them and never answers.
async fn silent_port() -> (u16, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepted = Arc::new(AtomicUsize::new(0));
    let count = accepted.clone();
    let task = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            count.fetch_add(1, Ordering::SeqCst);
            held.push(socket);
        }
    });
    (port, accepted, task)
}

/// No network and no locks: `/status` answers within 3 seconds while Meshy
/// cannot be reached, a refresh is due and holds the credential lock, the
/// credential file is locked, and an instance that is starting never answers
/// its readiness probe.
#[tokio::test]
async fn status_answers_in_time_offline_and_with_the_credentials_locked() {
    let dir = tempfile::tempdir().unwrap();
    let gs = gateway_state(dir.path());
    let staging = tempfile::tempdir().unwrap();
    let creds = tempfile::tempdir().unwrap();
    let (meshy_port, meshy_hits, meshy) = silent_port().await;
    let (probe_port, _, probe) = silent_port().await;
    let issuer = format!("http://127.0.0.1:{meshy_port}");
    let account = GatewayAccount::new(AccountConfig {
        token_store_dir: Some(creds.path().to_path_buf()),
        oauth_issuer_override: Some(issuer.clone()),
        mcp_url_override: Some(format!("{issuer}/mcp")),
        disable_env_api_key: true,
    });
    let store = account.token_store();
    store.save(&credentials(&issuer)).unwrap();
    // Another holder of the refresh lock and, where locks are advisory and
    // a locked file stays readable, of the credential file.
    let _refreshing = store.acquire_refresh_lock().await.unwrap();
    #[cfg(unix)]
    let locked = {
        let file = std::fs::File::open(store.auth_path()).unwrap();
        file.lock().unwrap();
        file
    };

    let mut starting = ServiceEntry::new("blender", "127.0.0.1", probe_port);
    starting.status = ServiceStatus::Booting;
    gs.registry.register(starting).unwrap();
    gs.registry
        .register(live("blender", ID_A, declares(&["glb"], true)))
        .unwrap();
    let host = GatewayImportHost::new(gs.clone()).with_installed_hosts(Arc::new(Vec::new));
    let app = loopback_router(
        &gs,
        WebappBridge::new(true)
            .with_import_service(ImportService::new(
                Arc::new(host),
                offline_fetcher(staging.path()),
            ))
            .with_account(account),
    );

    let started = Instant::now();
    let (status, body) = send(&app, Method::GET, "/webapp/v1/status", None).await;
    let took = started.elapsed();
    assert_eq!(status, 200, "{body}");
    assert!(took < Duration::from_secs(3), "{took:?}");
    assert_eq!(body["account_connected"], true, "{body}");
    assert_eq!(instance_ids(entry_of(&body, "blender").unwrap()), [ID_A]);
    assert_eq!(meshy_hits.load(Ordering::SeqCst), 0, "no request to Meshy");
    #[cfg(unix)]
    locked.unlock().unwrap();
    meshy.abort();
    probe.abort();
}
