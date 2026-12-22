use super::*;
use tempfile::TempDir;

fn write(file: PathBuf, text: &str) {
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, text).unwrap();
}

fn fixture() -> (TempDir, PathBuf, Locations) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let locations = Locations {
        config: Some(root.clone()),
        unreal: vec![root.join("UnrealEngine")],
        documents: Some(root.join("Documents")),
    };
    (temp, root, locations)
}

fn sample(text: &str, root: &Path) -> String {
    text.replace(
        "ROOT",
        root.to_string_lossy()
            .replace('\\', "/")
            .trim_start_matches("//?/"),
    )
}

fn receipt(host: &str, project: PathBuf, installed_at: u64) -> InstallReceipt {
    InstallReceipt {
        dcc_type: host.into(),
        adapter_version: "0.1.0".into(),
        core_version: "0.4.1".into(),
        project: Some(project),
        installed_at,
        package_dir: None,
    }
}

#[test]
fn hub_and_receipt_merge_without_losing_title_version_or_install() {
    let (_temp, root, locations) = fixture();
    let file = root.join("UnityHub/projects-v1.json");
    write(
        file.clone(),
        &sample(include_str!("fixtures/projects-v1.json"), &root),
    );
    assert!(collect("unity", &locations, vec![]).is_empty());
    write(root.join("Island/ProjectSettings/ProjectVersion.txt"), "");
    let projects = collect(
        "unity",
        &locations,
        vec![receipt("unity", root.join("Island"), 1)],
    );
    assert_eq!(projects.len(), 1);
    let row = serde_json::to_value(&projects[0]).unwrap();
    assert_eq!(row.as_object().unwrap().len(), 7);
    assert_eq!(row["name"], "Island Quest");
    assert_eq!(row["engine_version"], "6000.4.10f1");
    assert_eq!(row["last_modified_unix"], 1792048923);
    assert_eq!(row["source"], "unity_hub");
    assert_eq!(row["installed"], true);
    assert_eq!(row["installed_version"], "0.1.0");
    write(file, "{broken");
    assert!(collect("unity", &locations, vec![]).is_empty());
}

#[test]
fn godot_accepts_sections_and_escaped_paths_but_needs_a_project() {
    let (_temp, root, locations) = fixture();
    let file = root.join("Godot/projects.cfg");
    write(
        root.join("Garden/project.godot"),
        r#"config/features=PackedStringArray("4.7", "Forward Plus")"#,
    );
    let text = sample(include_str!("fixtures/projects.cfg"), &root);
    for contents in [text.clone(), text.replace('/', "::")] {
        write(file.clone(), &contents);
        let rows = collect("godot", &locations, vec![]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "Garden");
        assert_eq!(rows[0].engine_version.as_deref(), Some("4.7"));
    }
    write(file, "[broken");
    assert!(collect("godot", &locations, vec![]).is_empty());
}

#[test]
fn unreal_reads_tuples_and_one_level_only_and_requires_one_descriptor() {
    let (_temp, root, locations) = fixture();
    let file = root
        .join("UnrealEngine/5.7/Saved/Config")
        .join(EDITOR)
        .join("EditorSettings.ini");
    let text = sample(include_str!("fixtures/EditorSettings.ini"), &root);
    write(
        file.clone(),
        &format!(
            "{text}CreatedProjectPaths={}\n",
            root.join("Games").display()
        ),
    );
    for project in [
        "Island",
        "Games/Beach",
        "Games/Sub/Hidden",
        "Documents/Unreal Projects/Dunes",
        "Games/Multiple",
    ] {
        write(
            root.join(project).join("Island.uproject"),
            r#"{"EngineAssociation":"5.7"}"#,
        );
    }
    write(root.join("Games/Multiple/Other.uproject"), "{}");
    let rows = collect("unreal", &locations, vec![]);
    assert_eq!(rows.len(), 3);
    let island = rows.iter().find(|p| p.name == "Island").unwrap();
    assert_eq!(island.last_modified_unix, 1793955872);
    assert!(
        rows.iter()
            .all(|p| p.engine_version.as_deref() == Some("5.7"))
    );
    write(file, "RecentlyOpenedProjectFiles=(invalid");
    assert_eq!(collect("unreal", &locations, vec![]).len(), 1);
}

#[test]
fn other_hosts_get_only_their_existing_projects_newest_first() {
    let (_temp, root, locations) = fixture();
    let mut receipts = vec![
        receipt("other", root.clone(), 100),
        receipt("custom", root.join("missing"), 99),
    ];
    for i in 1..=24 {
        let dir = root.join(i.to_string());
        fs::create_dir(&dir).unwrap();
        receipts.push(receipt("custom", dir, i));
    }
    let rows = collect("custom", &locations, receipts);
    assert_eq!(rows.len(), 20);
    assert_eq!(rows[0].name, "24");
    assert_eq!(rows[19].name, "5");
}

#[test]
fn windows_keys_ignore_verbatim_prefix_case_and_slash_style() {
    assert_eq!(
        windows_key(r"\\?\C:\Games\Garden"),
        windows_key("c:/games/GARDEN/")
    );
}

#[cfg(unix)]
#[test]
fn skips_symlinks_in_configs_project_ancestors_and_markers() {
    use std::os::unix::fs::symlink;
    let (_temp, root, locations) = fixture();
    write(root.join("Real/Garden/project.godot"), "");
    symlink(root.join("Real"), root.join("Alias")).unwrap();
    write(
        root.join("Godot/projects.cfg"),
        &sample("[ROOT/Alias/Garden]\n[ROOT/Fake]", &root),
    );
    fs::create_dir(root.join("Fake")).unwrap();
    symlink(
        root.join("Real/Garden/project.godot"),
        root.join("Fake/project.godot"),
    )
    .unwrap();
    assert!(collect("godot", &locations, vec![]).is_empty());
    write(
        root.join("Real/projects.cfg"),
        &sample("[ROOT/Real/Garden]", &root),
    );
    fs::remove_file(root.join("Godot/projects.cfg")).unwrap();
    symlink(
        root.join("Real/projects.cfg"),
        root.join("Godot/projects.cfg"),
    )
    .unwrap();
    assert!(collect("godot", &locations, vec![]).is_empty());
}
