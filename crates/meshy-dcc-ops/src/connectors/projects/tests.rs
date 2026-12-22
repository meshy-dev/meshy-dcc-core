use super::*;
use tempfile::TempDir;

fn write(file: PathBuf, text: &str) {
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, text).unwrap();
}

fn collect(dcc_type: &str, locations: &Locations, receipts: Vec<InstallReceipt>) -> Vec<Project> {
    collect_in(dcc_type, locations, receipts, tempfile::tempdir)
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

mod hub_db {
    use super::*;
    use rusqlite::Connection;

    fn database(root: &Path) -> Connection {
        let hub = root.join("UnityHub");
        fs::create_dir_all(&hub).unwrap();
        let db = Connection::open(hub.join("hub.db")).unwrap();
        db.execute_batch(
            "CREATE TABLE projects(path TEXT PRIMARY KEY, data TEXT NOT NULL, updated_at INTEGER NOT NULL);"
        ).unwrap();
        db
    }

    fn insert(db: &Connection, root: &Path, name: &str, updated: i64) {
        let folder = root.join(name);
        write(folder.join("ProjectSettings/ProjectVersion.txt"), "");
        let path = folder.to_str().unwrap();
        let data = serde_json::json!({
            "path": path, "title": format!("{name} Quest"), "lastModified": null,
            "isCustomEditor": false, "version": "6000.6.10f1", "architecture": "arm64",
            "isFavorite": false
        });
        db.execute(
            "INSERT INTO projects VALUES (?1,?2,?3)",
            rusqlite::params![path, data.to_string(), updated],
        )
        .unwrap();
    }

    fn legacy(root: &Path) {
        write(root.join("Island/ProjectSettings/ProjectVersion.txt"), "");
        write(
            root.join("UnityHub/projects-v1.json"),
            &sample(include_str!("fixtures/projects-v1.json"), root),
        );
    }

    #[test]
    fn database_only_orders_by_time_and_skips_bad_rows() {
        let (_temp, root, locations) = fixture();
        let db = database(&root);
        insert(&db, &root, "Forest", 1796632486078);
        insert(&db, &root, "Garden", 1796634262769);
        for (name, bad) in [
            ("Broken", "{"),
            ("Missing", "{}"),
            ("Changed", r#"{"title":42,"version":[]}"#),
        ] {
            let dir = root.join(name);
            write(dir.join("ProjectSettings/ProjectVersion.txt"), "");
            db.execute(
                "INSERT INTO projects VALUES (?1,?2,9)",
                [dir.to_str().unwrap(), bad],
            )
            .unwrap();
        }
        drop(db);
        let rows = collect("unity", &locations, vec![]);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, "Garden Quest");
        assert_eq!(rows[0].last_modified_unix, 1796634262);
        assert_eq!(rows[0].engine_version.as_deref(), Some("6000.6.10f1"));
        assert_eq!(rows[1].name, "Forest Quest");
        assert_eq!(fs::read_dir(root.join("UnityHub")).unwrap().count(), 1);
    }

    #[test]
    fn a_recognized_database_supersedes_stale_json_even_when_empty() {
        let (_temp, root, locations) = fixture();
        legacy(&root);
        let db = database(&root);
        assert!(collect("unity", &locations, vec![]).is_empty());
        insert(&db, &root, "Garden", 1796634262769);
        let rows = collect("unity", &locations, vec![]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "Garden Quest");
    }

    #[test]
    fn sees_committed_wal_without_touching_the_live_database() {
        let (_temp, root, locations) = fixture();
        let db = database(&root);
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
            .unwrap();
        insert(&db, &root, "Garden", 1796634262769);
        db.execute_batch("BEGIN IMMEDIATE").unwrap();
        insert(&db, &root, "Pending", 1796634263000);
        let files = || {
            ["hub.db", "hub.db-wal", "hub.db-shm"].map(|name| {
                let path = root.join("UnityHub").join(name);
                (
                    path.metadata().unwrap().modified().unwrap(),
                    // Windows can deny reads across SQLite's locked SHM bytes.
                    if cfg!(windows) && name == "hub.db-shm" {
                        Vec::new()
                    } else {
                        fs::read(path).unwrap()
                    },
                )
            })
        };
        let before = files();
        assert!(!before[1].1.is_empty());
        let rows = collect("unity", &locations, vec![]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "Garden Quest");
        assert!(files() == before);
        db.execute_batch("COMMIT").unwrap();
        assert_eq!(collect("unity", &locations, vec![]).len(), 2);
    }

    #[test]
    fn valid_database_preserves_receipts_and_top_twenty() {
        let (_temp, root, locations) = fixture();
        let db = database(&root);
        for i in 1..=25 {
            insert(
                &db,
                &root,
                &format!("Project{i}"),
                1_796_632_000_000 + i * 1000,
            );
        }
        insert(&db, &root, "Gone", 1_796_633_000_000);
        fs::remove_file(root.join("Gone/ProjectSettings/ProjectVersion.txt")).unwrap();
        let rows = collect(
            "unity",
            &locations,
            vec![receipt("unity", root.join("Project25"), 1)],
        );
        assert_eq!(rows.len(), 20);
        assert_eq!(rows[0].name, "Project25 Quest");
        assert!(rows[0].installed);
        assert_eq!(rows[19].name, "Project6 Quest");
    }

    #[test]
    fn ignores_account_files_and_views_in_place_of_projects() {
        let (_temp, root, locations) = fixture();
        let db = database(&root);
        insert(&db, &root, "Garden", 1796634262769);
        drop(db);
        let dir = root.join("UnityHub");
        fs::rename(dir.join("hub.db"), dir.join("accounts.db")).unwrap();
        assert!(collect("unity", &locations, vec![]).is_empty());
        legacy(&root);
        Connection::open(dir.join("hub.db"))
            .unwrap()
            .execute_batch(
                "CREATE VIEW projects AS SELECT 'other' AS path, '{}' AS data, 0 AS updated_at",
            )
            .unwrap();
        assert_eq!(collect("unity", &locations, vec![])[0].name, "Island Quest");
    }

    #[test]
    fn changed_column_types_fall_back_to_json() {
        let (_temp, root, locations) = fixture();
        legacy(&root);
        Connection::open(root.join("UnityHub/hub.db"))
            .unwrap()
            .execute_batch(
                "CREATE TABLE projects(path TEXT PRIMARY KEY, data BLOB, updated_at INTEGER)",
            )
            .unwrap();
        assert_eq!(collect("unity", &locations, vec![]).len(), 1);
    }

    #[test]
    fn unknown_schema_corruption_and_oversize_fall_back_to_json() {
        let (_temp, root, locations) = fixture();
        legacy(&root);
        let path = root.join("UnityHub/hub.db");
        Connection::open(&path)
            .unwrap()
            .execute_batch("CREATE TABLE projects(path TEXT, payload TEXT)")
            .unwrap();
        assert_eq!(collect("unity", &locations, vec![])[0].name, "Island Quest");
        write(path.clone(), "not sqlite");
        assert_eq!(collect("unity", &locations, vec![])[0].name, "Island Quest");
        fs::File::create(path)
            .unwrap()
            .set_len(128 * 1024 * 1024)
            .unwrap();
        assert_eq!(collect("unity", &locations, vec![])[0].name, "Island Quest");
    }
}
