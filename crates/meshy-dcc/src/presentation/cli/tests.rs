use super::*;
use base64::Engine;
use meshy_dcc_models::FeedbackSeverity;

use super::cli_args::{
    GatewayAction, GatewayDaemonAction, GatewayStatusArgs, command_has_distinct_per_timeout,
    read_call_arguments, resolve_query,
};
use super::gateway_cmd::gateway_endpoint_for_command;
use super::record_replay::RecordReplayAction;
use crate::application::gateway_profile::GatewayTarget;
use crate::presentation::feedback_cmd::FeedbackAction;

#[test]
fn service_install_targets_this_computer_even_with_a_remote_profile_or_url() {
    let remote = "https://studio.example";
    let mut store = gateway_profile::GatewayProfileStore::default();
    store.register_remote("studio", remote).unwrap();
    store.current = "studio".into();
    let local = default_base_url(Some("19884"));
    // On Linux and macOS the service has a port of its own.
    let service = match cfg!(any(target_os = "linux", target_os = "macos")) {
        true => DEFAULT_BASE_URL,
        false => &local,
    };
    let install = Args::parse_from(["meshy-dcc", "service", "install"]).command;
    let list = Args::parse_from(["meshy-dcc", "list"]).command;
    for url in [None, Some(remote), Some("http://127.0.0.1:19885")] {
        let target = store.resolve(None, url).unwrap();
        assert_eq!(
            command_endpoint(&install, &target, url, &local).base_url,
            service
        );
        assert_eq!(
            command_endpoint(&list, &target, url, &local).base_url,
            url.unwrap_or(remote)
        );
    }
}

#[test]
fn sibling_texture_matching_requires_a_local_path_and_explicit_opt_in() {
    let import = ["meshy-dcc", "import", "--instance-id", "abcd1234"];
    for enabled in [false, true] {
        let mut args = import.to_vec();
        args.extend(["--path", "Hero.glb"]);
        if enabled {
            args.push("--sibling-textures");
        }
        assert!(matches!(
            Args::try_parse_from(args).unwrap().command,
            Command::Import { sibling_textures, .. } if sibling_textures == enabled
        ));
    }

    for source in [
        &[][..],
        &["--url", "https://example.invalid/hero.glb"],
        &["--task-id", "hero", "--format", "glb"],
    ] {
        let mut args = import.to_vec();
        args.extend_from_slice(source);
        args.push("--sibling-textures");
        assert!(Args::try_parse_from(args).is_err(), "{source:?}");
    }
}

#[test]
fn auth_assets_import_service_and_handle_url_cli_surface_parses() {
    use crate::presentation::auth_cmd::{AssetsAction, AuthAction};
    use crate::presentation::service_cmd::ServiceAction;

    let auth_login =
        Args::try_parse_from(["meshy-dcc", "auth", "login", "--device", "--region", "cn"])
            .expect("parse auth login");
    assert!(matches!(
        auth_login.command,
        Command::Auth {
            action: AuthAction::Login { device: true, ref region }
        } if region == "cn"
    ));

    let auth_status = Args::try_parse_from(["meshy-dcc", "auth", "status"]).expect("auth status");
    assert!(matches!(
        auth_status.command,
        Command::Auth {
            action: AuthAction::Status { verify: false, .. }
        }
    ));
    let auth_verify = Args::try_parse_from(["meshy-dcc", "auth", "status", "--verify"])
        .expect("auth status --verify");
    assert!(matches!(
        auth_verify.command,
        Command::Auth {
            action: AuthAction::Status { verify: true, .. }
        }
    ));

    let auth_logout = Args::try_parse_from(["meshy-dcc", "auth", "logout"]).expect("auth logout");
    assert!(matches!(
        auth_logout.command,
        Command::Auth {
            action: AuthAction::Logout
        }
    ));

    let assets_list = Args::try_parse_from([
        "meshy-dcc",
        "assets",
        "list",
        "--kind",
        "models",
        "--page",
        "2",
        "--page-size",
        "25",
    ])
    .expect("parse assets list");
    assert!(matches!(
        assets_list.command,
        Command::Assets {
            action: AssetsAction::List {
                kind: Some(ref kind),
                page: Some(2),
                page_size: Some(25),
                ..
            }
        } if kind == "models"
    ));

    // `--filter` takes the filters Meshy lists models by, never free text.
    for (filter, accepted) in [("all", true), ("animation", true), ("ladder", false)] {
        let parsed = Args::try_parse_from(["meshy-dcc", "assets", "list", "--filter", filter]);
        assert_eq!(parsed.is_ok(), accepted, "{filter}");
    }

    let import_task = Args::try_parse_from([
        "meshy-dcc",
        "import",
        "--instance-id",
        "abcd1234",
        "--task-id",
        "task-99",
        "--format",
        "glb",
        "--name",
        "Hero",
        "--conflict-policy",
        "import_resource",
    ])
    .expect("parse import --task-id");
    assert!(matches!(
        import_task.command,
        Command::Import {
            ref instance_id,
            task_id: Some(ref task_id),
            format: Some(ref fmt),
            ref conflict_policy,
            ..
        } if instance_id == "abcd1234"
            && task_id == "task-99"
            && fmt == "glb"
            && conflict_policy == "import_resource"
    ));

    let service_install = Args::try_parse_from(["meshy-dcc", "service", "install", "--dry-run"])
        .expect("parse service install");
    assert!(matches!(
        service_install.command,
        Command::Service {
            action: ServiceAction::Install {
                dry_run: true,
                app: None
            }
        }
    ));

    let app_install = Args::try_parse_from([
        "meshy-dcc",
        "service",
        "install",
        "--app",
        "/Applications/Meshy DCC.app",
    ])
    .expect("parse service install --app");
    assert!(matches!(
        app_install.command,
        Command::Service {
            action: ServiceAction::Install { dry_run: false, app: Some(ref app) }
        } if app == std::path::Path::new("/Applications/Meshy DCC.app")
    ));

    let handle_url = Args::try_parse_from([
        "meshy-dcc",
        "handle-url",
        "meshy-dcc://open?tab=connectors&dcc=blender",
        "--yes",
    ])
    .expect("parse handle-url");
    assert!(matches!(
        handle_url.command,
        Command::HandleUrl { yes: true, .. }
    ));

    let local = GatewayTarget::Local;
    assert!(gateway_endpoint_for_command(DEFAULT_BASE_URL, &auth_status.command, &local).is_none());
    assert!(gateway_endpoint_for_command(DEFAULT_BASE_URL, &assets_list.command, &local).is_none());
    assert!(
        gateway_endpoint_for_command(DEFAULT_BASE_URL, &service_install.command, &local).is_none()
    );
    assert!(gateway_endpoint_for_command(DEFAULT_BASE_URL, &handle_url.command, &local).is_none());
    assert!(gateway_endpoint_for_command(DEFAULT_BASE_URL, &import_task.command, &local).is_some());
}

#[test]
fn a_link_after_the_separator_cannot_add_options() {
    let link = "meshy-dcc://import?v=1&dcc=blender&url=https%3A%2F%2Fassets.meshy.ai%2Fa.glb";
    // The link handler runs `handle-url -- "%1"`. A link that splits into
    // several arguments must not reach `--yes` or a global option.
    for injected in [
        vec!["meshy-dcc", "handle-url", "--", link, "--yes"],
        vec![
            "meshy-dcc",
            "handle-url",
            "--",
            link,
            "--base-url",
            "http://127.0.0.1:1",
        ],
        vec!["meshy-dcc", "handle-url", "--", link, "--", "--yes"],
    ] {
        assert!(Args::try_parse_from(&injected).is_err(), "{injected:?}");
    }
    let parsed = Args::try_parse_from(["meshy-dcc", "handle-url", "--", "--yes"]).unwrap();
    assert!(matches!(
        parsed.command,
        Command::HandleUrl { ref uri, yes: false, .. } if uri == "--yes"
    ));
    let parsed = Args::try_parse_from(["meshy-dcc", "handle-url", "--", link]).unwrap();
    assert!(matches!(
        parsed.command,
        Command::HandleUrl { yes: false, .. }
    ));
}

#[test]
fn the_confirmation_flag_cannot_come_from_the_environment() {
    use clap::CommandFactory;
    let command = Args::command();
    let handle_url = command
        .find_subcommand("handle-url")
        .expect("handle-url subcommand");
    let yes = handle_url
        .get_arguments()
        .find(|arg| arg.get_id() == "yes")
        .expect("--yes flag");
    assert!(yes.get_env().is_none());
    assert!(!yes.is_global_set());
}

/// A stand-in gateway that records every request it receives.
async fn recording_gateway(
    enqueue: (u16, Value),
) -> (
    String,
    std::sync::Arc<std::sync::Mutex<Vec<(String, Value)>>>,
    tokio::task::JoinHandle<()>,
) {
    answering_gateway(vec![("POST /admin/api/pending-imports", enqueue)]).await
}

/// A stand-in gateway that records every request it receives and answers
/// each of `answers` (`"METHOD /path"`) as given, anything else with
/// `{"status": "ok"}`.
async fn answering_gateway(
    answers: Vec<(&'static str, (u16, Value))>,
) -> (
    String,
    std::sync::Arc<std::sync::Mutex<Vec<(String, Value)>>>,
    tokio::task::JoinHandle<()>,
) {
    use axum::Router;
    use axum::http::{Method, StatusCode, Uri};

    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = seen.clone();
    let app = Router::new().fallback(move |method: Method, uri: Uri, body: String| {
        let log = log.clone();
        let answers = answers.clone();
        async move {
            let body: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let request = format!("{method} {}", uri.path());
            log.lock().unwrap().push((request.clone(), body));
            let (status, payload) = answers
                .into_iter()
                .find(|(asked, _)| *asked == request)
                .map(|(_, answer)| answer)
                .unwrap_or((200, serde_json::json!({"status": "ok"})));
            (StatusCode::from_u16(status).unwrap(), axum::Json(payload))
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (url, seen, server)
}

async fn handle_link(
    link: &str,
    yes: bool,
    non_interactive: bool,
    gateway_url: &str,
    opened: &std::sync::Mutex<Vec<String>>,
) -> anyhow::Result<Value> {
    handle_link_choosing(link, yes, None, non_interactive, gateway_url, opened).await
}

/// [`handle_link`] with `--conflict-policy`.
async fn handle_link_choosing(
    link: &str,
    yes: bool,
    conflict_policy: Option<&str>,
    non_interactive: bool,
    gateway_url: &str,
    opened: &std::sync::Mutex<Vec<String>>,
) -> anyhow::Result<Value> {
    let parsed = crate::application::handle_url::parse_meshy_dcc_url(link)?;
    run_handle_url(
        parsed,
        HandleUrlOptions {
            yes,
            conflict_policy: conflict_policy.map(str::to_string),
            non_interactive,
            gateway_url,
            no_auto_gateway: true,
            auto_gateway_bin: None,
            auto_gateway_timeout_secs: 1,
        },
        &OutputWriter::new(OutputFormat::Json),
        &|url: &str| {
            opened.lock().unwrap().push(url.to_string());
            true
        },
    )
    .await
}

const LINK_TICKET: &str = "mdt_0123456789abcdefghijklmnopqrstuvwxyzABCDEFG";
const IMPORT_LINK: &str = "meshy-dcc://import?v=2&dcc=blender&ticket=mdt_0123456789abcdefghijklmnopqrstuvwxyzABCDEFG&region=global&name=Crate&request_id=link-req-1";
/// The parameters an earlier link carried, which links no longer use.
const EARLIER_LINK_PARAMETERS: &str =
    "&format=fbx&conflict_policy=close_and_new&instance_id=inst-1234&animation=true";
/// What the CLI never takes from a link: its earlier parameters.
const IGNORED_LINK_KEYS: [&str; 4] = ["format", "conflict_policy", "instance_id", "animation"];

fn imported(seen: &std::sync::Mutex<Vec<(String, Value)>>) -> bool {
    seen.lock()
        .unwrap()
        .iter()
        .any(|(request, _)| request == "POST /admin/api/imports/import")
}

#[tokio::test]
async fn an_import_link_waits_for_confirmation_in_the_window() {
    let created = serde_json::json!({"ok": true, "item": {"id": "pending-1"}});
    let (url, seen, server) = recording_gateway((201, created)).await;
    let opened = std::sync::Mutex::new(Vec::new());

    // Whatever else the link carries, it only queues a confirmation. It
    // names no format: Meshy picks one when the ticket is redeemed.
    let smuggled = format!(
        "{IMPORT_LINK}&yes=1&confirm=true&auto_launch_confirmed=true&--yes=1{EARLIER_LINK_PARAMETERS}"
    );
    for link in [IMPORT_LINK, smuggled.as_str()] {
        let value = handle_link(link, false, false, &url, &opened)
            .await
            .expect("queued");
        assert_eq!(value["status"], "pending_confirmation", "{link}");
        assert_eq!(value["dcc"], "blender", "{value}");
        assert_eq!(value["name"], "Crate", "{value}");
        for key in IGNORED_LINK_KEYS {
            assert!(value.get(key).is_none(), "{key}: {value}");
        }
    }
    assert!(!imported(&seen));
    let requests = seen.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    for (request, body) in &requests {
        assert_eq!(request, "POST /admin/api/pending-imports");
        for key in ["yes", "confirm", "auto_launch_confirmed", "--yes"]
            .into_iter()
            .chain(IGNORED_LINK_KEYS)
        {
            assert!(body.get(key).is_none(), "{key} reached the queue: {body}");
        }
        assert_eq!(body["ticket"], LINK_TICKET, "{body}");
        assert_eq!(body["region"], "global", "{body}");
        assert_eq!(body["request_id"], "link-req-1", "{body}");
    }
    let opened = opened.lock().unwrap().clone();
    assert_eq!(opened.len(), 2);
    assert!(
        opened
            .iter()
            .all(|u| u.contains("pending_import=pending-1"))
    );
    server.abort();
}

#[tokio::test]
async fn an_import_link_without_a_way_to_confirm_is_refused() {
    let created = serde_json::json!({"ok": true, "item": {"id": "pending-1"}});
    let (url, seen, server) = recording_gateway((201, created)).await;
    let opened = std::sync::Mutex::new(Vec::new());

    let link = format!("{IMPORT_LINK}{EARLIER_LINK_PARAMETERS}");
    let err = handle_link(&link, false, true, &url, &opened)
        .await
        .expect_err("non-interactive without --yes");
    let refusal = err
        .downcast_ref::<crate::domain::refusal::Refusal>()
        .expect("a refusal");
    assert_eq!(refusal.reason, "confirmation_required");
    // The refusal names the link, never its ticket or a format.
    let details = refusal.details.clone().expect("details");
    assert_eq!(details["dcc"], "blender", "{details}");
    assert_eq!(details["request_id"], "link-req-1", "{details}");
    for key in IGNORED_LINK_KEYS {
        assert!(details.get(key).is_none(), "{key}: {details}");
    }
    let shown = format!("{err} {err:?} {details}");
    assert!(!shown.contains(&LINK_TICKET[4..]), "{shown}");
    assert!(seen.lock().unwrap().is_empty());
    assert!(opened.lock().unwrap().is_empty());
    server.abort();
}

#[tokio::test]
async fn a_link_the_gateway_refuses_is_not_confirmed_another_way() {
    let refused = serde_json::json!({
        "ok": false,
        "error": "import_not_enabled",
        "message": "Importing from the Meshy website is turned off.",
    });
    let (url, seen, server) = recording_gateway((403, refused)).await;
    let opened = std::sync::Mutex::new(Vec::new());

    let err = handle_link(IMPORT_LINK, false, false, &url, &opened)
        .await
        .expect_err("refused by the gateway");
    let refusal = err
        .downcast_ref::<crate::domain::refusal::Refusal>()
        .expect("a refusal");
    assert_eq!(refusal.reason, "import_not_enabled");
    assert!(!imported(&seen));
    assert!(opened.lock().unwrap().is_empty());
    server.abort();
}

#[tokio::test]
async fn only_the_yes_flag_imports_without_a_confirmation() {
    let created = serde_json::json!({"ok": true, "item": {"id": "pending-1"}});
    let (url, seen, server) = recording_gateway((201, created)).await;
    let opened = std::sync::Mutex::new(Vec::new());

    let earlier = format!("{IMPORT_LINK}{EARLIER_LINK_PARAMETERS}");
    for link in [IMPORT_LINK, earlier.as_str()] {
        handle_link(link, true, true, &url, &opened)
            .await
            .expect("imported");
    }
    assert!(imported(&seen));
    let imports: Vec<Value> = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|(request, _)| request == "POST /admin/api/imports/import")
        .map(|(_, body)| body.clone())
        .collect();
    assert_eq!(imports.len(), 2);
    for body in &imports {
        // The ticket goes to the gateway, which redeems it and picks the
        // format then; there is no URL to send. An earlier link's format,
        // conflict policy, target and animation stay behind.
        assert_eq!(body["ticket"], LINK_TICKET, "{body}");
        assert_eq!(body["dcc_type"], "blender", "{body}");
        assert!(body.get("url").is_none(), "{body}");
        for key in IGNORED_LINK_KEYS {
            assert!(body.get(key).is_none(), "{key}: {body}");
        }
        // Every confirmed import is a new request.
        assert_ne!(body["request_id"], "link-req-1", "{body}");
    }
    assert_ne!(imports[0]["request_id"], imports[1]["request_id"]);
    server.abort();
}

/// The project choice for `--yes` comes from `--conflict-policy`, which
/// needs `--yes`; the link's own conflict policy stays ignored.
#[tokio::test]
async fn the_yes_flag_takes_the_project_choice_from_the_command_line() {
    for argv in [
        vec![
            "meshy-dcc",
            "handle-url",
            IMPORT_LINK,
            "--conflict-policy",
            "import_resource",
        ],
        vec![
            "meshy-dcc",
            "handle-url",
            IMPORT_LINK,
            "--yes",
            "--conflict-policy",
            "overwrite_all",
        ],
    ] {
        assert!(Args::try_parse_from(&argv).is_err(), "{argv:?}");
    }
    let parsed = Args::try_parse_from([
        "meshy-dcc",
        "handle-url",
        IMPORT_LINK,
        "--yes",
        "--conflict-policy",
        "import_resource",
    ])
    .expect("parse --conflict-policy");
    assert!(matches!(
        parsed.command,
        Command::HandleUrl { yes: true, conflict_policy: Some(ref policy), .. }
            if policy == "import_resource"
    ));

    let (url, seen, server) = answering_gateway(Vec::new()).await;
    let opened = std::sync::Mutex::new(Vec::new());
    let earlier = format!("{IMPORT_LINK}{EARLIER_LINK_PARAMETERS}");
    handle_link_choosing(&earlier, true, Some("import_resource"), true, &url, &opened)
        .await
        .expect("imported");
    let requests = seen.lock().unwrap().clone();
    let (request, body) = requests.last().expect("an import request");
    assert_eq!(request, "POST /admin/api/imports/import");
    assert_eq!(body["conflict_policy"], "import_resource", "{body}");
    assert!(body.get("instance_id").is_none(), "{body}");
    server.abort();
}

/// With `--yes` nobody answers the app's question about its open project:
/// the import is refused with the choices and how to make one, and its job
/// is cancelled rather than left to expire.
#[tokio::test]
async fn a_yes_import_the_app_asks_about_is_refused_and_cancelled() {
    let waiting = serde_json::json!({
        "job_id": "job-1",
        "status": "needs_action",
        "stage": "awaiting_resolution",
        "code": "project_already_open",
        "message": "A project is open",
        "details": {
            "dirty": false,
            "file_name": "hero.spp",
            "allowed_policies": ["import_resource", "close_and_new"],
        },
    });
    let (url, seen, server) = answering_gateway(vec![
        (
            "POST /admin/api/imports/import",
            (
                202,
                serde_json::json!({"job_id": "job-1", "status": "running"}),
            ),
        ),
        ("GET /admin/api/imports/jobs/job-1", (200, waiting)),
    ])
    .await;
    let opened = std::sync::Mutex::new(Vec::new());

    let err = handle_link(IMPORT_LINK, true, true, &url, &opened)
        .await
        .expect_err("the app's question has no answer");
    let refusal = err
        .downcast_ref::<crate::domain::refusal::Refusal>()
        .expect("a refusal");
    assert_eq!(refusal.reason, "needs_action");
    assert!(refusal.message.contains("A project is open"), "{refusal:?}");
    assert!(refusal.message.contains("--conflict-policy"), "{refusal:?}");
    let details = refusal.details.clone().expect("details");
    assert_eq!(details["code"], "project_already_open", "{details}");
    assert_eq!(
        details["allowed_policies"],
        serde_json::json!(["import_resource", "close_and_new"]),
        "{details}"
    );
    let shown = format!("{err} {err:?} {details}");
    assert!(!shown.contains(&LINK_TICKET[4..]), "{shown}");
    let requests: Vec<String> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|(r, _)| r.clone())
        .collect();
    assert_eq!(
        requests.last().map(String::as_str),
        Some("POST /admin/api/imports/jobs/job-1/cancel"),
        "{requests:?}"
    );
    server.abort();
}

/// The terminal asks about the model and the app only: the link names no
/// format, Meshy picks one when the ticket is redeemed.
#[test]
fn the_terminal_question_names_no_format() {
    let question = |link: &str| match crate::application::handle_url::parse_meshy_dcc_url(link)
        .expect("a valid link")
    {
        crate::application::handle_url::HandledUrl::Import(payload) => {
            import_link_question(&payload)
        }
        other => panic!("expected an import link, got {other:?}"),
    };
    let expected = "Import 'Crate' into blender? [y/N]: ";
    assert_eq!(question(IMPORT_LINK), expected);
    assert_eq!(
        question(&format!("{IMPORT_LINK}{EARLIER_LINK_PARAMETERS}")),
        expected
    );
    let unnamed = IMPORT_LINK.replace("&name=Crate", "");
    assert_eq!(
        question(&unnamed),
        "Import 'Meshy asset' into blender? [y/N]: "
    );
}

#[test]
fn require_gateway_is_a_global_fail_closed_control_flag() {
    let args = Args::try_parse_from([
        "meshy-dcc",
        "call",
        "maya.abc12345.inspect",
        "--require-gateway",
        "--agent-session-id",
        "task-42",
    ])
    .expect("parse --require-gateway after the subcommand");

    assert!(args.require_gateway);
    assert_eq!(args.agent_session_id.as_deref(), Some("task-42"));
}

#[test]
fn record_replay_compile_requires_explicit_review_flag_in_contract() {
    let args = Args::try_parse_from([
        "meshy-dcc",
        "--agent-session-id",
        "task-42",
        "record-replay",
        "compile",
        "rec-1",
        "--name",
        "scene-build",
        "--reviewed",
    ])
    .expect("parse record-replay compile command");

    let Command::RecordReplay {
        action:
            RecordReplayAction::Compile {
                recording_id,
                name,
                reviewed,
                ..
            },
    } = args.command
    else {
        panic!("expected record-replay compile command");
    };
    assert_eq!(recording_id, "rec-1");
    assert_eq!(name, "scene-build");
    assert!(reviewed);
}

#[test]
fn record_replay_replay_keeps_current_approval_separate() {
    let args = Args::try_parse_from([
        "meshy-dcc",
        "record-replay",
        "replay",
        "--workflow-file",
        "replay.workflow.yaml",
        "--tool-slug",
        "maya.abcd.workflows_run",
    ])
    .expect("parse record-replay replay command");

    let Command::RecordReplay {
        action: RecordReplayAction::Replay { approve_replay, .. },
    } = args.command
    else {
        panic!("expected record-replay replay command");
    };
    assert!(!approve_replay);
}

#[test]
fn dcc_types_contract_accepts_a_custom_catalog() {
    let args = Args::try_parse_from([
        "meshy-dcc",
        "dcc-types",
        "--catalog",
        "studio-catalog.yml",
        "--dcc-type",
        "studio tool",
    ])
    .expect("parse dcc-types command");

    let Command::DccTypes {
        catalog, dcc_type, ..
    } = args.command
    else {
        panic!("expected dcc-types command");
    };
    assert_eq!(catalog, Some(PathBuf::from("studio-catalog.yml")));
    assert_eq!(dcc_type.as_deref(), Some("studio tool"));
}

#[test]
fn search_contract_accepts_unquoted_positional_query_words() {
    let args = Args::try_parse_from([
        "meshy-dcc",
        "search",
        "create",
        "sphere",
        "--dcc-type",
        "maya",
    ])
    .expect("parse positional search query");

    let Command::Search {
        query,
        query_terms,
        dcc_type,
        ..
    } = args.command
    else {
        panic!("expected search command");
    };
    assert!(query.is_none());
    assert_eq!(
        resolve_query(query, query_terms).as_deref(),
        Some("create sphere")
    );
    assert_eq!(dcc_type.as_deref(), Some("maya"));
}

#[test]
fn marketplace_search_contract_accepts_positional_query_and_dcc_type_alias() {
    let args = Args::try_parse_from([
        "meshy-dcc",
        "marketplace",
        "search",
        "maya",
        "rigging",
        "--dcc-type",
        "maya",
    ])
    .expect("parse positional marketplace query");

    let Command::Marketplace {
        action:
            MarketplaceAction::Search {
                query,
                query_terms,
                dcc,
                ..
            },
    } = args.command
    else {
        panic!("expected marketplace search command");
    };
    assert_eq!(
        resolve_query(query, query_terms).as_deref(),
        Some("maya rigging")
    );
    assert_eq!(dcc.as_deref(), Some("maya"));
}

#[test]
fn marketplace_add_repo_requires_commit_for_install_but_not_list() {
    assert!(
        Args::try_parse_from(["meshy-dcc", "marketplace", "add-repo", "meshy-dev/example",])
            .is_err()
    );

    let args = Args::try_parse_from([
        "meshy-dcc",
        "marketplace",
        "add-repo",
        "meshy-dev/example",
        "--commit",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    ])
    .expect("parse pinned direct repo install");
    let Command::Marketplace {
        action: MarketplaceAction::AddRepo { commit, list, .. },
    } = args.command
    else {
        panic!("expected marketplace add-repo command");
    };
    assert_eq!(
        commit.as_deref(),
        Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
    );
    assert!(!list);

    assert!(
        Args::try_parse_from([
            "meshy-dcc",
            "marketplace",
            "add-repo",
            "meshy-dev/example",
            "--list",
        ])
        .is_ok()
    );
}

#[test]
fn stats_contract_parses_composable_runtime_filters() {
    let args = Args::try_parse_from([
        "meshy-dcc",
        "stats",
        "--range",
        "7d",
        "--dcc-type",
        "houdini",
        "--skill",
        "houdini-render",
        "--tool",
        "render_rop",
        "--status",
        "failure",
        "--instance-id",
        "instance-a",
        "--session-id",
        "solar-session",
    ])
    .expect("parse stats filters");

    let Command::Stats {
        range,
        dcc_type,
        skill,
        tool,
        status,
        instance_id,
        session_id,
    } = args.command
    else {
        panic!("expected stats command");
    };
    assert_eq!(range, "7d");
    assert_eq!(dcc_type.as_deref(), Some("houdini"));
    assert_eq!(skill.as_deref(), Some("houdini-render"));
    assert_eq!(tool.as_deref(), Some("render_rop"));
    assert_eq!(status.as_deref(), Some("failure"));
    assert_eq!(instance_id.as_deref(), Some("instance-a"));
    assert_eq!(session_id.as_deref(), Some("solar-session"));
}

#[test]
fn call_batch_contract_parses_steps_and_timeout() {
    let steps = r#"[{"tool_slug":"maya.abc.capture","arguments":{}}]"#;
    let args = Args::try_parse_from([
        "meshy-dcc",
        "call",
        "--batch",
        "--steps",
        steps,
        "--timeout-secs",
        "45",
    ])
    .unwrap();

    let Command::Call {
        tool_slug,
        batch,
        steps: parsed_steps,
        timeout_secs,
        ..
    } = args.command
    else {
        panic!("expected call command");
    };
    assert!(tool_slug.is_none());
    assert!(batch);
    assert_eq!(parsed_steps.as_deref(), Some(steps));
    assert_eq!(timeout_secs, Some(45));
}

#[test]
fn call_batch_compatibility_alias_still_parses() {
    let args = Args::try_parse_from([
        "meshy-dcc",
        "call-batch",
        "--json",
        r#"{"calls":[{"tool_slug":"maya.abc.capture","arguments":{}}]}"#,
    ])
    .unwrap();
    assert!(matches!(args.command, Command::CallBatch { .. }));
}

#[test]
fn ui_control_contract_parses_a_stable_snapshot_command() {
    let args = Args::try_parse_from([
        "meshy-dcc",
        "ui-control",
        "snapshot",
        "--dcc-type",
        "unreal",
        "--instance-id",
        "abc12345",
        "--json",
        r#"{"session_id":"menu","process_id":42}"#,
        "--timeout-secs",
        "12",
    ])
    .expect("parse ui-control snapshot");

    let Command::UiControl {
        action: UiControlAction::Snapshot(snapshot),
    } = args.command
    else {
        panic!("expected ui-control snapshot command");
    };
    assert_eq!(snapshot.dcc_type.as_deref(), Some("unreal"));
    assert_eq!(snapshot.instance_id.as_deref(), Some("abc12345"));
    assert_eq!(snapshot.timeout_secs, Some(12));
    assert!(!snapshot.full_output);
    assert_eq!(
        read_call_arguments(&snapshot.arguments_json, snapshot.json_file.as_deref()).unwrap(),
        serde_json::json!({"session_id": "menu", "process_id": 42})
    );
}

#[test]
fn ui_control_contract_parses_an_exact_window_recording_command() {
    let args = Args::try_parse_from([
        "meshy-dcc",
        "ui-control",
        "recording-start",
        "--dcc-type",
        "unity",
        "--instance-id",
        "abc12345",
        "--json",
        r#"{"session_id":"pv","output_dir":"C:/recording","record_video":true}"#,
        "--timeout-secs",
        "12",
    ])
    .expect("parse ui-control recording-start");

    let Command::UiControl {
        action: UiControlAction::RecordingStart(recording),
    } = args.command
    else {
        panic!("expected ui-control recording-start command");
    };
    assert_eq!(recording.dcc_type.as_deref(), Some("unity"));
    assert_eq!(recording.instance_id.as_deref(), Some("abc12345"));
    assert_eq!(recording.timeout_secs, Some(12));
    assert_eq!(
        read_call_arguments(&recording.arguments_json, recording.json_file.as_deref()).unwrap(),
        serde_json::json!({
            "session_id": "pv",
            "output_dir": "C:/recording",
            "record_video": true
        })
    );
}

#[test]
fn ui_control_operations_map_to_canonical_ui_control_tools() {
    let args = UiControlArgs {
        dcc_type: None,
        instance_id: None,
        arguments_json: "{}".to_string(),
        json_file: None,
        meta_json: None,
        timeout_secs: Some(30),
        full_output: false,
    };
    for (action, expected) in [
        (
            UiControlAction::Snapshot(args.clone()),
            "ui_control__snapshot",
        ),
        (UiControlAction::Find(args.clone()), "ui_control__find"),
        (UiControlAction::Act(args.clone()), "ui_control__act"),
        (
            UiControlAction::RecordingStart(args.clone()),
            "ui_control__recording_start",
        ),
        (
            UiControlAction::RecordingState(args.clone()),
            "ui_control__recording_state",
        ),
        (
            UiControlAction::RecordingStop(args.clone()),
            "ui_control__recording_stop",
        ),
        (UiControlAction::Wait(args.clone()), "ui_control__wait_for"),
        (
            UiControlAction::Stop(args.clone()),
            "ui_control__stop_computer_use",
        ),
    ] {
        assert_eq!(action.into_call().0, expected);
    }
}

#[test]
fn ui_control_full_output_flag_preserves_the_diagnostic_escape_hatch() {
    let args = Args::try_parse_from([
        "meshy-dcc",
        "ui-control",
        "snapshot",
        "--instance-id",
        "abc12345",
        "--full-output",
    ])
    .expect("parse --full-output");

    let Command::UiControl {
        action: UiControlAction::Snapshot(snapshot),
    } = args.command
    else {
        panic!("expected ui-control snapshot command");
    };
    assert!(snapshot.full_output);
}

#[test]
fn ui_control_compact_output_keeps_agent_fields_and_drops_bulk_trees() {
    let root = tempfile::tempdir().expect("create artifact directory");
    let artifact = root.path().join("computer-use-frame.png");
    let payload = serde_json::json!({
        "success": true,
        "message": "Captured isolated Windows UI Control snapshot.",
        "prompt": "Act once, then snapshot again.",
        "error": null,
        "context": {
            "session_id": "fab",
            "snapshot_id": "snapshot-7",
            "snapshot": {
                "session_id": "fab",
                "focus_id": "search",
                "truncated": false,
                "node_count": 501,
                "root": {"id": "desktop", "children": [{"text": "bulk"}]},
                "metadata": {
                    "snapshot_id": "snapshot-7",
                    "backend": "dcc-cua",
                    "computer_use": {"raw": "bulk"}
                }
            },
            "observation": {
                "observation_id": "observation-7",
                "process_id": 42,
                "width": 1280,
                "height": 720
            },
            "capture_provenance": {
                "tool": "ui_control__snapshot",
                "backend": "dcc-cua",
                "session_id": "fab",
                "snapshot_id": "snapshot-7",
                "pixels_captured": true,
                "width": 1280,
                "height": 720,
                "downscaled": false
            },
            "policy": {"allow_raw_coordinates": true},
            "audit": {"coordinates": [1, 2]},
            "__rich__": {
                "kind": "image",
                "data": "<materialized:image>",
                "mime": "image/png",
                "artifact_path": artifact
            }
        }
    });
    let value = serde_json::json!({
        "success": true,
        "tool_slug": "unreal.ui_control__snapshot",
        "dcc_type": "unreal",
        "instance_id": "abc12345",
        "arguments": {"large": "request echo"},
        "result": {"structuredContent": payload},
        "source": "local_mcp"
    });

    let compact = compact_ui_control_result("ui_control__snapshot", &value);

    assert_eq!(compact["success"], true);
    assert_eq!(compact["tool"], "ui_control__snapshot");
    assert_eq!(compact["snapshot_id"], "snapshot-7");
    assert_eq!(compact["snapshot"]["node_count"], 501);
    assert_eq!(compact["observation"]["observation_id"], "observation-7");
    assert_eq!(compact["capture_provenance"]["backend"], "dcc-cua");
    assert_eq!(compact["capture_provenance"]["pixels_captured"], true);
    assert_eq!(
        compact["__rich__"]["artifact_path"],
        artifact.display().to_string()
    );
    let encoded = serde_json::to_string(&compact).unwrap();
    assert!(!encoded.contains("request echo"));
    assert!(!encoded.contains("children"));
    assert!(!encoded.contains("allow_raw_coordinates"));
    assert!(!encoded.contains("coordinates"));
}

#[test]
fn ui_control_compact_output_preserves_async_job_identity() {
    let value = serde_json::json!({
        "success": true,
        "tool_slug": "unity.abc12345.ui_control__act",
        "output": {
            "job_id": "job-42",
            "status": "pending",
            "parent_job_id": "parent-7",
            "progress_token": "progress-9",
            "bulk": "must not leak"
        }
    });

    let compact = compact_ui_control_result("ui_control__act", &value);

    assert_eq!(compact["success"], true);
    assert_eq!(compact["job_id"], "job-42");
    assert_eq!(compact["status"], "pending");
    assert_eq!(compact["parent_job_id"], "parent-7");
    assert_eq!(compact["progress_token"], "progress-9");
    assert!(compact.get("bulk").is_none());
}

#[test]
fn call_materializes_rest_rich_image_without_printing_base64() {
    let root = tempfile::tempdir().expect("create artifact directory");
    let bytes = b"\x89PNG\r\n\x1a\ncomputer-use";
    let encoded = BASE64_STANDARD.encode(bytes);
    let mut value = serde_json::json!({
        "success": true,
        "output": {
            "context": {
                "__rich__": {
                    "kind": "image",
                    "data": encoded,
                    "mime": "image/png",
                    "display_name": "ui-control-snapshot-session-snapshot.png"
                }
            }
        }
    });

    materialize_call_images(&mut value, root.path());

    let rich = value.pointer("/output/context/__rich__").unwrap();
    let artifact = PathBuf::from(rich["artifact_path"].as_str().unwrap());
    assert!(artifact.is_absolute());
    assert!(artifact.starts_with(root.path()));
    assert_eq!(
        artifact.file_name().and_then(|value| value.to_str()),
        Some("ui-control-snapshot-session-snapshot.png")
    );
    assert_eq!(
        artifact.extension().and_then(|value| value.to_str()),
        Some("png")
    );
    assert_eq!(std::fs::read(artifact).unwrap(), bytes);
    assert_eq!(rich["data"], MATERIALIZED_IMAGE_PLACEHOLDER);
    assert!(!serde_json::to_string(&value).unwrap().contains(&encoded));
}

#[test]
fn native_mcp_image_reuses_ui_control_canonical_name() {
    let root = tempfile::tempdir().expect("create artifact directory");
    let bytes = b"native ui control image";
    let encoded = BASE64_STANDARD.encode(bytes);
    let mut value = serde_json::json!({
        "result": {
            "content": [{"type": "image", "data": encoded, "mimeType": "image/png"}],
            "structuredContent": {
                "context": {
                    "__rich__": {
                        "kind": "image",
                        "data": "<omitted; see native MCP image content>",
                        "mime": "image/png",
                        "display_name": "ui-control-snapshot-session-snapshot.png"
                    }
                }
            }
        }
    });

    materialize_call_images(&mut value, root.path());

    let artifact = PathBuf::from(
        value["result"]["content"][0]["artifact_path"]
            .as_str()
            .unwrap(),
    );
    assert_eq!(
        artifact.file_name().and_then(|value| value.to_str()),
        Some("ui-control-snapshot-session-snapshot.png")
    );
    assert_eq!(std::fs::read(artifact).unwrap(), bytes);
}

#[test]
fn call_materializes_native_mcp_image_and_reports_invalid_data_safely() {
    let root = tempfile::tempdir().expect("create artifact directory");
    let bytes = b"native image";
    let encoded = BASE64_STANDARD.encode(bytes);
    let mut value = serde_json::json!({
        "result": {
            "content": [
                {"type": "image", "data": encoded, "mimeType": "image/webp"},
                {"type": "image", "data": "%%%not-base64%%%", "mimeType": "image/png"}
            ]
        }
    });

    materialize_call_images(&mut value, root.path());

    let first = &value["result"]["content"][0];
    let artifact = PathBuf::from(first["artifact_path"].as_str().unwrap());
    assert_eq!(std::fs::read(artifact).unwrap(), bytes);
    assert_eq!(first["data"], MATERIALIZED_IMAGE_PLACEHOLDER);
    let invalid = &value["result"]["content"][1];
    assert_eq!(invalid["data"], MATERIALIZED_IMAGE_PLACEHOLDER);
    assert_eq!(
        invalid["materialization_error"],
        "invalid base64 image data"
    );
    assert!(
        !serde_json::to_string(&value)
            .unwrap()
            .contains("%%%not-base64%%%")
    );
}

#[test]
fn image_typed_tool_data_is_not_treated_as_image_content() {
    let root = tempfile::tempdir().expect("create artifact directory");
    let node =
        serde_json::json!({"name": "Base", "type": "image", "parameters": {"image": "a.png"}});
    let rich_like = serde_json::json!({"kind": "image", "label": "not a __rich__ sidecar"});
    let mut value = serde_json::json!({
        "output": {"context": {"nodes": [node.clone()], "preview": rich_like}},
        "structuredContent": {"result": {"nodes": [node]}}
    });
    let before = value.clone();

    materialize_call_images(&mut value, root.path());

    assert_eq!(value, before);
}

#[test]
fn call_redacts_malformed_data_with_preexisting_artifact_path() {
    let root = tempfile::tempdir().expect("create artifact directory");
    let encoded = "%%%private-invalid-base64%%%";
    let existing = root.path().join("existing.png");
    let mut value = serde_json::json!({
        "output": {
            "context": {
                "__rich__": {
                    "kind": "image",
                    "data": encoded,
                    "mime": "image/png",
                    "artifact_path": existing
                }
            }
        }
    });

    materialize_call_images(&mut value, root.path());

    let rich = value.pointer("/output/context/__rich__").unwrap();
    assert_eq!(rich["data"], MATERIALIZED_IMAGE_PLACEHOLDER);
    assert_eq!(rich["artifact_path"], existing.display().to_string());
    assert_eq!(rich["materialization_error"], "invalid base64 image data");
    assert!(!serde_json::to_string(&value).unwrap().contains(encoded));
}

#[test]
fn image_artifact_pruning_removes_expired_owned_files_only() {
    let root = tempfile::tempdir().expect("create artifact directory");
    let expired = root.path().join("computer-use-expired.png");
    let protected = root.path().join("computer-use-current.png");
    let unrelated = root.path().join("artist-reference.png");
    std::fs::write(&expired, b"expired").expect("write expired artifact");
    std::fs::write(&protected, b"current").expect("write protected artifact");
    std::fs::write(&unrelated, b"reference").expect("write unrelated image");

    let future = std::time::SystemTime::now() + std::time::Duration::from_secs(48 * 60 * 60);
    prune_image_artifacts(
        root.path(),
        future,
        std::time::Duration::from_secs(24 * 60 * 60),
        u64::MAX,
        Some(&protected),
    );

    assert!(!expired.exists());
    assert!(protected.exists());
    assert!(unrelated.exists());
}

#[test]
fn image_artifact_pruning_bounds_total_owned_size() {
    let root = tempfile::tempdir().expect("create artifact directory");
    for index in 0..3 {
        std::fs::write(
            root.path().join(format!("computer-use-{index}.png")),
            b"1234",
        )
        .expect("write image artifact");
    }

    prune_image_artifacts(
        root.path(),
        std::time::SystemTime::now() + std::time::Duration::from_secs(2 * 60),
        std::time::Duration::ZERO,
        5,
        None,
    );

    let remaining_size: u64 = std::fs::read_dir(root.path())
        .expect("read artifact directory")
        .flatten()
        .filter_map(|entry| entry.metadata().ok())
        .map(|metadata| metadata.len())
        .sum();
    assert!(remaining_size <= 5, "remaining size was {remaining_size}");
}

#[test]
fn call_reads_arguments_from_json_file() {
    use std::io::Write;

    let mut file = tempfile::NamedTempFile::new().expect("create temp JSON file");
    write!(file, r#"{{"source":"{}"}}"#, "x".repeat(40_000)).expect("write JSON file");
    let value = read_call_arguments("{}", Some(file.path())).expect("read call arguments");

    assert_eq!(value["source"].as_str().map(str::len), Some(40_000));
}

#[test]
fn call_json_file_flag_parses_without_inline_json() {
    let args = Args::try_parse_from([
        "meshy-dcc",
        "call",
        "godot_project__write_script",
        "--json-file",
        "payload.json",
    ])
    .expect("parse --json-file");
    let Command::Call { json_file, .. } = args.command else {
        panic!("expected call command");
    };
    assert_eq!(json_file, Some(PathBuf::from("payload.json")));
}

#[test]
fn gateway_endpoint_for_command_ensures_gateway_for_agent_control_commands() {
    let local = GatewayTarget::Local;
    let remote = GatewayTarget::Remote {
        name: "pcA".to_string(),
        endpoint: Endpoint::new(DEFAULT_BASE_URL),
    };
    assert!(
        gateway_endpoint_for_command(
            DEFAULT_BASE_URL,
            &Command::Smoke {
                url: None,
                query: "sphere".to_string(),
                limit: 5,
                timeout_secs: Some(5),
            },
            &local,
        )
        .is_some()
    );
    assert!(
        gateway_endpoint_for_command(
            DEFAULT_BASE_URL,
            &Command::Smoke {
                url: Some("http://127.0.0.1:8765/mcp".to_string()),
                query: "sphere".to_string(),
                limit: 5,
                timeout_secs: Some(5),
            },
            &local,
        )
        .is_none()
    );
    assert!(gateway_endpoint_for_command(DEFAULT_BASE_URL, &Command::Health, &local).is_some());
    // `ui` brings the local gateway up before it opens the page.
    assert!(
        gateway_endpoint_for_command(DEFAULT_BASE_URL, &Command::Ui { no_open: true }, &local)
            .is_some()
    );
    assert!(gateway_endpoint_for_command(DEFAULT_BASE_URL, &Command::List, &local).is_some());
    assert!(gateway_endpoint_for_command(DEFAULT_BASE_URL, &Command::List, &remote).is_some());
    assert!(
        gateway_endpoint_for_command(
            DEFAULT_BASE_URL,
            &Command::Search {
                query: Some("sphere".to_string()),
                query_terms: Vec::new(),
                dcc_type: None,
                instance_id: None,
                limit: None,
            },
            &local,
        )
        .is_some()
    );
    assert!(
        gateway_endpoint_for_command(
            DEFAULT_BASE_URL,
            &Command::Describe {
                tool_slug: "maya.abc12345.create_sphere".to_string(),
            },
            &local,
        )
        .is_some()
    );
    assert!(
        gateway_endpoint_for_command(
            DEFAULT_BASE_URL,
            &Command::LoadSkill {
                skill_name: Some("maya-modeling".to_string()),
                dcc_type: Some("maya".to_string()),
                dcc: None,
                instance_id: Some("abc12345".to_string()),
                activate_groups: None,
                request_json: None,
            },
            &local,
        )
        .is_some()
    );
    assert!(
        gateway_endpoint_for_command(
            DEFAULT_BASE_URL,
            &Command::Call {
                tool_slug: Some("maya.abc12345.create_sphere".to_string()),
                batch: false,
                steps: None,
                dcc_type: None,
                instance_id: None,
                arguments_json: "{}".to_string(),
                json_file: None,
                meta_json: None,
                wait: false,
                wait_timeout_secs: 600,
                timeout_secs: Some(30),
            },
            &local,
        )
        .is_some()
    );
    assert!(
        gateway_endpoint_for_command(
            DEFAULT_BASE_URL,
            &Command::WaitReady {
                dcc_type: Some("maya".to_string()),
                instance_id: Some("abc12345".to_string()),
                require: vec!["process".to_string(), "dispatcher".to_string()],
                timeout_secs: Some(30),
                interval_secs: 1,
            },
            &local,
        )
        .is_some()
    );
    assert!(
        gateway_endpoint_for_command(
            DEFAULT_BASE_URL,
            &Command::ReloadSkills {
                dcc_type: Some("maya".to_string()),
                instance_id: Some("abc12345".to_string()),
            },
            &local,
        )
        .is_some()
    );
    assert!(
        gateway_endpoint_for_command(
            DEFAULT_BASE_URL,
            &Command::StopInstance {
                dcc_type: Some("maya".to_string()),
                instance_id: Some("abc12345".to_string()),
                expected_owner: Some("release-smoke-test".to_string()),
                expected_session: Some("test".to_string()),
                operation_id: None,
                discard_unsaved: false,
            },
            &local,
        )
        .is_some()
    );
    assert!(
        gateway_endpoint_for_command(
            DEFAULT_BASE_URL,
            &Command::Search {
                query: Some("sphere".to_string()),
                query_terms: Vec::new(),
                dcc_type: None,
                instance_id: None,
                limit: None,
            },
            &remote,
        )
        .is_some()
    );
    assert!(
        gateway_endpoint_for_command(
            DEFAULT_BASE_URL,
            &Command::ReloadSkills {
                dcc_type: Some("maya".to_string()),
                instance_id: Some("abc12345".to_string()),
            },
            &remote,
        )
        .is_some()
    );
    assert!(
        gateway_endpoint_for_command(
            DEFAULT_BASE_URL,
            &Command::Update {
                action: UpdateAction::Check {
                    binary: Some("meshy-dcc-server".to_string()),
                    current_version: Some("0.0.0".to_string()),
                },
            },
            &local,
        )
        .is_some()
    );
    assert!(
        gateway_endpoint_for_command(
            DEFAULT_BASE_URL,
            &Command::Doctor {
                registry_dir: None,
                gateway_host: None,
                gateway_port: None,
                adapter_python: Vec::new(),
                adapter_catalog: None,
            },
            &local,
        )
        .is_none()
    );
    assert!(
        gateway_endpoint_for_command(
            DEFAULT_BASE_URL,
            &Command::DccTypes {
                offline: false,
                catalog: None,
                dcc_type: None,
                project: None,
            },
            &local,
        )
        .is_none()
    );
    assert!(
        gateway_endpoint_for_command(
            DEFAULT_BASE_URL,
            &Command::Marketplace {
                action: MarketplaceAction::List,
            },
            &local,
        )
        .is_none()
    );
    assert!(
        gateway_endpoint_for_command(
            DEFAULT_BASE_URL,
            &Command::Marketplace {
                action: MarketplaceAction::Install {
                    name: "meshy-dcc-maya-mgear".to_string(),
                    dcc: Some("maya".to_string()),
                    target: None,
                    reload: true,
                    sources: Vec::new(),
                    force: false,
                    skip_validation: false,
                },
            },
            &local,
        )
        .is_some()
    );
    assert!(
        gateway_endpoint_for_command(
            DEFAULT_BASE_URL,
            &Command::Marketplace {
                action: MarketplaceAction::Install {
                    name: "meshy-dcc-maya-mgear".to_string(),
                    dcc: Some("maya".to_string()),
                    target: None,
                    reload: false,
                    sources: Vec::new(),
                    force: false,
                    skip_validation: false,
                },
            },
            &local,
        )
        .is_none()
    );
    assert!(
        gateway_endpoint_for_command(
            DEFAULT_BASE_URL,
            &Command::Gateway {
                action: Some(GatewayAction::Status(GatewayStatusArgs {
                    host: None,
                    port: None,
                    registry_dir: None,
                })),
                daemon: default_gateway_daemon_args(),
            },
            &local,
        )
        .is_none()
    );
}

#[test]
fn call_parses_configurable_request_timeout() {
    let args = Args::parse_from([
        "meshy-dcc",
        "call",
        "blender.abc12345.render",
        "--timeout-secs",
        "120",
    ]);

    let Command::Call { timeout_secs, .. } = args.command else {
        panic!("expected call command");
    };
    assert_eq!(timeout_secs, Some(120));
}

#[test]
fn call_default_timeout_is_not_treated_as_explicit() {
    let args = Args::parse_from(["meshy-dcc", "call", "blender.abc12345.render"]);

    let Command::Call { timeout_secs, .. } = &args.command else {
        panic!("expected call command");
    };
    assert_eq!(*timeout_secs, None);
    assert!(!command_has_distinct_per_timeout(&args.command, Some(30)));
}

#[test]
fn feedback_parses_dead_instance_correlation() {
    let args = Args::parse_from([
        "meshy-dcc",
        "feedback",
        "--tool-name",
        "houdini.ui_control__act",
        "--intent",
        "Open the render menu",
        "--blocker",
        "The owner exited",
        "--severity",
        "suggestion",
        "--dcc-type",
        "houdini",
        "--instance-id",
        "abc12345",
        "--request-id",
        "request-42",
        "--job-id",
        "job-42",
    ]);

    let Command::Feedback(feedback) = args.command else {
        panic!("expected feedback command");
    };
    assert_eq!(feedback.severity, FeedbackSeverity::Suggestion);
    assert_eq!(feedback.dcc_type.as_deref(), Some("houdini"));
    assert_eq!(feedback.instance_id.as_deref(), Some("abc12345"));
    assert_eq!(feedback.request_id.as_deref(), Some("request-42"));
    assert_eq!(feedback.job_id.as_deref(), Some("job-42"));
}

#[test]
fn feedback_report_still_requires_legacy_required_fields() {
    let args = Args::try_parse_from(["meshy-dcc", "feedback", "--severity", "blocked"])
        .expect("parse feedback command before conditional validation");
    let Command::Feedback(feedback) = args.command else {
        panic!("expected feedback command");
    };
    assert_eq!(
        feedback.validate(),
        Err("--tool-name is required when filing feedback".to_string())
    );
}

#[test]
fn feedback_list_parses_bounded_gateway_query() {
    let args = Args::try_parse_from([
        "meshy-dcc",
        "feedback",
        "list",
        "--range",
        "24h",
        "--dcc",
        "houdini",
        "--severity",
        "workaround_found",
        "--limit",
        "25",
        "--json",
    ])
    .expect("parse feedback list");

    let Command::Feedback(feedback) = args.command else {
        panic!("expected feedback command");
    };
    let FeedbackAction::List(query) = feedback.action.expect("feedback action") else {
        panic!("expected feedback list action");
    };
    assert_eq!(query.range, "24h");
    assert_eq!(query.dcc.as_deref(), Some("houdini"));
    assert_eq!(query.severity.as_deref(), Some("workaround_found"));
    assert_eq!(query.limit, Some(25));
    assert!(query.json);
}

#[test]
fn feedback_list_accepts_finding_schema_severity_vocabulary() {
    let args = Args::try_parse_from(["meshy-dcc", "feedback", "list", "--severity", "degraded"])
        .expect("parse finding-schema severity");

    let Command::Feedback(feedback) = args.command else {
        panic!("expected feedback command");
    };
    let FeedbackAction::List(query) = feedback.action.expect("feedback action") else {
        panic!("expected feedback list action");
    };
    assert_eq!(query.severity.as_deref(), Some("degraded"));
}

#[test]
fn feedback_export_defaults_to_seven_days_and_endpoint_maximum() {
    let args =
        Args::try_parse_from(["meshy-dcc", "feedback", "export"]).expect("parse feedback export");

    let Command::Feedback(feedback) = args.command else {
        panic!("expected feedback command");
    };
    let FeedbackAction::Export(query) = feedback.action.expect("feedback action") else {
        panic!("expected feedback export action");
    };
    let request = query.into_request(1_000);
    assert_eq!(request.range, "7d");
    assert_eq!(request.limit, 1_000);
    assert_eq!(request.dcc_type, None);
    assert_eq!(request.severity, None);
}

#[test]
fn feedback_route_parses_as_an_offline_json_command() {
    let args = Args::try_parse_from([
        "meshy-dcc",
        "feedback",
        "route",
        "finding.json",
        "--catalog",
        "catalog.yml",
        "--json",
    ])
    .expect("parse feedback route");

    let Command::Feedback(feedback) = args.command else {
        panic!("expected feedback command");
    };
    assert!(!feedback.requires_gateway());
    let FeedbackAction::Route(route) = feedback.action.expect("feedback action") else {
        panic!("expected feedback route action");
    };
    assert_eq!(route.finding, PathBuf::from("finding.json"));
    assert_eq!(route.catalog, Some(PathBuf::from("catalog.yml")));
    assert!(route.json);
}

#[test]
fn feedback_bundle_is_no_auto_gateway_and_enforces_tail_bounds() {
    let args = Args::try_parse_from([
        "meshy-dcc",
        "feedback",
        "bundle",
        "finding.json",
        "--install-report",
        "install-report.json",
        "--dcc-pid",
        "4321",
        "--host-error-lines",
        "200",
        "--json",
    ])
    .expect("parse feedback bundle");

    let Command::Feedback(feedback) = args.command else {
        panic!("expected feedback command");
    };
    assert!(!feedback.requires_gateway());
    let FeedbackAction::Bundle(bundle) = feedback.action.expect("feedback action") else {
        panic!("expected feedback bundle action");
    };
    assert_eq!(bundle.finding, PathBuf::from("finding.json"));
    assert_eq!(
        bundle.install_report,
        Some(PathBuf::from("install-report.json"))
    );
    assert_eq!(bundle.dcc_pid, Some(4321));
    assert_eq!(bundle.host_error_lines, 200);
    assert!(bundle.json);

    assert!(
        Args::try_parse_from([
            "meshy-dcc",
            "feedback",
            "bundle",
            "finding.json",
            "--host-error-lines",
            "201",
        ])
        .is_err()
    );
}

#[test]
fn feedback_file_is_offline_by_default_and_requires_exclusive_decisions() {
    let args = Args::try_parse_from([
        "meshy-dcc",
        "feedback",
        "file",
        "finding.json",
        "--existing",
        "42",
        "--json",
    ])
    .expect("parse feedback file");

    let Command::Feedback(feedback) = args.command else {
        panic!("expected feedback command");
    };
    assert!(!feedback.requires_gateway());
    let FeedbackAction::File(file) = feedback.action.expect("feedback action") else {
        panic!("expected feedback file action");
    };
    assert_eq!(file.finding, PathBuf::from("finding.json"));
    assert_eq!(file.existing, Some(42));
    assert!(!file.create);
    assert!(!file.yes);
    assert!(file.json);

    assert!(
        Args::try_parse_from([
            "meshy-dcc",
            "feedback",
            "file",
            "finding.json",
            "--existing",
            "42",
            "--create",
        ])
        .is_err()
    );
}

#[test]
fn call_contract_parses_wait_for_async_job() {
    let args = Args::parse_from([
        "meshy-dcc",
        "call",
        "unity.abc12345.run_tests",
        "--wait",
        "--wait-timeout-secs",
        "90",
    ]);

    let Command::Call {
        wait,
        wait_timeout_secs,
        ..
    } = args.command
    else {
        panic!("expected call command");
    };
    assert!(wait);
    assert_eq!(wait_timeout_secs, 90);
}

#[test]
fn gateway_daemon_start_defaults_to_persistent_daemon() {
    let args = Args::parse_from(["meshy-dcc", "gateway", "daemon", "start"]);

    let Command::Gateway {
        action:
            Some(GatewayAction::Daemon {
                action: GatewayDaemonAction::Start(start),
            }),
        ..
    } = args.command
    else {
        panic!("expected gateway daemon start");
    };

    assert_eq!(start.gateway_idle_timeout_secs, 0);
    assert_eq!(start.remote_host, "127.0.0.1");
    assert_eq!(start.remote_port, 0);
}

#[test]
fn gateway_daemon_restart_defaults_to_persistent_daemon() {
    let args = Args::parse_from(["meshy-dcc", "gateway", "daemon", "restart"]);

    let Command::Gateway {
        action:
            Some(GatewayAction::Daemon {
                action: GatewayDaemonAction::Restart(restart),
            }),
        ..
    } = args.command
    else {
        panic!("expected gateway daemon restart");
    };

    assert_eq!(restart.start.gateway_idle_timeout_secs, 0);
    assert_eq!(restart.stop_timeout_secs, 10);
}

/// Users and agents type `gateway restart`; it does what `gateway daemon restart` does.
#[test]
fn gateway_restart_is_gateway_daemon_restart() {
    use super::gateway_cmd::{GatewayAddress, gateway_daemon_request};
    use crate::application::gateway_ctrl::GatewayDaemonRequest;

    let args = Args::parse_from(["meshy-dcc", "gateway", "restart", "--port", "19886"]);
    let Command::Gateway {
        action: Some(GatewayAction::Restart(restart)),
        ..
    } = args.command
    else {
        panic!("expected gateway restart");
    };
    let request = gateway_daemon_request(
        GatewayDaemonAction::Restart(restart),
        &GatewayAddress::for_base_url("http://127.0.0.1:19765"),
    );
    let GatewayDaemonRequest::Restart {
        start,
        stop_timeout_secs,
    } = request
    else {
        panic!("expected a restart request");
    };
    assert_eq!((start.port, start.gateway_idle_timeout_secs), (19886, 0));
    assert_eq!(stop_timeout_secs, 10);
}

#[test]
fn agent_hot_commands_skip_the_marketplace_check() {
    let hot = |argv: &[&str]| super::is_hot_command(&Args::parse_from(argv).command);
    assert!(hot(&["meshy-dcc", "search", "--dcc-type", "blender"]));
    assert!(hot(&["meshy-dcc", "list"]));
    assert!(hot(&["meshy-dcc", "describe", "blender.abcd1234.tool"]));
    assert!(!hot(&["meshy-dcc", "health"]));
    assert!(!hot(&["meshy-dcc", "dcc-types"]));
}

#[test]
fn update_apply_restarts_unless_told_not_to() {
    let parse = |argv: &[&str]| match Args::parse_from(argv).command {
        Command::Update {
            action: UpdateAction::Apply { yes, no_restart },
        } => (yes, no_restart),
        _ => panic!("expected update apply"),
    };
    assert_eq!(
        parse(&["meshy-dcc", "update", "apply", "--yes"]),
        (true, false)
    );
    assert_eq!(
        parse(&["meshy-dcc", "update", "apply", "--yes", "--no-restart"]),
        (true, true)
    );
}

/// `doctor` probes the gateway every other command uses unless `--gateway-host`
/// or `--gateway-port` name another, so a test's `MESHY_DCC_GATEWAY_PORT` is
/// not reported as the user's 19765.
#[test]
fn doctor_probes_the_cli_gateway_by_default() {
    use crate::application::doctor::DoctorContext;
    use crate::application::gateway_profile::GatewayProfileStore;

    let probe = |argv: &[&str]| {
        let Command::Doctor {
            gateway_host,
            gateway_port,
            ..
        } = Args::parse_from(argv).command
        else {
            panic!("expected doctor");
        };
        let context = DoctorContext::new(
            std::path::PathBuf::from("profiles.json"),
            GatewayProfileStore::default(),
            GatewayTarget::Local,
            None,
            true,
            false,
            &Endpoint::new(default_base_url(Some("19884"))),
        )
        .expect("doctor context");
        let request = context.request(None, gateway_host, gateway_port);
        (request.gateway_host, request.gateway_port)
    };

    assert_eq!(
        probe(&["meshy-dcc", "doctor"]),
        ("127.0.0.1".to_string(), 19884)
    );
    assert_eq!(
        probe(&["meshy-dcc", "doctor", "--gateway-port", "19885"]).1,
        19885
    );
}

/// `gateway stop`/`status` act on the gateway every other command uses, so a
/// test's `MESHY_DCC_BASE_URL` or `MESHY_DCC_GATEWAY_PORT` never reaches the
/// user's 19765.
#[test]
fn gateway_stop_and_status_follow_the_cli_gateway() {
    use super::gateway_cmd::{GatewayAddress, gateway_daemon_request};
    use crate::application::gateway_ctrl::GatewayDaemonRequest;

    let target = |argv: &[&str], base_url: &str| {
        let Command::Gateway {
            action: Some(GatewayAction::Daemon { action }),
            ..
        } = Args::parse_from(argv).command
        else {
            panic!("expected a gateway daemon command");
        };
        match gateway_daemon_request(action, &GatewayAddress::for_base_url(base_url)) {
            GatewayDaemonRequest::Stop(request) => (request.host, request.port),
            GatewayDaemonRequest::Status(request) => (request.host, request.port),
            other => panic!("unexpected request {other:?}"),
        }
    };
    let stop = ["meshy-dcc", "gateway", "daemon", "stop"];
    let status = ["meshy-dcc", "gateway", "daemon", "status"];

    let base_url = "http://127.0.0.1:19883";
    assert_eq!(target(&stop, base_url), ("127.0.0.1".to_string(), 19883));
    assert_eq!(target(&status, base_url), ("127.0.0.1".to_string(), 19883));

    let from_port_env = default_base_url(Some("19884"));
    assert_eq!(from_port_env, "http://127.0.0.1:19884");
    assert_eq!(target(&stop, &from_port_env).1, 19884);

    assert_eq!(default_base_url(None), DEFAULT_BASE_URL);
    assert_eq!(default_base_url(Some("not-a-port")), DEFAULT_BASE_URL);
    assert_eq!(target(&status, "https://gateway.example:443").1, 19765);
    let explicit = [
        "meshy-dcc",
        "gateway",
        "daemon",
        "stop",
        "--host",
        "0.0.0.0",
        "--port",
        "19885",
    ];
    assert_eq!(target(&explicit, base_url), ("0.0.0.0".to_string(), 19885));
}

/// `AmbiguousReuse` tells the operator to pass `--instance-id`, so the flag has
/// to exist or the advertised recovery step fails with an unknown argument.
#[test]
fn start_instance_accepts_the_advertised_instance_id_flag() {
    let args = Args::try_parse_from([
        "meshy-dcc",
        "start-instance",
        "--dcc-type",
        "unity",
        "--project",
        "/work/MyProject",
        "--instance-id",
        "11111111-2222-3333-4444-555555555555",
    ])
    .expect("--instance-id must parse on start-instance");

    let Command::StartInstance { instance_id, .. } = args.command else {
        panic!("expected start-instance");
    };
    assert_eq!(
        instance_id.as_deref(),
        Some("11111111-2222-3333-4444-555555555555")
    );
}

#[test]
fn start_instance_omits_instance_id_by_default() {
    let args = Args::try_parse_from([
        "meshy-dcc",
        "start-instance",
        "--dcc-type",
        "unity",
        "--project",
        "/work/MyProject",
    ])
    .expect("start-instance must parse without --instance-id");

    let Command::StartInstance { instance_id, .. } = args.command else {
        panic!("expected start-instance");
    };
    assert_eq!(instance_id, None);
}

#[cfg(feature = "gateway")]
fn default_gateway_daemon_args() -> cli_args::GatewayDaemonCliArgs {
    meshy_dcc_sidecar::gateway_daemon::GatewayArgs {
        host: "127.0.0.1".to_string(),
        port: 19765,
        name: None,
        remote_host: "127.0.0.1".to_string(),
        remote_port: 59765,
        registry_dir: None,
        no_admin: None,
        admin_path: "/admin".to_string(),
        stale_timeout_secs: 30,
        relay_sources: Vec::new(),
        gateway_persist: None,
        standby: false,
        gateway_idle_timeout_secs: Some(30),
        semantic_search_enabled: None,
        daemon: false,
        pidfile: None,
        restart: false,
    }
}

#[cfg(not(feature = "gateway"))]
fn default_gateway_daemon_args() -> cli_args::GatewayDaemonCliArgs {
    cli_args::GatewayDaemonCliArgs::default()
}

#[test]
fn suggested_commands_repeat_the_global_flags_they_lack() {
    let flags = vec![
        vec!["--gateway".to_string(), "local".to_string()],
        vec!["--no-auto-gateway".to_string()],
    ];
    let mut value = serde_json::json!({
        "next_action": {"command": ["meshy-dcc", "--output", "json", "stop-instance"]},
        "next_steps": [
            {"command": ["meshy-dcc", "--gateway", "remote", "doctor"]},
            {"command": ["open", "-a", "Blender"]}
        ]
    });

    repeat_global_flags(&mut value, &flags);

    assert_eq!(
        value["next_action"]["command"],
        serde_json::json!([
            "meshy-dcc",
            "--gateway",
            "local",
            "--no-auto-gateway",
            "--output",
            "json",
            "stop-instance"
        ])
    );
    assert_eq!(
        value["next_steps"][0]["command"],
        serde_json::json!([
            "meshy-dcc",
            "--no-auto-gateway",
            "--gateway",
            "remote",
            "doctor"
        ])
    );
    assert_eq!(
        value["next_steps"][1]["command"],
        serde_json::json!(["open", "-a", "Blender"])
    );
}

#[test]
fn cli_entry_futures_fit_comfortably_within_windows_stack_budget() {
    // Windows MSVC defaults the main thread to 1 MiB. Keep top-level CLI
    // async state machines boxed well below that ceiling so debug builds
    // cannot regress into STATUS_STACK_OVERFLOW.
    const MAX_FUTURE_BYTES: usize = 64 * 1024;

    let run_future = super::run();
    let run_size = std::mem::size_of_val(&run_future);
    drop(run_future);

    let args = Args::parse_from(["meshy-dcc", "list"]);
    let dispatch_future = super::run_with_args(args);
    let dispatch_size = std::mem::size_of_val(&dispatch_future);
    drop(dispatch_future);

    assert!(
        run_size <= MAX_FUTURE_BYTES,
        "cli::run() future grew to {run_size} bytes (limit {MAX_FUTURE_BYTES})"
    );
    assert!(
        dispatch_size <= MAX_FUTURE_BYTES,
        "cli::run_with_args() future grew to {dispatch_size} bytes (limit {MAX_FUTURE_BYTES})"
    );
}

#[test]
fn multicall_subcommands_parse_across_all_feature_builds() {
    for argv in [
        &[
            "meshy-dcc",
            "serve",
            "--app",
            "blender",
            "--gateway-port",
            "0",
        ][..],
        &[
            "meshy-dcc",
            "server",
            "--app",
            "maya",
            "--gateway-port",
            "0",
        ][..],
        &[
            "meshy-dcc",
            "auto",
            "--app",
            "houdini",
            "--gateway-port",
            "0",
        ][..],
        &[
            "meshy-dcc",
            "sidecar",
            "--dcc",
            "maya",
            "--host-rpc",
            "commandport://127.0.0.1:7001",
            "--watch-pid",
            "1",
        ][..],
        &["meshy-dcc", "translate", "--stdio", "echo hi"][..],
        &["meshy-dcc", "capture", "diff", "a.jsonl", "b.jsonl"][..],
        &["meshy-dcc", "catalog", "search", "--query", "blender"][..],
    ] {
        Args::try_parse_from(argv).unwrap_or_else(|err| panic!("failed to parse {argv:?}: {err}"));
    }
}

#[cfg(not(feature = "gateway"))]
#[tokio::test]
async fn client_only_build_refuses_gateway_and_server_subcommands_cleanly() {
    use crate::domain::refusal::Refusal;

    for argv in [
        &["meshy-dcc", "serve", "--app", "blender"][..],
        &["meshy-dcc", "server"][..],
        &["meshy-dcc", "sidecar", "--dcc", "maya"][..],
        &["meshy-dcc", "translate", "--stdio", "echo"][..],
        &["meshy-dcc", "capture", "diff", "a", "b"][..],
        &["meshy-dcc", "gateway"][..],
        &["meshy-dcc", "service", "install"][..],
    ] {
        let args = Args::try_parse_from(argv).expect("should parse in client-only build");
        let err = super::run_with_args(args)
            .await
            .expect_err("should refuse in client-only build");
        let refusal = err.downcast_ref::<Refusal>().expect("structured refusal");
        assert_eq!(refusal.reason, "feature_disabled", "{argv:?}");
        assert!(
            refusal.message.contains("client-only"),
            "{argv:?}: {}",
            refusal.message
        );
    }
}

#[cfg(not(feature = "meshy-cloud"))]
#[tokio::test]
async fn build_without_meshy_cloud_refuses_auth_assets_and_cloud_imports_before_gateway() {
    use crate::domain::refusal::Refusal;

    for argv in [
        &["meshy-dcc", "auth", "status"][..],
        &["meshy-dcc", "assets", "list"][..],
        &[
            "meshy-dcc",
            "--base-url",
            "http://127.0.0.1:9",
            "import",
            "--instance-id",
            "11111111",
            "--url",
            "https://assets.meshy.ai/models/1/hero.glb",
        ][..],
        &[
            "meshy-dcc",
            "--base-url",
            "http://127.0.0.1:9",
            "import",
            "--instance-id",
            "11111111",
            "--task-id",
            "task-1",
            "--format",
            "glb",
        ][..],
    ] {
        let args = Args::try_parse_from(argv).expect("should parse without meshy-cloud");
        let err = super::run_with_args(args)
            .await
            .expect_err("should refuse without meshy-cloud");
        let refusal = err.downcast_ref::<Refusal>().expect("structured refusal");
        assert_eq!(refusal.reason, "feature_disabled", "{argv:?}");
        assert!(
            refusal.message.contains("meshy-cloud"),
            "{argv:?}: {}",
            refusal.message
        );
    }
}
