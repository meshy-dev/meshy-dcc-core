use super::{Mode, Outcome, PathBuf};
use tokio::process::Command;

// AppKit runs on the helper's main thread. The panel belongs to that process,
// so dropping the request kills the window too. Paths are never script text.
const PANEL: &str = r#"
ObjC.import('AppKit')
function run(args) {
    const app = $.NSApplication.sharedApplication
    app.setActivationPolicy($.NSApplicationActivationPolicyAccessory)
    const panel = $.NSOpenPanel.openPanel
    panel.canChooseDirectories = args[0] === 'folder'
    panel.canChooseFiles = !panel.canChooseDirectories
    panel.allowsMultipleSelection = false
    if (args[1]) panel.directoryURL = $.NSURL.fileURLWithPath(args[1])
    panel.level = $.NSFloatingWindowLevel
    app.activateIgnoringOtherApps(true)
    return JSON.stringify(panel.runModal === $.NSModalResponseOK ? panel.URL.path.js : null)
}
"#;

pub(super) async fn show(mode: Mode, initial: Option<PathBuf>) -> Outcome {
    let mode = match mode {
        Mode::Folder => "folder",
        Mode::App => "app",
    };
    let output = Command::new("/usr/bin/osascript")
        .args(["-l", "JavaScript", "-e", PANEL, mode])
        .arg(initial.unwrap_or_default())
        .kill_on_drop(true)
        .output()
        .await;
    let Ok(output) = output else {
        return Outcome::Unavailable;
    };
    if !output.status.success() {
        return Outcome::Unavailable;
    }
    match serde_json::from_slice::<Option<PathBuf>>(&output.stdout) {
        Ok(Some(path)) if path.is_absolute() => Outcome::Picked(path),
        Ok(None) => Outcome::Cancelled,
        _ => Outcome::Unavailable,
    }
}
