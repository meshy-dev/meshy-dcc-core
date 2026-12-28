//! Telling the open host of a launch plan from everything else that runs.

use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use crate::domain::start_instance::{LAUNCH_PLAN_DIR_NAME, LaunchPlanSource};

/// Programs on disk, under one folder.
struct Disk(tempfile::TempDir);

impl Disk {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    /// The program at `path`, created when missing.
    fn program(&self, path: &str) -> PathBuf {
        let path = self.0.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"").unwrap();
        path
    }

    /// Whether the process that runs `running` with `args` is the open host
    /// of a plan for `planned`.
    fn is_open(&self, planned: &str, running: &str, args: &[&str]) -> bool {
        let plan = plan(&self.program(planned));
        let process = process(&self.program(running), args);
        !open_hosts(&plan, &[process]).is_empty()
    }
}

fn plan(executable: &Path) -> LaunchPlan {
    LaunchPlan {
        dcc_type: "host".into(),
        executable: executable.to_path_buf(),
        argv: vec![executable.display().to_string()],
        version: None,
        project_markers: Vec::new(),
        cwd: None,
        source: LaunchPlanSource::StateRegistry,
        plan_path: None,
    }
}

fn process(executable: &Path, args: &[&str]) -> HostProcess {
    let mut command = vec![executable.display().to_string()];
    command.extend(args.iter().map(|arg| (*arg).to_string()));
    HostProcess {
        pid: 1,
        executable: executable.to_path_buf(),
        command,
        started_at: SystemTime::now(),
    }
}

/// The program each launch plan names, and the one that runs when the user
/// opens that host.
#[test]
fn the_program_a_host_runs_as_is_told_from_its_launch_plan() {
    let houdini = "Houdini21.0.440/Frameworks/Houdini.framework/Versions/21.0/Resources/bin";
    for (planned, running) in [
        (
            "Blender.app/Contents/MacOS/Blender",
            "Blender.app/Contents/MacOS/Blender",
        ),
        ("Blender 4.5/blender.exe", "Blender 4.5/blender.exe"),
        (
            "Blender 4.5/blender-launcher.exe",
            "Blender 4.5/blender.exe",
        ),
        ("Maya2026/bin/maya.exe", "Maya2026/bin/maya.exe"),
        (
            "Houdini 21.0.440/bin/houdini.exe",
            "Houdini 21.0.440/bin/houdinifx.exe",
        ),
        (
            "Houdini 21.0.440/bin/houdini.exe",
            "Houdini 21.0.440/bin/hindie.exe",
        ),
        (
            &format!("{houdini}/houdini"),
            "Houdini21.0.440/Houdini FX 21.0.440.app/Contents/MacOS/houdinifx",
        ),
        (
            "Houdini21.0.440/Houdini FX 21.0.440.app/Contents/MacOS/houdini",
            "Houdini21.0.440/Houdini Core 21.0.440.app/Contents/MacOS/houdinicore",
        ),
    ] {
        let disk = Disk::new();
        std::fs::create_dir_all(disk.0.path().join("Houdini21.0.440/Frameworks")).unwrap();
        assert!(
            disk.is_open(planned, running, &[]),
            "{running} for {planned}"
        );
    }
}

/// Another version, another place, or another program of the installation is
/// not the host.
#[test]
fn another_version_or_program_is_not_the_host() {
    for (planned, running) in [
        (
            "Blender.app/Contents/MacOS/Blender",
            "Blender 4.5.app/Contents/MacOS/Blender",
        ),
        ("Blender 4.5/blender.exe", "Blender 5.0/blender.exe"),
        (
            "Houdini 21.0.440/bin/houdini.exe",
            "Houdini 20.5.332/bin/houdinifx.exe",
        ),
        (
            "Houdini FX 21.0.440.app/Contents/MacOS/houdini",
            "Houdini FX 20.5.332.app/Contents/MacOS/houdinifx",
        ),
        (
            "Houdini 21.0.440/bin/houdini.exe",
            "Houdini 21.0.440/bin/hython.exe",
        ),
        ("Maya2026/bin/maya.exe", "Maya2026/bin/mayabatch.exe"),
        (
            "TouchDesigner.app/Contents/MacOS/TouchDesigner",
            "TouchDesigner.app/Contents/MacOS/toeexpand",
        ),
        ("SketchUp/SketchUp.exe", "SketchUp/LayOut.exe"),
    ] {
        assert!(
            !Disk::new().is_open(planned, running, &[]),
            "{running} for {planned}"
        );
    }
}

/// A render or a command line is not an open window. Arguments after `--`
/// are for a script.
#[test]
fn a_host_that_runs_in_the_background_is_not_open() {
    let open = |args: &[&str]| {
        Disk::new().is_open("Blender 4.5/blender.exe", "Blender 4.5/blender.exe", args)
    };
    for args in [
        &["-b", "city.blend", "-a"][..],
        &["city.blend", "--background"],
        &["--command", "extension", "list"],
        &["-Batch", "-file", "city.mb"],
        &["-prompt"],
        &["-q", "-silent", "-mip", "-mxs", "quitMax()"],
    ] {
        assert!(!open(args), "{args:?}");
    }
    for args in [
        &[][..],
        &["city.blend"],
        &["--python", "tool.py", "--", "-b"],
    ] {
        assert!(open(args), "{args:?}");
    }
}

#[test]
fn a_process_that_cannot_be_read_is_not_the_host() {
    let disk = Disk::new();
    let blender = disk.program("blender");
    let unreadable = HostProcess {
        command: Vec::new(),
        ..process(&blender, &[])
    };
    let relative = process(Path::new("blender"), &[]);
    assert!(open_hosts(&plan(&blender), &[unreadable, relative]).is_empty());
}

/// macOS and Windows keep one file under several spellings: symlinks,
/// `Versions/Current`, short names, other case.
#[cfg(unix)]
#[test]
fn a_program_is_the_same_however_its_path_is_spelled() {
    let disk = Disk::new();
    let maya = disk.program("maya2026/Maya.app/Contents/MacOS/Maya");
    std::os::unix::fs::symlink(disk.0.path().join("maya2026"), disk.0.path().join("maya")).unwrap();
    let link = disk.0.path().join("maya/Maya.app/Contents/MacOS/Maya");
    assert_eq!(open_hosts(&plan(&link), &[process(&maya, &[])]).len(), 1);
    assert_eq!(open_hosts(&plan(&maya), &[process(&link, &[])]).len(), 1);
    #[cfg(target_os = "macos")]
    {
        let lower = PathBuf::from(maya.to_string_lossy().to_lowercase());
        // Only where the volume ignores case, as macOS volumes do by default.
        if lower.exists() {
            assert_eq!(open_hosts(&plan(&lower), &[process(&maya, &[])]).len(), 1);
        }
    }
}

#[test]
fn an_open_host_needs_a_restart_once_its_connector_cannot_load_any_more() {
    let now = SystemTime::now();
    let ago = |secs| now - Duration::from_secs(secs);
    let state = |ages: &[u64], installed: Option<u64>| {
        let processes: Vec<HostProcess> = ages
            .iter()
            .map(|age| HostProcess {
                started_at: ago(*age),
                ..process(Path::new("/host"), &[])
            })
            .collect();
        let open: Vec<&HostProcess> = processes.iter().collect();
        run_state(&open, installed.map(ago), now)
    };
    assert_eq!(state(&[], Some(10)), HostRunState::NotRunning);
    // Open before the install, even a moment.
    assert_eq!(state(&[3600], Some(10)), HostRunState::RestartRequired);
    assert_eq!(state(&[11], Some(10)), HostRunState::RestartRequired);
    // Opened after it.
    assert_eq!(state(&[5], Some(10)), HostRunState::Starting);
    assert_eq!(state(&[59], Some(3600)), HostRunState::Starting);
    assert_eq!(state(&[60], Some(3600)), HostRunState::RestartRequired);
    assert_eq!(state(&[30], None), HostRunState::Starting);
    // A copy that is loading may connect, whatever else is open.
    assert_eq!(state(&[3600, 5], Some(10)), HostRunState::Starting);
}

/// A registry with a launch plan for `blender` that passes `args`, and its
/// open host from an hour ago.
fn installed(disk: &Disk, args: &[&str]) -> (PathBuf, HostProcess) {
    let executable = disk.program("blender");
    let registry = disk.0.path().join("registry");
    let plans = registry.join(LAUNCH_PLAN_DIR_NAME);
    std::fs::create_dir_all(&plans).unwrap();
    let mut argv = vec!["{executable}"];
    argv.extend(args);
    std::fs::write(
        plans.join("blender.json"),
        serde_json::json!({"dcc_type": "blender", "executable": executable, "argv": argv})
            .to_string(),
    )
    .unwrap();
    let open = HostProcess {
        started_at: SystemTime::now() - Duration::from_secs(3600),
        ..process(&executable, &[])
    };
    (registry, open)
}

/// Listings are shared for two seconds. A host without a plan, or whose
/// plan passes arguments, needs none.
#[tokio::test(start_paused = true)]
async fn processes_are_listed_only_when_they_matter_and_once_in_two_seconds() {
    let disk = Disk::new();
    let (registry, open) = installed(&disk, &[]);
    let listings = Arc::new(AtomicUsize::new(0));
    let counted = listings.clone();
    let processes = HostProcesses::listed_by(move || {
        counted.fetch_add(1, Ordering::SeqCst);
        Some(vec![open.clone()])
    });
    let state = |registry: &Path, dcc: &'static str| {
        let (registry, processes) = (registry.to_path_buf(), processes.clone());
        async move { host_run_state(&registry, dcc, None, &processes).await }
    };
    assert_eq!(state(&registry, "maya").await, HostRunState::NotRunning);
    assert_eq!(listings.load(Ordering::SeqCst), 0);
    for _ in 0..3 {
        assert_eq!(
            state(&registry, "blender").await,
            HostRunState::RestartRequired
        );
    }
    assert_eq!(listings.load(Ordering::SeqCst), 1);
    tokio::time::advance(RECENT).await;
    state(&registry, "blender").await;
    assert_eq!(listings.load(Ordering::SeqCst), 2);

    let scripted = Disk::new();
    let (registry, _) = installed(&scripted, &["-script", "/bridge.py"]);
    assert_eq!(state(&registry, "blender").await, HostRunState::NotRunning);
    assert_eq!(listings.load(Ordering::SeqCst), 2);
}

/// A listing that fails or hangs is no answer, in time.
#[tokio::test]
async fn processes_that_cannot_be_listed_in_time_count_as_not_running() {
    let disk = Disk::new();
    let (registry, open) = installed(&disk, &[]);
    let failing = HostProcesses::listed_by(|| None);
    let hanging = HostProcesses::listed_by(move || {
        std::thread::sleep(Duration::from_millis(900));
        Some(vec![open.clone()])
    });
    for processes in [failing, hanging] {
        let asked = std::time::Instant::now();
        let state = host_run_state(&registry, "blender", None, &processes).await;
        assert_eq!(state, HostRunState::NotRunning);
        assert!(asked.elapsed() < Duration::from_millis(600));
    }
}

/// The real listing finds a harmless process of this computer, with its
/// path, arguments and start time.
#[cfg(unix)]
#[tokio::test]
async fn the_processes_of_this_computer_are_listed() {
    let mut sleep = std::process::Command::new("/bin/sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let mut found = None;
    for _ in 0..50 {
        let processes = HostProcesses::system().current().await.unwrap();
        found = open_hosts(&plan(Path::new("/bin/sleep")), &processes)
            .into_iter()
            .find(|process| process.pid == sleep.id())
            .cloned();
        if found.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let _ = sleep.kill();
    let _ = sleep.wait();
    let found = found.expect("the process was not listed");
    assert_eq!(found.command, ["/bin/sleep", "30"]);
    let age = SystemTime::now()
        .duration_since(found.started_at)
        .unwrap_or_default();
    assert!(age < Duration::from_secs(30), "{age:?}");
    assert_eq!(
        run_state(&[&found], None, SystemTime::now()),
        HostRunState::Starting
    );
}
