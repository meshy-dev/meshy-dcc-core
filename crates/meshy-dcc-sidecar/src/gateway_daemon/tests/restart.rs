use super::*;
use tokio::time::Instant;

const CHILD: u32 = 12345;

fn restart_args(dir: &std::path::Path) -> GatewayArgs {
    let mut args = standby_args(45123, dir, "replacement", false);
    args.pidfile = Some(dir.join("gateway.pid"));
    args
}

#[tokio::test]
async fn healthy_port_before_pid_publication_reports_the_other_listener() {
    let dir = tempfile::tempdir().unwrap();
    let args = restart_args(dir.path());
    let error = verify_replacement(&args, CHILD, Instant::now(), |_| vec![789])
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("another one that this command did not start"),
        "{error}"
    );
    assert!(error.contains("process 789"), "{error}");
}

#[tokio::test]
async fn waits_for_a_late_or_incomplete_pidfile_after_health() {
    for initial in [None, Some(""), Some("123")] {
        let dir = tempfile::tempdir().unwrap();
        let args = restart_args(dir.path());
        let path = args.pidfile.as_ref().unwrap();
        if let Some(bytes) = initial {
            std::fs::write(path, bytes).unwrap();
        }
        // Poll the verifier before publishing the full PID, without a timer race.
        let (result, ()) = tokio::join!(
            biased;
            verify_replacement(&args, CHILD, Instant::now() + Duration::from_secs(5), |_| {
                assert_eq!(meshy_dcc_gateway_ensure::read_pid_from_pidfile(Some(path)), Some(CHILD));
                vec![CHILD]
            }),
            async { std::fs::write(path, format!("{CHILD}\n")).unwrap() }
        );
        assert_eq!(result.unwrap(), CHILD);
    }
}

#[tokio::test]
async fn a_partial_pid_matching_another_listener_never_proves_ownership() {
    let dir = tempfile::tempdir().unwrap();
    let args = restart_args(dir.path());
    std::fs::write(args.pidfile.as_ref().unwrap(), "123").unwrap();
    let error = verify_replacement(&args, CHILD, Instant::now(), |_| vec![123])
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("process 123"), "{error}");
}

#[tokio::test]
async fn only_an_active_registration_proves_ownership_without_a_port_lookup() {
    for role in ["active", "challenger"] {
        let dir = tempfile::tempdir().unwrap();
        let args = restart_args(dir.path());
        let registry = FileRegistry::new(dir.path()).unwrap();
        let mut entry = ServiceEntry::new(GATEWAY_SENTINEL_DCC_TYPE, &args.host, args.port);
        entry.metadata.insert("gateway_role".into(), role.into());
        entry
            .metadata
            .insert("gateway_process_pid".into(), CHILD.to_string());
        registry.register(entry).unwrap();
        meshy_dcc_gateway_ensure::write_pidfile(args.pidfile.as_ref().unwrap(), CHILD).unwrap();
        let result = verify_replacement(&args, CHILD, Instant::now(), |_| vec![]).await;
        assert_eq!(result.is_ok(), role == "active", "{role}: {result:?}");
    }
}
