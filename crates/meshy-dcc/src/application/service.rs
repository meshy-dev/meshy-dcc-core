//! OS background service and `meshy-dcc://` URL scheme registration.
//!
//! All plist, app-bundle, and Windows registry payloads are constructed via pure
//! plan structs so every platform layout can be unit-tested without mutating the
//! host OS.

use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::Serialize;

/// macOS LaunchAgent reverse-DNS label.
pub const MACOS_LAUNCH_AGENT_LABEL: &str = "ai.meshy.dcc.gateway";
/// macOS LaunchAgent plist filename.
pub const MACOS_LAUNCH_AGENT_PLIST: &str = "ai.meshy.dcc.gateway.plist";
/// macOS lightweight URL handler app bundle name.
pub const MACOS_URL_APP_NAME: &str = "Meshy DCC.app";
/// macOS URL handler bundle identifier.
pub const MACOS_URL_BUNDLE_ID: &str = "ai.meshy.dcc.urlhandler";
/// macOS `lsregister` tool path.
pub const MACOS_LSREGISTER_PATH: &str = "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister";
/// macOS `osacompile` tool path used to generate a native Mach-O URL-handler applet.
pub const MACOS_OSACOMPILE_PATH: &str = "/usr/bin/osacompile";
/// macOS `PlistBuddy` tool path used to inject URL-handler keys into the applet `Info.plist`.
pub const MACOS_PLIST_BUDDY_PATH: &str = "/usr/libexec/PlistBuddy";
/// macOS `codesign` tool path used to ad-hoc sign the patched URL-handler bundle.
pub const MACOS_CODESIGN_PATH: &str = "/usr/bin/codesign";
/// Custom URL scheme registered on macOS and Windows.
pub const URL_SCHEME: &str = "meshy-dcc";
/// Windows Run key value name for gateway autostart.
pub const WINDOWS_RUN_VALUE_NAME: &str = "MeshyDccGateway";

/// Pure macOS installation plan (LaunchAgent plist + `Meshy DCC.app` URL bundle).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MacOsServicePlan {
    pub label: String,
    pub plist_path: PathBuf,
    pub plist_xml: String,
    pub app_bundle_path: PathBuf,
    pub info_plist_path: PathBuf,
    pub info_plist_xml: String,
    pub applet_executable_path: PathBuf,
    pub applescript_source: String,
    pub launcher_script_path: PathBuf,
    pub launcher_script: String,
    pub log_dir: PathBuf,
    pub lsregister_command: Vec<String>,
}

/// One Windows registry entry under `HKCU`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WindowsRegistryEntry {
    pub key: String,
    /// `None` means the `(Default)` value.
    pub value_name: Option<String>,
    pub value_data: String,
}

/// Pure Windows user-level registration plan (URL protocol + `HKCU\...\Run` startup).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WindowsServicePlan {
    pub url_scheme_key: String,
    pub run_key: String,
    pub entries: Vec<WindowsRegistryEntry>,
    pub reg_script: String,
    pub uninstall_commands: Vec<Vec<String>>,
}

/// Build the pure macOS service + URL-handler plan for `home_dir` and `cli_bin`.
#[must_use]
pub fn build_macos_plan(home_dir: &Path, cli_bin: &Path) -> MacOsServicePlan {
    let cli_str = cli_bin.display().to_string();
    let launch_agents_dir = home_dir.join("Library").join("LaunchAgents");
    let plist_path = launch_agents_dir.join(MACOS_LAUNCH_AGENT_PLIST);
    let log_dir = home_dir.join("Library").join("Logs").join("meshy-dcc");
    let stdout_log = log_dir.join("gateway.stdout.log");
    let stderr_log = log_dir.join("gateway.stderr.log");

    let plist_xml = render_launch_agent_plist(&cli_str, &stdout_log, &stderr_log);

    let app_bundle_path = home_dir.join("Applications").join(MACOS_URL_APP_NAME);
    let contents_dir = app_bundle_path.join("Contents");
    let info_plist_path = contents_dir.join("Info.plist");
    let applet_executable_path = contents_dir.join("MacOS").join("applet");
    let launcher_script_path = contents_dir.join("MacOS").join("meshy-dcc-url-handler");

    let info_plist_xml = render_url_handler_info_plist();
    let applescript_source = render_url_handler_applescript(&cli_str);
    let launcher_script = render_url_handler_script(&cli_str);

    let lsregister_command = vec![
        MACOS_LSREGISTER_PATH.to_string(),
        "-f".to_string(),
        app_bundle_path.display().to_string(),
    ];

    MacOsServicePlan {
        label: MACOS_LAUNCH_AGENT_LABEL.to_string(),
        plist_path,
        plist_xml,
        app_bundle_path,
        info_plist_path,
        info_plist_xml,
        applet_executable_path,
        applescript_source,
        launcher_script_path,
        launcher_script,
        log_dir,
        lsregister_command,
    }
}

/// Build the pure Windows `HKCU` URL-scheme and startup plan for `cli_bin`.
#[must_use]
pub fn build_windows_plan(cli_bin: &Path) -> WindowsServicePlan {
    let exe = cli_bin.display().to_string();
    let url_scheme_key = format!(r"HKCU\Software\Classes\{URL_SCHEME}");
    let command_key = format!(r"{url_scheme_key}\shell\open\command");
    let run_key = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run".to_string();

    let entries = vec![
        WindowsRegistryEntry {
            key: url_scheme_key.clone(),
            value_name: None,
            value_data: "URL:Meshy DCC Protocol".to_string(),
        },
        WindowsRegistryEntry {
            key: url_scheme_key.clone(),
            value_name: Some("URL Protocol".to_string()),
            value_data: String::new(),
        },
        WindowsRegistryEntry {
            key: command_key,
            value_name: None,
            value_data: format!("\"{exe}\" handle-url \"%1\""),
        },
        WindowsRegistryEntry {
            key: run_key.clone(),
            value_name: Some(WINDOWS_RUN_VALUE_NAME.to_string()),
            value_data: format!("\"{exe}\" gateway --daemon"),
        },
    ];

    let reg_script = render_windows_reg_script(&entries);
    let uninstall_commands = vec![
        vec![
            "reg".to_string(),
            "delete".to_string(),
            url_scheme_key.clone(),
            "/f".to_string(),
        ],
        vec![
            "reg".to_string(),
            "delete".to_string(),
            run_key.clone(),
            "/v".to_string(),
            WINDOWS_RUN_VALUE_NAME.to_string(),
            "/f".to_string(),
        ],
    ];

    WindowsServicePlan {
        url_scheme_key,
        run_key,
        entries,
        reg_script,
        uninstall_commands,
    }
}

fn xml_escape(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn shell_single_quote(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', "'\\''"))
}

fn applescript_escape(raw: &str) -> String {
    raw.replace('\\', "\\\\").replace('"', "\\\"")
}

fn render_url_handler_applescript(cli_bin: &str) -> String {
    let escaped_bin = applescript_escape(cli_bin);
    format!(
        "on open location this_URL\n    set cmd to (quoted form of \"{escaped_bin}\") & \" handle-url \" & (quoted form of this_URL) & \" >/dev/null 2>&1 &\"\n    do shell script cmd\nend open location\n"
    )
}

/// Pure `PlistBuddy` command sequence to patch an `osacompile`-generated applet `Info.plist`.
///
/// Each pair is `(delete_cmd, add_cmds)` or standalone commands; we delete optional keys
/// before adding so re-patching an existing plist never fails with "Entry Already Exists".
#[allow(dead_code)]
fn macos_plist_buddy_delete_commands() -> &'static [&'static str] {
    &[
        "Delete :CFBundleIdentifier",
        "Delete :CFBundleName",
        "Delete :CFBundleShortVersionString",
        "Delete :LSUIElement",
        "Delete :CFBundleURLTypes",
    ]
}

#[allow(dead_code)]
fn macos_plist_buddy_add_commands() -> Vec<String> {
    vec![
        format!("Add :CFBundleIdentifier string {MACOS_URL_BUNDLE_ID}"),
        "Add :CFBundleName string Meshy DCC".to_string(),
        format!(
            "Add :CFBundleShortVersionString string {}",
            env!("CARGO_PKG_VERSION")
        ),
        "Add :LSUIElement bool true".to_string(),
        "Add :CFBundleURLTypes array".to_string(),
        "Add :CFBundleURLTypes:0 dict".to_string(),
        format!("Add :CFBundleURLTypes:0:CFBundleURLName string {MACOS_URL_BUNDLE_ID}"),
        "Add :CFBundleURLTypes:0:CFBundleURLSchemes array".to_string(),
        format!("Add :CFBundleURLTypes:0:CFBundleURLSchemes:0 string {URL_SCHEME}"),
    ]
}

/// Pure XML fallback for injecting URL-handler metadata into an `osacompile` `Info.plist`
/// when `PlistBuddy` is unavailable.
#[allow(dead_code)]
fn inject_applet_info_plist_xml(existing_xml: &str) -> anyhow::Result<String> {
    let closing_idx = existing_xml
        .rfind("</dict>")
        .context("compiled applet Info.plist missing closing </dict>")?;
    let mut additions = String::new();
    if !existing_xml.contains("<key>CFBundleIdentifier</key>") {
        additions.push_str(&format!(
            "\t<key>CFBundleIdentifier</key>\n\t<string>{MACOS_URL_BUNDLE_ID}</string>\n"
        ));
    }
    if !existing_xml.contains("<key>CFBundleShortVersionString</key>") {
        additions.push_str(&format!(
            "\t<key>CFBundleShortVersionString</key>\n\t<string>{}</string>\n",
            env!("CARGO_PKG_VERSION")
        ));
    }
    if !existing_xml.contains("<key>LSUIElement</key>") {
        additions.push_str("\t<key>LSUIElement</key>\n\t<true/>\n");
    }
    if !existing_xml.contains("<key>CFBundleURLTypes</key>") {
        additions.push_str(&format!(
            "\t<key>CFBundleURLTypes</key>\n\t<array>\n\t\t<dict>\n\t\t\t<key>CFBundleURLName</key>\n\t\t\t<string>{MACOS_URL_BUNDLE_ID}</string>\n\t\t\t<key>CFBundleURLSchemes</key>\n\t\t\t<array>\n\t\t\t\t<string>{URL_SCHEME}</string>\n\t\t\t</array>\n\t\t</dict>\n\t</array>\n"
        ));
    }
    let mut patched = String::with_capacity(existing_xml.len() + additions.len());
    patched.push_str(&existing_xml[..closing_idx]);
    patched.push_str(&additions);
    patched.push_str(&existing_xml[closing_idx..]);
    Ok(patched)
}

fn render_launch_agent_plist(cli_bin: &str, stdout_log: &Path, stderr_log: &Path) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{bin}</string>
        <string>gateway</string>
        <string>--daemon</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>StandardOutPath</key>
    <string>{stdout}</string>
    <key>StandardErrorPath</key>
    <string>{stderr}</string>
</dict>
</plist>
"#,
        label = MACOS_LAUNCH_AGENT_LABEL,
        bin = xml_escape(cli_bin),
        stdout = xml_escape(&stdout_log.display().to_string()),
        stderr = xml_escape(&stderr_log.display().to_string()),
    )
}

fn render_url_handler_info_plist() -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>en</string>
    <key>CFBundleExecutable</key>
    <string>meshy-dcc-url-handler</string>
    <key>CFBundleIdentifier</key>
    <string>{bundle_id}</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>Meshy DCC</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>{version}</string>
    <key>LSUIElement</key>
    <true/>
    <key>CFBundleURLTypes</key>
    <array>
        <dict>
            <key>CFBundleURLName</key>
            <string>{bundle_id}</string>
            <key>CFBundleURLSchemes</key>
            <array>
                <string>{scheme}</string>
            </array>
        </dict>
    </array>
</dict>
</plist>
"#,
        bundle_id = MACOS_URL_BUNDLE_ID,
        version = env!("CARGO_PKG_VERSION"),
        scheme = URL_SCHEME,
    )
}

fn render_url_handler_script(cli_bin: &str) -> String {
    format!(
        "#!/bin/sh\nset -eu\nexec {bin} handle-url \"$@\"\n",
        bin = shell_single_quote(cli_bin)
    )
}

fn render_windows_reg_script(entries: &[WindowsRegistryEntry]) -> String {
    let mut out = String::from("Windows Registry Editor Version 5.00\r\n");
    let mut last_key: Option<&str> = None;
    for entry in entries {
        let reg_key = entry.key.replace("HKCU\\", "HKEY_CURRENT_USER\\");
        if last_key != Some(entry.key.as_str()) {
            out.push_str("\r\n[");
            out.push_str(&reg_key);
            out.push_str("]\r\n");
            last_key = Some(entry.key.as_str());
        }
        let escaped_data = entry.value_data.replace('\\', "\\\\").replace('"', "\\\"");
        match &entry.value_name {
            None => {
                out.push_str(&format!("@=\"{escaped_data}\"\r\n"));
            }
            Some(name) => {
                let escaped_name = name.replace('\\', "\\\\").replace('"', "\\\"");
                out.push_str(&format!("\"{escaped_name}\"=\"{escaped_data}\"\r\n"));
            }
        }
    }
    out
}

/// Build `reg.exe add` argument vectors for a Windows plan.
#[must_use]
pub fn windows_reg_add_commands(plan: &WindowsServicePlan) -> Vec<Vec<String>> {
    plan.entries
        .iter()
        .map(|entry| {
            let mut args = vec!["reg".to_string(), "add".to_string(), entry.key.clone()];
            match &entry.value_name {
                None => args.push("/ve".to_string()),
                Some(name) => {
                    args.push("/v".to_string());
                    args.push(name.clone());
                }
            }
            args.extend([
                "/t".to_string(),
                "REG_SZ".to_string(),
                "/d".to_string(),
                entry.value_data.clone(),
                "/f".to_string(),
            ]);
            args
        })
        .collect()
}

/// Install the background gateway service and `meshy-dcc://` URL handler for the current OS.
pub fn install_service(dry_run: bool) -> anyhow::Result<serde_json::Value> {
    let exe = std::env::current_exe().context("resolving current meshy-dcc executable")?;
    let home = dirs::home_dir().context("could not determine user home directory")?;

    #[cfg(target_os = "macos")]
    {
        let plan = build_macos_plan(&home, &exe);
        if dry_run {
            return Ok(serde_json::json!({
                "status": "dry_run",
                "platform": "macos",
                "plan": plan,
            }));
        }
        apply_macos_install(&plan)?;
        Ok(serde_json::json!({
            "status": "installed",
            "platform": "macos",
            "launch_agent": plan.plist_path,
            "url_handler_app": plan.app_bundle_path,
            "scheme": URL_SCHEME,
        }))
    }

    #[cfg(windows)]
    {
        let plan = build_windows_plan(&exe);
        if dry_run {
            return Ok(serde_json::json!({
                "status": "dry_run",
                "platform": "windows",
                "plan": plan,
            }));
        }
        apply_windows_install(&plan)?;
        Ok(serde_json::json!({
            "status": "installed",
            "platform": "windows",
            "url_scheme_key": plan.url_scheme_key,
            "run_key": plan.run_key,
            "scheme": URL_SCHEME,
        }))
    }

    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = (home, exe, dry_run);
        Ok(serde_json::json!({
            "status": "unsupported",
            "platform": std::env::consts::OS,
            "message": "Background service installation is currently automated for macOS and Windows; run `meshy-dcc gateway --daemon` directly on this platform.",
        }))
    }
}

/// Report installation status of the background service and URL handler for the current OS.
pub fn service_status() -> anyhow::Result<serde_json::Value> {
    let exe = std::env::current_exe().context("resolving current meshy-dcc executable")?;
    let home = dirs::home_dir().context("could not determine user home directory")?;

    #[cfg(target_os = "macos")]
    {
        let plan = build_macos_plan(&home, &exe);
        let plist_installed = plan.plist_path.is_file();
        let app_installed = plan.info_plist_path.is_file()
            && (plan.applet_executable_path.is_file() || plan.launcher_script_path.is_file());
        Ok(serde_json::json!({
            "platform": "macos",
            "installed": plist_installed && app_installed,
            "launch_agent": {
                "label": plan.label,
                "path": plan.plist_path,
                "exists": plist_installed,
            },
            "url_handler": {
                "scheme": URL_SCHEME,
                "app_path": plan.app_bundle_path,
                "exists": app_installed,
            }
        }))
    }

    #[cfg(windows)]
    {
        let plan = build_windows_plan(&exe);
        let url_registered = query_windows_reg_key(&plan.url_scheme_key);
        let startup_registered =
            query_windows_reg_value(&plan.run_key, WINDOWS_RUN_VALUE_NAME);
        Ok(serde_json::json!({
            "platform": "windows",
            "installed": url_registered && startup_registered,
            "url_handler": {
                "scheme": URL_SCHEME,
                "registry_key": plan.url_scheme_key,
                "registered": url_registered,
            },
            "startup": {
                "registry_key": plan.run_key,
                "value_name": WINDOWS_RUN_VALUE_NAME,
                "registered": startup_registered,
            }
        }))
    }

    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = (home, exe);
        Ok(serde_json::json!({
            "platform": std::env::consts::OS,
            "installed": false,
            "supported": false,
        }))
    }
}

/// Remove the background gateway service and `meshy-dcc://` URL handler for the current OS.
pub fn uninstall_service(dry_run: bool) -> anyhow::Result<serde_json::Value> {
    let exe = std::env::current_exe().context("resolving current meshy-dcc executable")?;
    let home = dirs::home_dir().context("could not determine user home directory")?;

    #[cfg(target_os = "macos")]
    {
        let plan = build_macos_plan(&home, &exe);
        if dry_run {
            return Ok(serde_json::json!({
                "status": "dry_run",
                "platform": "macos",
                "remove": [plan.plist_path, plan.app_bundle_path],
            }));
        }
        apply_macos_uninstall(&plan)?;
        Ok(serde_json::json!({
            "status": "uninstalled",
            "platform": "macos",
            "launch_agent": plan.plist_path,
            "url_handler_app": plan.app_bundle_path,
        }))
    }

    #[cfg(windows)]
    {
        let plan = build_windows_plan(&exe);
        if dry_run {
            return Ok(serde_json::json!({
                "status": "dry_run",
                "platform": "windows",
                "commands": plan.uninstall_commands,
            }));
        }
        apply_windows_uninstall(&plan)?;
        Ok(serde_json::json!({
            "status": "uninstalled",
            "platform": "windows",
            "url_scheme_key": plan.url_scheme_key,
            "run_key": plan.run_key,
        }))
    }

    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = (home, exe, dry_run);
        Ok(serde_json::json!({
            "status": "unsupported",
            "platform": std::env::consts::OS,
        }))
    }
}

#[cfg(target_os = "macos")]
struct StagingDirGuard(PathBuf);

#[cfg(target_os = "macos")]
impl Drop for StagingDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(target_os = "macos")]
fn patch_macos_applet_info_plist(info_plist_path: &Path) -> anyhow::Result<()> {
    if Path::new(MACOS_PLIST_BUDDY_PATH).is_file() {
        for cmd in macos_plist_buddy_delete_commands() {
            let _ = std::process::Command::new(MACOS_PLIST_BUDDY_PATH)
                .args(["-c", cmd])
                .arg(info_plist_path)
                .output();
        }
        for cmd in macos_plist_buddy_add_commands() {
            let out = std::process::Command::new(MACOS_PLIST_BUDDY_PATH)
                .args(["-c", &cmd])
                .arg(info_plist_path)
                .output()
                .with_context(|| format!("running PlistBuddy ({cmd})"))?;
            anyhow::ensure!(
                out.status.success(),
                "PlistBuddy failed for command `{cmd}`: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        return Ok(());
    }

    let existing = std::fs::read_to_string(info_plist_path)
        .with_context(|| format!("reading {}", info_plist_path.display()))?;
    let patched = inject_applet_info_plist_xml(&existing)?;
    std::fs::write(info_plist_path, patched)
        .with_context(|| format!("writing {}", info_plist_path.display()))?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn try_install_macos_osacompile_app(plan: &MacOsServicePlan) -> anyhow::Result<bool> {
    if !Path::new(MACOS_OSACOMPILE_PATH).is_file() {
        return Ok(false);
    }
    let parent = plan
        .app_bundle_path
        .parent()
        .context("URL handler app bundle path missing parent directory")?;
    std::fs::create_dir_all(parent)?;

    let staging_dir = parent.join(format!(".meshy-dcc-applet-staging-{}", std::process::id()));
    if staging_dir.exists() {
        std::fs::remove_dir_all(&staging_dir)?;
    }
    std::fs::create_dir_all(&staging_dir)?;
    let _guard = StagingDirGuard(staging_dir.clone());

    let script_path = staging_dir.join("url-handler.applescript");
    let staged_app = staging_dir.join(MACOS_URL_APP_NAME);
    std::fs::write(&script_path, &plan.applescript_source)?;

    let compile_out = std::process::Command::new(MACOS_OSACOMPILE_PATH)
        .arg("-o")
        .arg(&staged_app)
        .arg(&script_path)
        .output()
        .context("invoking osacompile for macOS URL handler applet")?;
    if !compile_out.status.success() {
        return Ok(false);
    }

    let staged_info_plist = staged_app.join("Contents").join("Info.plist");
    let staged_applet = staged_app.join("Contents").join("MacOS").join("applet");
    if !staged_info_plist.is_file() || !staged_applet.is_file() {
        return Ok(false);
    }

    patch_macos_applet_info_plist(&staged_info_plist)?;

    if Path::new(MACOS_CODESIGN_PATH).is_file() {
        let sign_out = std::process::Command::new(MACOS_CODESIGN_PATH)
            .args(["--force", "--deep", "--sign", "-"])
            .arg(&staged_app)
            .output()
            .context("ad-hoc signing macOS URL handler applet")?;
        anyhow::ensure!(
            sign_out.status.success(),
            "codesign failed for {}: {}",
            staged_app.display(),
            String::from_utf8_lossy(&sign_out.stderr).trim()
        );
    }

    if plan.app_bundle_path.exists() {
        if Path::new(MACOS_LSREGISTER_PATH).is_file() {
            let _ = std::process::Command::new(MACOS_LSREGISTER_PATH)
                .args(["-u"])
                .arg(&plan.app_bundle_path)
                .output();
        }
        std::fs::remove_dir_all(&plan.app_bundle_path)?;
    }
    std::fs::rename(&staged_app, &plan.app_bundle_path)?;
    Ok(true)
}

#[cfg(target_os = "macos")]
fn install_macos_shell_fallback_app(plan: &MacOsServicePlan) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    if plan.app_bundle_path.exists() {
        std::fs::remove_dir_all(&plan.app_bundle_path)?;
    }
    if let Some(parent) = plan.info_plist_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if let Some(parent) = plan.launcher_script_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&plan.info_plist_path, &plan.info_plist_xml)?;
    std::fs::write(&plan.launcher_script_path, &plan.launcher_script)?;
    std::fs::set_permissions(
        &plan.launcher_script_path,
        std::fs::Permissions::from_mode(0o755),
    )?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn apply_macos_install(plan: &MacOsServicePlan) -> anyhow::Result<()> {
    if let Some(parent) = plan.plist_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::create_dir_all(&plan.log_dir)?;
    std::fs::write(&plan.plist_path, &plan.plist_xml)?;

    if !try_install_macos_osacompile_app(plan)? {
        install_macos_shell_fallback_app(plan)?;
    }

    if Path::new(MACOS_LSREGISTER_PATH).is_file() {
        let _ = std::process::Command::new(&plan.lsregister_command[0])
            .args(&plan.lsregister_command[1..])
            .status();
    }

    let uid = unsafe { libc::getuid() };
    let domain = format!("gui/{uid}");
    let _ = std::process::Command::new("launchctl")
        .args(["bootout", &domain])
        .arg(&plan.plist_path)
        .status();
    let _ = std::process::Command::new("launchctl")
        .args(["bootstrap", &domain])
        .arg(&plan.plist_path)
        .status();

    Ok(())
}

#[cfg(target_os = "macos")]
fn apply_macos_uninstall(plan: &MacOsServicePlan) -> anyhow::Result<()> {
    let uid = unsafe { libc::getuid() };
    let domain = format!("gui/{uid}");
    if plan.plist_path.exists() {
        let _ = std::process::Command::new("launchctl")
            .args(["bootout", &domain])
            .arg(&plan.plist_path)
            .status();
        std::fs::remove_file(&plan.plist_path)?;
    }
    if plan.app_bundle_path.exists() {
        if Path::new(MACOS_LSREGISTER_PATH).is_file() {
            let _ = std::process::Command::new(MACOS_LSREGISTER_PATH)
                .args(["-u"])
                .arg(&plan.app_bundle_path)
                .status();
        }
        std::fs::remove_dir_all(&plan.app_bundle_path)?;
    }
    Ok(())
}

#[cfg(windows)]
fn apply_windows_install(plan: &WindowsServicePlan) -> anyhow::Result<()> {
    for cmd in windows_reg_add_commands(plan) {
        let status = std::process::Command::new(&cmd[0])
            .args(&cmd[1..])
            .status()
            .with_context(|| format!("failed to execute {}", cmd.join(" ")))?;
        anyhow::ensure!(status.success(), "command failed: {}", cmd.join(" "));
    }
    Ok(())
}

#[cfg(windows)]
fn apply_windows_uninstall(plan: &WindowsServicePlan) -> anyhow::Result<()> {
    for cmd in &plan.uninstall_commands {
        let _ = std::process::Command::new(&cmd[0])
            .args(&cmd[1..])
            .status();
    }
    Ok(())
}

#[cfg(windows)]
fn query_windows_reg_key(key: &str) -> bool {
    std::process::Command::new("reg")
        .args(["query", key])
        .output()
        .is_ok_and(|out| out.status.success())
}

#[cfg(windows)]
fn query_windows_reg_value(key: &str, value_name: &str) -> bool {
    std::process::Command::new("reg")
        .args(["query", key, "/v", value_name])
        .output()
        .is_ok_and(|out| out.status.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_plan_generates_valid_launch_agent_plist_and_url_handler_bundle() {
        let home = PathBuf::from("/tmp/fake-home");
        let bin = PathBuf::from("/usr/local/bin/meshy-dcc");
        let plan = build_macos_plan(&home, &bin);

        assert_eq!(plan.label, "ai.meshy.dcc.gateway");
        assert_eq!(
            plan.plist_path,
            PathBuf::from("/tmp/fake-home/Library/LaunchAgents/ai.meshy.dcc.gateway.plist")
        );
        assert!(plan.plist_xml.contains("<string>ai.meshy.dcc.gateway</string>"));
        assert!(plan.plist_xml.contains("<string>/usr/local/bin/meshy-dcc</string>"));
        assert!(plan.plist_xml.contains("<string>gateway</string>"));
        assert!(plan.plist_xml.contains("<string>--daemon</string>"));
        assert!(plan.plist_xml.contains("<key>RunAtLoad</key>"));

        assert_eq!(
            plan.app_bundle_path,
            PathBuf::from("/tmp/fake-home/Applications/Meshy DCC.app")
        );
        assert_eq!(
            plan.applet_executable_path,
            PathBuf::from("/tmp/fake-home/Applications/Meshy DCC.app/Contents/MacOS/applet")
        );
        assert!(plan.applescript_source.contains("on open location this_URL"));
        assert!(plan.applescript_source.contains("do shell script"));
        assert!(plan.applescript_source.contains("quoted form of \"/usr/local/bin/meshy-dcc\""));
        assert!(plan.applescript_source.contains("handle-url"));
        assert!(plan.applescript_source.contains("quoted form of this_URL"));
        assert!(plan.applescript_source.contains(">/dev/null 2>&1 &"));
        assert!(plan.info_plist_xml.contains("<key>CFBundleURLTypes</key>"));
        assert!(plan.info_plist_xml.contains("<string>meshy-dcc</string>"));
        assert!(plan.info_plist_xml.contains("<key>LSUIElement</key>"));
        assert!(plan.launcher_script.contains("handle-url"));
        assert!(plan.launcher_script.contains("'/usr/local/bin/meshy-dcc'"));
        assert_eq!(plan.lsregister_command[0], MACOS_LSREGISTER_PATH);
        assert_eq!(plan.lsregister_command[1], "-f");
        assert_eq!(
            plan.lsregister_command[2],
            "/tmp/fake-home/Applications/Meshy DCC.app"
        );
    }

    #[test]
    fn windows_plan_generates_hkcu_url_scheme_and_startup_entries() {
        let bin = PathBuf::from(r"C:\Users\artist\AppData\Local\meshy-dcc\meshy-dcc.exe");
        let plan = build_windows_plan(&bin);

        assert_eq!(plan.url_scheme_key, r"HKCU\Software\Classes\meshy-dcc");
        assert_eq!(
            plan.run_key,
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run"
        );
        assert_eq!(plan.entries.len(), 4);
        assert!(
            plan.entries
                .iter()
                .any(|e| e.key == r"HKCU\Software\Classes\meshy-dcc"
                    && e.value_name.as_deref() == Some("URL Protocol"))
        );
        assert!(plan.entries.iter().any(|e| {
            e.key == r"HKCU\Software\Classes\meshy-dcc\shell\open\command"
                && e.value_data.contains("handle-url")
                && e.value_data.contains("\"%1\"")
        }));
        assert!(plan.entries.iter().any(|e| {
            e.key == r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run"
                && e.value_name.as_deref() == Some("MeshyDccGateway")
                && e.value_data.contains("gateway --daemon")
        }));
        assert!(
            plan.reg_script
                .contains("[HKEY_CURRENT_USER\\Software\\Classes\\meshy-dcc]")
        );
        assert!(
            plan.reg_script
                .contains("[HKEY_CURRENT_USER\\Software\\Microsoft\\Windows\\CurrentVersion\\Run]")
        );

        let commands = windows_reg_add_commands(&plan);
        assert_eq!(commands.len(), 4);
        assert_eq!(commands[0][0], "reg");
        assert_eq!(commands[0][1], "add");
    }

    #[test]
    fn macos_and_windows_plans_handle_spaces_and_special_characters() {
        let home = PathBuf::from("/Users/Art & Design's Mac");
        let mac_bin = PathBuf::from("/Users/Art & Design's Mac/.local/bin/meshy-dcc");
        let mac_plan = build_macos_plan(&home, &mac_bin);
        assert!(mac_plan.plist_xml.contains("Art &amp; Design&apos;s Mac"));
        assert!(
            mac_plan
                .launcher_script
                .contains("'/Users/Art & Design'\\''s Mac/.local/bin/meshy-dcc'")
        );
        assert!(
            mac_plan
                .applescript_source
                .contains("quoted form of \"/Users/Art & Design's Mac/.local/bin/meshy-dcc\"")
        );

        let quoted_bin = PathBuf::from(r#"/tmp/a"b\c/meshy-dcc"#);
        let quoted_plan = build_macos_plan(&home, &quoted_bin);
        assert!(
            quoted_plan
                .applescript_source
                .contains(r#"quoted form of "/tmp/a\"b\\c/meshy-dcc""#)
        );

        let win_bin = PathBuf::from(r"C:\Program Files\Meshy DCC\meshy-dcc.exe");
        let win_plan = build_windows_plan(&win_bin);
        assert!(win_plan.entries.iter().any(|e| {
            e.key == r"HKCU\Software\Classes\meshy-dcc\shell\open\command"
                && e.value_data
                    == r#""C:\Program Files\Meshy DCC\meshy-dcc.exe" handle-url "%1""#
        }));
    }

    #[test]
    fn macos_applet_plist_patching_preserves_applet_and_registers_url_scheme() {
        let base_plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleExecutable</key>
	<string>applet</string>
	<key>CFBundleName</key>
	<string>Meshy DCC</string>
</dict>
</plist>
"#;
        let patched = inject_applet_info_plist_xml(base_plist).expect("patch applet Info.plist");
        assert!(patched.contains("<key>CFBundleExecutable</key>"));
        assert!(patched.contains("<string>applet</string>"));
        assert!(patched.contains("<key>CFBundleIdentifier</key>"));
        assert!(patched.contains("<string>ai.meshy.dcc.urlhandler</string>"));
        assert!(patched.contains("<key>LSUIElement</key>"));
        assert!(patched.contains("<true/>"));
        assert!(patched.contains("<key>CFBundleURLTypes</key>"));
        assert!(patched.contains("<string>meshy-dcc</string>"));

        let buddy_cmds = macos_plist_buddy_add_commands();
        assert!(
            buddy_cmds
                .iter()
                .any(|c| c == "Add :CFBundleIdentifier string ai.meshy.dcc.urlhandler")
        );
        assert!(buddy_cmds.iter().any(|c| c == "Add :LSUIElement bool true"));
        assert!(
            buddy_cmds
                .iter()
                .any(|c| c == "Add :CFBundleURLTypes:0:CFBundleURLSchemes:0 string meshy-dcc")
        );
    }
}
