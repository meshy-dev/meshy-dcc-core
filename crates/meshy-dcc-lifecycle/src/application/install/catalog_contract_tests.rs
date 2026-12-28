//! Service contracts after the separate cryptographic verification boundary.
use super::*;
use crate::domain::install_catalog::CatalogProvenance;

fn request() -> InstallRequest {
    InstallRequest {
        dcc_type: "godot".into(),
        version: None,
        catalog_path: None,
        python: None,
        dcc_path: None,
        plugin_source: None,
        adobe_debug_root: None,
        project: None,
    }
}

fn service(source: CatalogSource, expires_at: u64) -> InstallService {
    let mut entries = meshy_dcc_catalog::load_from_str(FIXTURE_CATALOG).unwrap();
    let entry = entries
        .iter_mut()
        .find(|entry| entry.name == "meshy-dcc-godot")
        .unwrap();
    let old_version = entry.version.replace("7.7.7".into()).unwrap();
    let install = entry.install.as_mut().unwrap();
    install.url = install
        .url
        .as_ref()
        .map(|url| url.replace(&old_version, "7.7.7"));
    let latest_checked = source == CatalogSource::Remote;
    let mut service = InstallService::bundled();
    service.require_fresh_catalog = true;
    service.auto_install_policy.enabled = true;
    service.catalog_snapshot = Some(catalog::ResolvedCatalog {
        entries,
        provenance: CatalogProvenance {
            latest_checked,
            issued_at: Some(1),
            expires_at: Some(expires_at),
            sha256: Some("a".repeat(64)),
            source_revision: Some("b".repeat(40)),
            source,
        },
    });
    service
}

#[test]
fn discovery_and_plan_share_the_refreshed_version_and_locked_artifact() {
    let service = service(CatalogSource::Remote, u64::MAX);
    let listing = service.dcc_types(None).unwrap();
    let godot = listing
        .dcc_types
        .iter()
        .find(|item| item.dcc_type == "godot")
        .unwrap();
    assert_eq!(godot.adapters[0].version.as_deref(), Some("7.7.7"));
    let plan = service.plan(request()).unwrap();
    assert_eq!(plan.version.as_deref(), Some("7.7.7"));
    assert!(
        plan.adapter
            .install
            .unwrap()
            .url
            .unwrap()
            .contains("7.7.7-py3-none-any.whl")
    );
    assert!(plan.catalog.unwrap().latest_checked);
}

#[test]
fn host_package_version_is_checked_before_planning_or_execution() {
    let mut service = service(CatalogSource::Remote, u64::MAX);
    let mut entry: CatalogEntry =
        serde_json::from_value(local_host_package_entry("meshy-dcc-maya", "maya")).unwrap();
    entry.version = Some("0.1.7".into());
    let install = entry.install.as_mut().unwrap();
    install.select_platform("windows-x86_64").unwrap();
    install.platforms.clear();
    service.catalog_snapshot.as_mut().unwrap().entries = vec![entry];
    let install = |version: Option<&str>| InstallRequest {
        dcc_type: "maya".into(),
        version: version.map(str::to_owned),
        ..request()
    };

    let error = service
        .plan(install(Some("0.1.6")))
        .unwrap_err()
        .to_string();
    assert!(error.contains("0.1.7") && error.contains("without --version"));
    let report = service.execute(install(Some("0.1.6")), true);
    assert_eq!(report.stage, "preflight");
    assert!(report.steps.is_empty());
    let failure = report.error.unwrap();
    assert_eq!(failure.code, "INSTALL_PLAN_FAILED");
    assert_eq!(failure.message, Some(error));

    for version in [None, Some("0.1.7"), Some(" 0.1.7 ")] {
        let plan = service.plan(install(version)).unwrap();
        assert_eq!(plan.version.as_deref(), Some("0.1.7"));
        assert_eq!(plan.version, plan.adapter.version);
    }
}

#[test]
fn default_catalog_fallback_reports_bundled_and_cannot_bypass_freshness() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("catalog.json");
    for contents in [None, Some(r#"{"entries":[]}"#)] {
        if let Some(contents) = contents {
            std::fs::write(&path, contents).unwrap();
        }
        let mut service = InstallService::new(path.clone());
        service.require_fresh_catalog = true;
        service.auto_install_policy.enabled = true;
        let provenance = service.catalog_provenance(None);
        assert_eq!(provenance.source, CatalogSource::Bundled);
        assert!(!provenance.latest_checked);
        assert_eq!(provenance.sha256, Some(super::catalog::bundled_sha256()));
        // The gate must hold whatever the bundled entries are, so plan an
        // upstream adapter under the fallback's provenance.
        let entries = meshy_dcc_catalog::load_from_str(FIXTURE_CATALOG).unwrap();
        let mut plan = InstallPlanner::plan(&entries, request()).unwrap();
        plan.catalog = Some(provenance);
        let report = service.execute_plan_with(
            &plan,
            true,
            |_, _| panic!("fallback must not execute"),
            |_| panic!("no rollback"),
        );
        assert_eq!(report.error.unwrap().code, "INSTALL_CATALOG_UNAVAILABLE");
    }
}

#[test]
fn existing_default_and_requested_catalogs_report_explicit_source() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("catalog.yml");
    std::fs::write(&path, FIXTURE_CATALOG).unwrap();
    let default_plan = InstallService::new(path.clone()).plan(request()).unwrap();
    assert_eq!(
        default_plan.catalog.unwrap().source,
        CatalogSource::Explicit
    );
    let mut explicit = request();
    explicit.catalog_path = Some(path);
    let refreshed = service(CatalogSource::Remote, u64::MAX);
    let explicit_plan = refreshed.plan(explicit).unwrap();
    assert_eq!(
        explicit_plan.catalog.unwrap().source,
        CatalogSource::Explicit
    );
    assert_eq!(explicit_plan.version, default_plan.version);
    let mut missing = request();
    missing.catalog_path = Some(root.path().join("missing.yml"));
    assert!(refreshed.plan(missing).is_err());
}

#[test]
fn invalid_refresh_never_silently_uses_bundled_metadata() {
    let mut service = InstallService::bundled();
    service.catalog_error = Some("signature verification failed".into());
    assert!(service.plan(request()).is_err());
    assert!(service.dcc_types(None).is_err());
    let report = service.execute(request(), true);
    assert_eq!(report.stage, "preflight");
    assert!(report.steps.is_empty());
    assert_eq!(report.error.unwrap().code, "INSTALL_CATALOG_UNAVAILABLE");
    assert_eq!(
        report.catalog.unwrap(),
        CatalogProvenance::local(CatalogSource::Unavailable)
    );
    assert_eq!(
        service.catalog_provenance(None).source,
        CatalogSource::Unavailable
    );
}

#[test]
fn implicit_offline_fallback_cannot_execute_without_explicit_offline_selection() {
    let mut service = service(CatalogSource::Cache, u64::MAX);
    let plan = service.plan(request()).unwrap();
    let report = service.execute_plan_with(
        &plan,
        true,
        |_, _| panic!("no mutation"),
        |_| panic!("no rollback"),
    );
    assert_eq!(report.error.unwrap().code, "INSTALL_CATALOG_UNAVAILABLE");
    service.require_fresh_catalog = false;
    let report = service.execute_plan_with(
        &plan,
        true,
        |_, _| Ok(StepExecution::Deferred),
        |_| panic!("no rollback"),
    );
    assert_eq!(report.stage, "complete");
    assert_eq!(report.catalog.unwrap().source, CatalogSource::Cache);
}

#[test]
fn expiry_is_rechecked_before_the_first_mutation() {
    let service = service(CatalogSource::Remote, 1);
    let plan = service.plan(request()).unwrap();
    let report = service.execute_plan_with(
        &plan,
        true,
        |_, _| panic!("no mutation"),
        |_| panic!("no rollback"),
    );
    assert_eq!(report.error.unwrap().code, "INSTALL_CATALOG_EXPIRED");
    assert_eq!(report.exit_code, 10);
}

// ── local catalog snapshots (`--catalog <file>` and the default path) ──────────

const PLATFORMS: [&str; 3] = ["macos-arm64", "windows-x86_64", "linux-x86_64"];

/// A host-package adapter shaped like the bundled ones: a build per platform,
/// the current one served from loopback as `scripts/release/local_test_catalog.py`
/// writes it.
fn local_host_package_entry(name: &str, dcc_type: &str) -> serde_json::Value {
    let current = meshy_dcc_updater::meshy_release::current_platform();
    let platforms: serde_json::Map<String, serde_json::Value> = PLATFORMS
        .iter()
        .map(|platform| {
            let file = format!("{name}-{platform}.zip");
            let build = if Some(*platform) == current {
                serde_json::json!({
                    "url": format!("http://127.0.0.1:8765/{file}"),
                    "sha256": "a".repeat(64),
                    "dcc_paths": [format!("/opt/{dcc_type}/bin/{dcc_type}")]
                })
            } else {
                serde_json::json!({
                    "url": format!("https://example.invalid/{file}"),
                    "sha256": "b".repeat(64),
                    "mirrors": [format!("https://mirror.example.invalid/{file}")]
                })
            };
            ((*platform).to_string(), build)
        })
        .collect();
    serde_json::json!({
        "name": name,
        "description": format!("{dcc_type} adapter fixture"),
        "dcc": [dcc_type],
        "tags": ["adapter"],
        "version": "1.0.0",
        "policy": {"installation": "available"},
        "install": {
            "type": "host-package",
            "platforms": platforms,
            "host": {
                "uninstall": [["{dcc_path}", "remove", name]],
                "steps": [["{dcc_path}", "install", "{package}"]],
                "launch": ["{executable}"]
            }
        }
    })
}

/// Documents that hold a valid `godot` adapter next to one invalid entry, or
/// that are not one catalog collection at all.
fn invalid_local_catalogs() -> Vec<(&'static str, String)> {
    let selected = local_host_package_entry("meshy-dcc-godot", "godot");
    let other = local_host_package_entry("meshy-dcc-blender", "blender");
    let with = |edit: &dyn Fn(&mut serde_json::Value)| {
        let mut invalid = other.clone();
        edit(&mut invalid);
        serde_json::json!({"version": "1", "entries": [selected.clone(), invalid]}).to_string()
    };
    vec![
        (
            "bad-digest",
            with(&|entry| {
                entry["install"]["platforms"]["windows-x86_64"]["sha256"] =
                    serde_json::json!("not-a-digest");
            }),
        ),
        (
            "remote-plain-http",
            with(&|entry| {
                entry["install"]["platforms"]["windows-x86_64"]["url"] =
                    serde_json::json!("http://example.invalid/package.zip");
            }),
        ),
        (
            "missing-host",
            with(&|entry| {
                entry["install"]
                    .as_object_mut()
                    .unwrap()
                    .remove("host")
                    .unwrap();
            }),
        ),
        (
            "empty-description",
            with(&|entry| entry["description"] = serde_json::json!("")),
        ),
        (
            "duplicate-name",
            with(&|entry| entry["name"] = serde_json::json!("MESHY-DCC-GODOT")),
        ),
        (
            "two-collections",
            serde_json::json!({"entries": [selected.clone()], "items": []}).to_string(),
        ),
        (
            "misspelled-collection",
            serde_json::json!({"version": "1", "entires": [selected.clone()]}).to_string(),
        ),
        ("no-collection", r#"{"version": "1"}"#.into()),
        ("null-collection", r#"{"entries": null}"#.into()),
        (
            "object-collection",
            serde_json::json!({"entries": selected.clone()}).to_string(),
        ),
        (
            "top-level-array",
            serde_json::json!(["1", [selected.clone()]]).to_string(),
        ),
        (
            "yaml-two-collections",
            "entries:\n  - name: one\n    description: first\nskills:\n  - name: two\n    description: second\n".into(),
        ),
        (
            "yaml-misspelled-collection",
            "version: \"1\"\nentires:\n  - name: one\n    description: first\n".into(),
        ),
    ]
}

fn install_request(catalog_path: Option<&Path>) -> InstallRequest {
    InstallRequest {
        catalog_path: catalog_path.map(Path::to_path_buf),
        ..request()
    }
}

fn assert_rejected_before_planning(service: &InstallService, path: Option<&Path>, case: &str) {
    assert!(
        matches!(service.load_entries(path), Err(InstallError::Catalog(_))),
        "{case}: catalog was accepted"
    );
    assert!(service.dcc_types(path).is_err(), "{case}");
    assert!(
        matches!(
            service.plan(install_request(path)),
            Err(InstallError::Catalog(_))
        ),
        "{case}"
    );
    assert_eq!(
        service.catalog_provenance(path).source,
        CatalogSource::Unavailable,
        "{case}"
    );
    let report = service.execute(install_request(path), true);
    assert_eq!(report.exit_code, 10, "{case}");
    assert_eq!(report.stage, "preflight", "{case}");
    assert_eq!(report.status, "failed", "{case}");
    assert!(report.steps.is_empty(), "{case}");
    assert!(!report.rollback.attempted, "{case}");
    assert!(report.receipt_path.is_none(), "{case}");
    assert_eq!(report.error.unwrap().code, "INSTALL_PLAN_FAILED", "{case}");
}

#[test]
fn invalid_local_catalogs_are_rejected_before_planning() {
    let root = tempfile::tempdir().unwrap();
    for (case, contents) in invalid_local_catalogs() {
        let path = root.path().join(format!("{case}.catalog"));
        std::fs::write(&path, contents).unwrap();
        let mut explicit = service(CatalogSource::Remote, u64::MAX);
        explicit.auto_install_policy.enabled = true;
        assert_rejected_before_planning(&explicit, Some(&path), case);
        // A default catalog path must not fall back to bundled data either.
        let mut default = InstallService::new(path.clone());
        default.auto_install_policy.enabled = true;
        assert_rejected_before_planning(&default, None, case);
    }
}

#[test]
fn missing_or_unreadable_requested_catalog_is_an_error() {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("catalog-directory");
    std::fs::create_dir(&directory).unwrap();
    let non_utf8 = root.path().join("non-utf8.catalog");
    std::fs::write(&non_utf8, [0xff, 0xfe]).unwrap();
    let mut service = service(CatalogSource::Remote, u64::MAX);
    service.auto_install_policy.enabled = true;
    for path in [root.path().join("missing.yml"), directory, non_utf8] {
        assert_rejected_before_planning(&service, Some(&path), "unreadable");
        assert!(matches!(
            service.load_entries(Some(&path)),
            Err(InstallError::Catalog(meshy_dcc_catalog::CatalogError::Io(
                _,
                _
            )))
        ));
    }
}

#[test]
fn requested_local_catalogs_keep_platform_builds_and_every_collection_alias() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("local.catalog");
    let adapter = local_host_package_entry("meshy-dcc-godot", "godot");
    let discovery_only =
        serde_json::json!({"name": "catalog-only", "description": "Discovery-only package"});
    for collection in ["entries", "items", "skills"] {
        let mut document = serde_json::json!({
            "version": "1",
            "$schema": "https://example.invalid/catalog.schema.json",
            "metadata": {"label": "kept as it is"}
        });
        document[collection] = serde_json::json!([adapter.clone(), discovery_only.clone()]);
        std::fs::write(&path, document.to_string()).unwrap();
        for service in [
            InstallService::bundled(),
            service(CatalogSource::Remote, u64::MAX),
        ] {
            let requested = Some(path.as_path());
            let entries = service.load_entries(requested).unwrap();
            assert_eq!(entries.len(), 2, "{collection}");
            assert!(entries[1].install.is_none());
            assert_eq!(
                service.catalog_provenance(requested).source,
                CatalogSource::Explicit
            );
            assert!(service.dcc_types(requested).is_ok());
            if meshy_dcc_updater::meshy_release::current_platform().is_some() {
                let install = entries[0].install.as_ref().unwrap();
                assert!(
                    install
                        .url
                        .as_deref()
                        .unwrap()
                        .starts_with("http://127.0.0.1:8765/")
                );
                assert!(install.mirrors.is_empty());
                assert_eq!(
                    install.host.as_ref().unwrap().dcc_paths,
                    ["/opt/godot/bin/godot"]
                );
                let plan = service.plan(install_request(requested)).unwrap();
                assert_eq!(plan.version.as_deref(), Some("1.0.0"));
                assert_eq!(plan.catalog.unwrap().source, CatalogSource::Explicit);
            }
        }
    }
}

/// Only a catalog the operator names may serve packages from loopback HTTP;
/// a default catalog path is held to the signed feed's rules.
#[test]
fn default_catalog_path_does_not_accept_loopback_package_urls() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("default.catalog");
    let loopback = local_host_package_entry("meshy-dcc-godot", "godot");
    std::fs::write(
        &path,
        serde_json::json!({"entries": [loopback.clone()]}).to_string(),
    )
    .unwrap();
    assert_eq!(
        InstallService::bundled()
            .load_entries(Some(&path))
            .unwrap()
            .len(),
        1
    );
    let mut default = InstallService::new(path.clone());
    default.auto_install_policy.enabled = true;
    assert_rejected_before_planning(&default, None, "loopback default catalog");

    let mut https = loopback;
    for build in https["install"]["platforms"]
        .as_object_mut()
        .unwrap()
        .values_mut()
    {
        let file = build["url"]
            .as_str()
            .unwrap()
            .rsplit('/')
            .next()
            .unwrap()
            .to_string();
        build["url"] = serde_json::json!(format!("https://example.invalid/{file}"));
    }
    std::fs::write(&path, serde_json::json!({"entries": [https]}).to_string()).unwrap();
    let default = InstallService::new(path.clone());
    assert_eq!(default.load_entries(None).unwrap().len(), 1);
    assert_eq!(
        default.catalog_provenance(None).source,
        CatalogSource::Explicit
    );
}

#[test]
fn yaml_local_catalogs_with_tags_and_metadata_are_accepted() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("local.yml");
    for text in [
        "version: \"1\"\nentries:\n  - name: catalog-only\n    description: Discovery-only entry\n",
        "!catalog\nitems: !collection\n  - name: catalog-only\n    description: Discovery-only entry\n",
        "skills:\n  - name: catalog-only\n    description: Discovery-only entry\nmetadata: !note\n  42: retained\n",
    ] {
        std::fs::write(&path, text).unwrap();
        let entries = InstallService::bundled()
            .load_entries(Some(&path))
            .unwrap_or_else(|error| panic!("{text}: {error}"));
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "catalog-only");
    }
}

/// `scripts/release/local_test_catalog.py` rewrites the bundled catalog so each
/// platform build it has a zip for is served from loopback, without mirrors,
/// and is installable. Its output must stay a valid `--catalog`.
#[test]
fn bundled_catalog_rewritten_for_local_builds_is_a_valid_local_catalog() {
    let platform = meshy_dcc_updater::meshy_release::current_platform().unwrap_or("macos-arm64");
    let mut entries =
        serde_json::to_value(meshy_dcc_catalog::load_from_str(BUNDLED_CATALOG).unwrap()).unwrap();
    let mut served = 0;
    for entry in entries.as_array_mut().unwrap() {
        let name = entry["name"].as_str().unwrap().to_string();
        let Some(build) = entry
            .pointer_mut(&format!("/install/platforms/{platform}"))
            .and_then(serde_json::Value::as_object_mut)
        else {
            continue;
        };
        build.insert(
            "url".into(),
            serde_json::json!(format!("http://127.0.0.1:8765/{name}-{platform}.zip")),
        );
        build.insert("sha256".into(), serde_json::json!("c".repeat(64)));
        build.remove("mirrors");
        entry["policy"] = serde_json::json!({"installation": "available"});
        served += 1;
    }
    // No Linux connector is published yet.
    assert!(served > 0 || cfg!(target_os = "linux"));
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("local-test-catalog.json");
    std::fs::write(
        &path,
        serde_json::to_string_pretty(&serde_json::json!({"version": "1", "entries": entries}))
            .unwrap(),
    )
    .unwrap();
    let service = InstallService::bundled();
    let loaded = service.load_entries(Some(&path)).unwrap();
    assert_eq!(
        service.catalog_provenance(Some(&path)).source,
        CatalogSource::Explicit
    );
    if served > 0 && meshy_dcc_updater::meshy_release::current_platform().is_some() {
        let blender = loaded
            .iter()
            .find(|entry| entry.name == "meshy-dcc-blender")
            .unwrap();
        let install = blender.install.as_ref().unwrap();
        assert!(
            install
                .url
                .as_deref()
                .unwrap()
                .starts_with("http://127.0.0.1:8765/")
        );
        assert!(install.mirrors.is_empty());
    }
}

#[test]
fn bundled_catalog_passes_the_local_catalog_rules() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("bundled.yml");
    std::fs::write(&path, BUNDLED_CATALOG).unwrap();
    let local = InstallService::bundled().load_entries(Some(&path)).unwrap();
    assert_eq!(local, InstallService::bundled().load_entries(None).unwrap());
}
