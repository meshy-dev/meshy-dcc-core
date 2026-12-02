//! A local `--catalog` is checked like the signed one before anything runs.

mod support;

use serde_json::{Value, json};
use support::cli_command;
use tempfile::TempDir;

fn host_package_entry(name: &str, dcc_type: &str) -> Value {
    json!({
        "name": name,
        "description": format!("{dcc_type} adapter fixture"),
        "dcc": [dcc_type],
        "tags": ["adapter"],
        "version": "1.0.0",
        "policy": {"installation": "available"},
        "install": {
            "type": "host-package",
            "url": format!("http://127.0.0.1:9/{name}.zip"),
            "sha256": "a".repeat(64),
            "host": {
                "steps": [["{dcc_path}", "install", "{package}"]],
                "launch": ["{executable}"]
            }
        }
    })
}

fn rejected_catalogs() -> Vec<(&'static str, String)> {
    let selected = host_package_entry("meshy-dcc-testhost", "testhost");
    let mut bad_digest = host_package_entry("meshy-dcc-other", "other");
    bad_digest["install"]["sha256"] = json!("not-a-digest");
    let mut duplicate = selected.clone();
    duplicate["name"] = json!("MESHY-DCC-TESTHOST");
    let pair = |other: Value| json!({"entries": [selected.clone(), other]}).to_string();
    vec![
        ("bad-digest", pair(bad_digest)),
        ("duplicate-name", pair(duplicate)),
        (
            "two-collections",
            json!({"entries": [selected.clone()], "skills": []}).to_string(),
        ),
        (
            "misspelled-collection",
            json!({"version": "1", "entires": [selected.clone()]}).to_string(),
        ),
        (
            "yaml-two-collections",
            "entries: []\nitems:\n  - name: one\n    description: first\n".into(),
        ),
    ]
}

fn install(root: &TempDir, catalog: &std::path::Path, execute: bool) -> std::process::Output {
    let mut command = cli_command();
    command
        .args(["install", "--dcc-type", "testhost", "--catalog"])
        .arg(catalog)
        .arg("--json")
        .env_remove("MESHY_DCC_INSTALL_DISABLED")
        .env("MESHY_DCC_REGISTRY_DIR", root.path().join("registry"));
    if execute {
        command.arg("--execute");
    }
    command.output().unwrap()
}

#[test]
fn rejected_catalogs_stop_install_at_preflight() {
    let root = TempDir::new().unwrap();
    let mut cases = rejected_catalogs();
    cases.push(("missing-file", String::new()));
    for (case, contents) in cases {
        let catalog = root.path().join(format!("{case}.catalog"));
        if !contents.is_empty() {
            std::fs::write(&catalog, contents).unwrap();
        }
        let output = install(&root, &catalog, true);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(
            output.status.code(),
            Some(10),
            "{case}: stdout={stdout} stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["status"], "failed", "{case}");
        assert_eq!(report["stage"], "preflight", "{case}");
        assert_eq!(report["error"]["code"], "INSTALL_PLAN_FAILED", "{case}");
        assert_eq!(report["steps"], json!([]), "{case}");
        assert_eq!(report["rollback"]["attempted"], false, "{case}");
        assert_eq!(report["receipt_path"], Value::Null, "{case}");

        let plan = install(&root, &catalog, false);
        assert!(!plan.status.success(), "{case}: plan accepted the catalog");
        let stderr = String::from_utf8_lossy(&plan.stderr);
        assert!(stderr.contains("catalog"), "{case}: {stderr}");

        let listing = cli_command()
            .args(["dcc-types", "--catalog"])
            .arg(&catalog)
            .output()
            .unwrap();
        assert!(!listing.status.success(), "{case}: dcc-types listed it");
    }
    assert!(!root.path().join("registry").exists());
}

#[test]
fn a_valid_local_catalog_still_plans() {
    let root = TempDir::new().unwrap();
    let catalog = root.path().join("catalog.json");
    std::fs::write(
        &catalog,
        json!({"version": "1", "entries": [host_package_entry("meshy-dcc-testhost", "testhost")]})
            .to_string(),
    )
    .unwrap();
    let output = install(&root, &catalog, false);
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let plan: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(plan["catalog"]["source"], "explicit");
    assert_eq!(plan["version"], "1.0.0");
    let listing = cli_command()
        .args(["dcc-types", "--catalog"])
        .arg(&catalog)
        .output()
        .unwrap();
    assert!(
        listing.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&listing.stderr)
    );
}
