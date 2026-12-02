use super::*;

fn payload() -> Payload {
    serde_json::from_value(serde_json::json!({
        "schema_version": 1,
        "source_revision": "a".repeat(40),
        "issued_at": 1000,
        "expires_at": 2000,
        "entries": [{"name":"meshy-dcc-godot", "description":"Godot adapter", "dcc":["godot"]}]
    }))
    .unwrap()
}

#[test]
fn payload_rejects_expired_future_and_unbounded_lifetimes() {
    assert!(validate_payload(&payload(), 1500, true).is_ok());
    assert!(validate_payload(&payload(), 2000, true).is_err());
    assert!(validate_payload(&payload(), 2000, false).is_ok());
    assert!(validate_payload(&payload(), 699, false).is_err());
    for expires in [999, 1000, 1000 + MAX_LIFETIME + 1] {
        let mut candidate = payload();
        candidate.expires_at = expires;
        assert!(validate_payload(&candidate, 1500, true).is_err());
    }
}

#[test]
fn payload_rejects_unknown_schema_duplicate_entries_and_mutable_revision() {
    let mut candidate = payload();
    candidate.schema_version = 2;
    assert!(validate_payload(&candidate, 1500, true).is_err());
    candidate = payload();
    candidate.entries.push(candidate.entries[0].clone());
    assert!(validate_payload(&candidate, 1500, true).is_err());
    candidate = payload();
    candidate.source_revision = "main".into();
    assert!(validate_payload(&candidate, 1500, true).is_err());
    candidate = payload();
    candidate.entries.clear();
    assert!(validate_payload(&candidate, 1500, true).is_err());
}

#[test]
fn payload_rejects_unbound_artifact_metadata() {
    let mut candidate = payload();
    candidate.entries = meshy_dcc_catalog::load_from_str(super::super::FIXTURE_CATALOG).unwrap();
    assert!(validate_payload(&candidate, 1500, true).is_ok());
    let entry = candidate
        .entries
        .iter_mut()
        .find(|entry| entry.name == "meshy-dcc-godot")
        .unwrap();
    entry.version = Some("9.9.9".into());
    assert!(validate_payload(&candidate, 1500, true).is_err());
}

fn snapshot(issued_at: u64, digest: &str) -> ResolvedCatalog {
    ResolvedCatalog {
        entries: payload().entries,
        provenance: CatalogProvenance {
            issued_at: Some(issued_at),
            sha256: Some(digest.into()),
            ..CatalogProvenance::local(CatalogSource::Remote)
        },
    }
}

#[test]
fn rejects_replay_and_same_time_equivocation() {
    let accepted = snapshot(1500, "a");
    assert!(reject_rollback(&accepted, &snapshot(1499, "a")).is_err());
    assert!(reject_rollback(&accepted, &snapshot(1500, "b")).is_err());
    assert!(reject_rollback(&accepted, &snapshot(1500, "a")).is_ok());
    assert!(reject_rollback(&accepted, &snapshot(1501, "b")).is_ok());
}

#[test]
fn rejects_unsigned_truncated_and_oversized_envelopes() {
    let unsigned = serde_json::json!({"catalog":"{}", "attestation":{}});
    assert!(verify(&serde_json::to_vec(&unsigned).unwrap(), 1500, true).is_err());
    assert!(verify(b"truncated", 1500, true).is_err());
    assert!(verify(&vec![b' '; MAX_BYTES + 1], 1500, true).is_err());
}

#[test]
fn cache_replacement_is_atomic_and_invalid_cache_cannot_be_promoted() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("catalog.json");
    assert!(read_cache(&path).unwrap().is_none());
    persist(&path, b"old").unwrap();
    persist(&path, b"new").unwrap();
    assert_eq!(read_cache(&path).unwrap().unwrap(), b"new");
    let now = now_seconds().unwrap();
    let mut replacement = snapshot(now, "x");
    replacement.provenance.expires_at = Some(now + 60);
    let expected = verify(b"new", now, false).unwrap_err().to_string();
    let error = persist_verified(&path, b"replacement", &replacement, now).unwrap_err();
    assert_eq!(error.to_string(), expected);
    assert_eq!(std::fs::read(&path).unwrap(), b"new");
}

#[test]
fn cached_resolution_is_read_only_and_rejects_untrusted_cache_instead_of_falling_back() {
    let root = tempfile::tempdir().unwrap();
    let cache = root.path().join("missing-parent/catalog.json");
    let _env = meshy_dcc_test_utils::EnvVarGuard::set("MESHY_DCC_INSTALL_CACHE", cache.to_str());
    assert_eq!(
        resolve_cached().unwrap().provenance.source,
        CatalogSource::Bundled
    );
    assert!(!cache.parent().unwrap().exists());

    std::fs::create_dir(cache.parent().unwrap()).unwrap();
    let unsigned = br#"{"catalog":"{}","attestation":{}}"#;
    std::fs::write(&cache, unsigned).unwrap();
    assert!(resolve_cached().is_err());
    assert_eq!(std::fs::read(&cache).unwrap(), unsigned);
    assert!(!cache.with_extension("lock").exists());
}

#[test]
fn authenticated_cached_metadata_preserves_revocations_and_refuses_expiry() {
    // This boundary takes authenticated snapshots; signature rejection is covered above.
    let mut accepted = snapshot(1000, "trusted-digest");
    accepted.provenance.expires_at = Some(2000);
    accepted.entries[0].policy = Some(meshy_dcc_catalog::CatalogPolicy {
        installation: "not_available".into(),
        reason: Some("withdrawn release".into()),
    });
    let observed = cached_or_bundled(Some(accepted.clone()), 1500).unwrap();
    assert_eq!(observed.provenance.source, CatalogSource::Cache);
    assert!(!observed.provenance.latest_checked);
    assert_eq!(observed.entries[0].policy, accepted.entries[0].policy);
    assert!(cached_or_bundled(Some(accepted), 2000).is_err());
}

/// One host-package entry per place a package URL can appear: the entry's
/// url and mirrors, and a platform build's url and mirrors.
fn package_url_slots(url: &str) -> [serde_json::Value; 4] {
    let sha = "a".repeat(64);
    let https = "https://cdn.example/pkg.zip";
    let host = serde_json::json!({"steps": [["{dcc_path}", "{package}"]]});
    let entry = |install: serde_json::Value| {
        serde_json::json!({"name": "meshy-dcc-probe", "description": "probe", "dcc": ["probe"],
            "install": install})
    };
    [
        entry(serde_json::json!({"type": "host-package", "url": url, "sha256": sha, "host": host})),
        entry(
            serde_json::json!({"type": "host-package", "url": https, "sha256": sha,
            "mirrors": [url], "host": host}),
        ),
        entry(serde_json::json!({"type": "host-package", "host": host,
            "platforms": {"macos-arm64": {"url": url, "sha256": sha}}})),
        entry(serde_json::json!({"type": "host-package", "host": host,
            "platforms": {"macos-arm64": {"url": https, "sha256": sha, "mirrors": [url]}}})),
    ]
}

fn payload_with(entry: serde_json::Value) -> Payload {
    let mut candidate = payload();
    candidate.entries = vec![serde_json::from_value(entry).unwrap()];
    candidate
}

/// Local catalogs may serve packages from loopback HTTP; the signed feed may not.
#[test]
fn payload_rejects_loopback_http_package_urls_that_local_catalogs_accept() {
    for slot in package_url_slots("https://cdn.example/other.zip") {
        validate_payload(&payload_with(slot), 1500, true).unwrap();
    }
    for url in [
        "http://127.0.0.1:8765/pkg.zip",
        "http://localhost/pkg.zip",
        "http://[::1]:9/pkg.zip",
    ] {
        for (index, slot) in package_url_slots(url).into_iter().enumerate() {
            let entries = payload_with(slot.clone()).entries;
            check_entries(&entries, true).unwrap_or_else(|error| {
                panic!("{url} slot {index} is not a valid local entry: {error}")
            });
            assert!(
                validate_payload(&payload_with(slot), 1500, true).is_err(),
                "signed payload accepted {url} in slot {index}"
            );
        }
    }
}
