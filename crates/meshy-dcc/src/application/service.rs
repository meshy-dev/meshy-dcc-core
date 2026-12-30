//! OS background service and `meshy-dcc://` URL scheme registration.
//!
//! All plist, app-bundle, systemd unit, desktop entry, and Windows registry
//! payloads are constructed via pure plan structs so every platform layout can be
//! unit-tested without mutating the host OS.

use std::path::{Path, PathBuf};

use anyhow::Context;
#[cfg(target_os = "macos")]
use meshy_dcc_gateway_ensure::open_apps;
use meshy_dcc_gateway_ensure::registered_service::DEFAULT_GATEWAY_PORT;
use serde::Serialize;

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod linux;
pub use linux::{LinuxServicePlan, build_linux_plan};

/// macOS LaunchAgent reverse-DNS label.
///
/// The service runs `gateway --gateway-persist`: a gateway that stops when the
/// last DCC app disconnects would leave the Meshy website with nothing to reach
/// until a `meshy-dcc://` link starts it again. On macOS launchd runs that
/// gateway itself (no `--daemon`), so it restarts it after a crash, stops it on
/// `service uninstall` and writes its output to the log files. It also runs
/// with `--standby`: when a DCC app with an older connector already hosts the
/// gateway (current connectors never do), the service waits and takes the
/// port over once that app closes, instead of exiting cleanly, which
/// launchd's `KeepAlive` would not restart.
pub use meshy_dcc_gateway_ensure::registered_service::MACOS_LAUNCH_AGENT_LABEL;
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
/// Custom URL scheme registered on macOS, Windows and Linux.
pub const URL_SCHEME: &str = "meshy-dcc";
/// Windows Run key value name for gateway autostart.
pub use meshy_dcc_gateway_ensure::registered_service::WINDOWS_RUN_VALUE_NAME;
const WINDOWS_START_ARGS: [&str; 3] = ["gateway", "--daemon", "--gateway-persist"];
/// Bundle identifier of the downloadable Meshy DCC app (`packaging/macos`).
pub const MACOS_DESKTOP_BUNDLE_ID: &str = "ai.meshy.dcc.desktop";
/// Windows launcher shipped next to `meshy-dcc.exe` by the installer: it runs
/// `meshy-dcc.exe` without opening a console window.
pub const WINDOWS_LAUNCHER_EXE: &str = "meshy-dcc-launcher.exe";
/// Binaries the Meshy DCC app copies out of its bundle (Multi-Call `meshy-dcc`).
pub const RUNTIME_BINARIES: [&str; 1] = ["meshy-dcc"];

/// What `service install` does.
#[derive(Debug, Clone, Default)]
pub struct InstallOptions {
    /// Print the plan without changing the system.
    pub dry_run: bool,
    /// macOS: the Meshy DCC app running the setup. Its binaries are copied to
    /// `~/.local/bin` (unless the same or a newer version is already there),
    /// the service runs that copy, so `meshy-dcc update` never modifies the
    /// signed app, and the app itself handles `meshy-dcc://` links in place
    /// of a generated applet.
    pub app: Option<PathBuf>,
}

/// Whether `service install --app` copies the app's binaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeCopyAction {
    /// Nothing usable is installed, or the installed version is older.
    Copy,
    /// The same or a newer version is installed (for example after `meshy-dcc update`).
    KeepInstalled,
}

/// How `service install --app` places the app's binaries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RuntimeCopyPlan {
    pub from_dir: PathBuf,
    pub to_dir: PathBuf,
    pub bundled_version: String,
    pub installed_version: Option<String>,
    pub action: RuntimeCopyAction,
}

/// Decide whether to copy a bundled runtime over an installed one. A version
/// that does not parse counts as not installed.
#[must_use]
pub fn decide_runtime_copy(bundled: &str, installed: Option<&str>) -> RuntimeCopyAction {
    let installed = installed.and_then(|v| semver::Version::parse(v).ok());
    match (installed, semver::Version::parse(bundled)) {
        (Some(installed), Ok(bundled)) if installed >= bundled => RuntimeCopyAction::KeepInstalled,
        _ => RuntimeCopyAction::Copy,
    }
}

/// The version `meshy-dcc --version` prints (`meshy-dcc 0.3.0`).
#[must_use]
pub fn parse_cli_version_output(output: &str) -> Option<String> {
    let line = output.lines().next()?.trim();
    let version = line.strip_prefix("meshy-dcc ")?.trim();
    semver::Version::parse(version).ok()?;
    Some(version.to_string())
}

/// The shell profile `service install --app` adds the install directory to:
/// zsh (the macOS default, also when `SHELL` is unset) and bash, as
/// `install-cli.sh` does; other shells are left alone.
#[must_use]
pub fn shell_profile_for(shell: Option<&str>, home: &Path) -> Option<PathBuf> {
    match shell.map(|s| s.rsplit('/').next().unwrap_or(s)) {
        None | Some("zsh") => Some(home.join(".zshrc")),
        Some("bash") => Some(home.join(".bash_profile")),
        Some(_) => None,
    }
}

/// The PATH line `install-cli.sh` writes for `dir`.
#[must_use]
pub fn path_export_line(dir: &Path) -> String {
    format!("export PATH=\"{}:$PATH\"", dir.display())
}

/// Whether a profile still needs the PATH line for `dir`: not when it has the
/// line already or names the directory some other way.
#[must_use]
pub fn profile_needs_path_line(profile_text: &str, home: &Path, dir: &Path) -> bool {
    if profile_text.contains(&path_export_line(dir)) {
        return false;
    }
    let shown = dir.display().to_string();
    let relative = dir
        .strip_prefix(home)
        .map(|rel| rel.display().to_string())
        .unwrap_or_else(|_| shown.clone());
    !(profile_text.contains(&shown) || profile_text.contains(&relative))
}

/// Why an app path cannot be the registered `meshy-dcc://` handler, if it
/// cannot: a disk image that will be ejected, or the read-only copy macOS runs
/// when an app is opened before it is moved out of Downloads.
#[must_use]
pub fn transient_app_location(app: &Path) -> Option<&'static str> {
    let shown = app.display().to_string();
    if shown.starts_with("/Volumes/") {
        Some("it is running from the disk image")
    } else if shown.contains("/AppTranslocation/") {
        Some("macOS is running it from a temporary read-only location")
    } else {
        None
    }
}

/// Where the Meshy DCC app is looked for.
#[must_use]
pub fn packaged_app_candidates(home: &Path) -> [PathBuf; 2] {
    [
        PathBuf::from("/Applications").join(MACOS_URL_APP_NAME),
        home.join("Applications").join(MACOS_URL_APP_NAME),
    ]
}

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
/// With `launcher` (the installer's `meshy-dcc-launcher.exe`), both entries
/// run through it, so a link click or sign-in opens no console window.
#[must_use]
pub fn build_windows_plan(cli_bin: &Path, launcher: Option<&Path>) -> WindowsServicePlan {
    let exe = launcher.unwrap_or(cli_bin).display().to_string();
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
            // `--` keeps a link from being read as an option: a link with an
            // unencoded `"` can split into extra arguments such as `--yes`.
            value_data: format!("\"{exe}\" handle-url -- \"%1\""),
        },
        WindowsRegistryEntry {
            key: run_key.clone(),
            value_name: Some(WINDOWS_RUN_VALUE_NAME.to_string()),
            value_data: format!("\"{exe}\" {}", WINDOWS_START_ARGS.join(" ")),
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

pub(super) fn shell_single_quote(raw: &str) -> String {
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

/// The address is spelled out because every launcher expects the service there,
/// whatever launchd's environment says.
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
        <string>--gateway-persist</string>
        <string>--standby</string>
        <string>--host</string>
        <string>127.0.0.1</string>
        <string>--port</string>
        <string>{port}</string>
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
        port = DEFAULT_GATEWAY_PORT,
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
#[cfg_attr(not(feature = "gateway"), allow(unreachable_code, unused_variables))]
pub fn install_service(opts: &InstallOptions) -> anyhow::Result<serde_json::Value> {
    #[cfg(not(feature = "gateway"))]
    return Err(crate::domain::refusal::Refusal::new(
        crate::domain::refusal::RefusalKind::Unavailable,
        "feature_disabled",
        "`meshy-dcc service install` is not available in this client-only build \
         (compiled without the `gateway` feature); install the desktop Multi-Call \
         build to register the local background gateway service",
    )
    .into());

    let exe = meshy_dcc_updater::current_exe().context("resolving current meshy-dcc executable")?;
    #[cfg(target_os = "macos")]
    let home = dirs::home_dir().context("could not determine user home directory")?;

    #[cfg(target_os = "macos")]
    {
        let MacInstall {
            cli_bin,
            runtime,
            handler,
            plan,
        } = plan_macos_install(opts, &exe, &home)?;
        let profile = opts.app.as_ref().and_then(|_| {
            let dir = cli_bin.parent()?;
            let profile = shell_profile_for(login_shell().as_deref(), &home)?;
            let text = std::fs::read_to_string(&profile).unwrap_or_default();
            profile_needs_path_line(&text, &home, dir).then(|| (profile, path_export_line(dir)))
        });
        if opts.dry_run {
            return Ok(serde_json::json!({
                "status": "dry_run",
                "platform": "macos",
                "plan": plan,
                "url_handler": handler.describe(&plan),
                "runtime": runtime,
                "path_profile": profile.as_ref().map(|(path, line)| serde_json::json!({
                    "path": path,
                    "line": line,
                })),
            }));
        }
        apply_macos_install(&plan, &handler, runtime.as_ref())?;
        if let Some((path, line)) = &profile {
            append_path_line(path, line)?;
        }
        Ok(serde_json::json!({
            "status": "installed",
            "platform": "macos",
            "launch_agent": plan.plist_path,
            "url_handler": handler.describe(&plan),
            "url_handler_app": handler.app_path(&plan),
            "runtime": runtime,
            "path_profile": profile.map(|(path, _)| path),
            "scheme": URL_SCHEME,
        }))
    }

    #[cfg(windows)]
    {
        anyhow::ensure!(
            opts.app.is_none(),
            "--app is for the Meshy DCC app on macOS; the Windows installer runs `service install`"
        );
        let launcher = exe.with_file_name(WINDOWS_LAUNCHER_EXE);
        let launcher = launcher.is_file().then_some(launcher);
        let plan = build_windows_plan(&exe, launcher.as_deref());
        if opts.dry_run {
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
            "launcher": launcher,
            "scheme": URL_SCHEME,
        }))
    }

    #[cfg(target_os = "linux")]
    {
        anyhow::ensure!(
            opts.app.is_none(),
            "--app is for the Meshy DCC app on macOS"
        );
        let plan = linux::current_plan(&exe)?;
        if opts.dry_run {
            return Ok(serde_json::json!({
                "status": "dry_run",
                "platform": "linux",
                "plan": plan,
            }));
        }
        linux::install(&plan)
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = (exe, opts);
        Ok(serde_json::json!({
            "status": "unsupported",
            "platform": std::env::consts::OS,
            "message": "Background service installation is automated for macOS, Windows and Linux; run `meshy-dcc gateway --daemon` directly on this platform.",
        }))
    }
}

/// Report installation status of the background service and URL handler for the current OS.
pub async fn service_status() -> anyhow::Result<serde_json::Value> {
    let exe = meshy_dcc_updater::current_exe().context("resolving current meshy-dcc executable")?;
    #[cfg(target_os = "macos")]
    let home = dirs::home_dir().context("could not determine user home directory")?;

    #[cfg(target_os = "macos")]
    {
        let plan = build_macos_plan(&home, &exe);
        let plist_installed = plan.plist_path.is_file();
        let (kind, app_path, handler_installed) = match find_packaged_app(&home) {
            Some(app) => ("app", app, true),
            None => {
                let generated = macos_bundle_id(&plan.app_bundle_path).as_deref()
                    == Some(MACOS_URL_BUNDLE_ID)
                    || (plan.info_plist_path.is_file() && plan.launcher_script_path.is_file());
                ("generated", plan.app_bundle_path.clone(), generated)
            }
        };
        Ok(serde_json::json!({
            "platform": "macos",
            "installed": plist_installed && handler_installed,
            "launch_agent": {
                "label": plan.label,
                "path": plan.plist_path,
                "exists": plist_installed,
            },
            "url_handler": {
                "scheme": URL_SCHEME,
                "kind": kind,
                "app_path": app_path,
                "exists": handler_installed,
            }
        }))
    }

    #[cfg(windows)]
    {
        let plan = build_windows_plan(&exe, None);
        let url_registered = query_windows_reg_key(&plan.url_scheme_key);
        let startup_registered = query_windows_reg_value(&plan.run_key, WINDOWS_RUN_VALUE_NAME);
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

    #[cfg(target_os = "linux")]
    return Ok(linux::status(&linux::current_plan(&exe)?).await);

    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = exe;
        Ok(serde_json::json!({
            "platform": std::env::consts::OS,
            "installed": false,
            "supported": false,
        }))
    }
}

/// Remove the background gateway service and `meshy-dcc://` URL handler for the current OS.
/// On macOS the Meshy DCC app stays where the user put it; only the generated
/// applet is removed.
pub fn uninstall_service(dry_run: bool) -> anyhow::Result<serde_json::Value> {
    let exe = meshy_dcc_updater::current_exe().context("resolving current meshy-dcc executable")?;
    #[cfg(target_os = "macos")]
    let home = dirs::home_dir().context("could not determine user home directory")?;

    #[cfg(target_os = "macos")]
    {
        let plan = build_macos_plan(&home, &exe);
        let generated = is_generated_applet(&plan.app_bundle_path);
        let mut remove = vec![plan.plist_path.clone()];
        if generated {
            remove.push(plan.app_bundle_path.clone());
        }
        let kept_app = find_packaged_app(&home);
        if dry_run {
            return Ok(serde_json::json!({
                "status": "dry_run",
                "platform": "macos",
                "remove": remove,
                "keep_app": kept_app,
            }));
        }
        apply_macos_uninstall(&plan)?;
        Ok(serde_json::json!({
            "status": "uninstalled",
            "platform": "macos",
            "launch_agent": plan.plist_path,
            "removed": remove,
            "kept_app": kept_app,
        }))
    }

    #[cfg(windows)]
    {
        let plan = build_windows_plan(&exe, None);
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

    #[cfg(target_os = "linux")]
    return linux::uninstall(&linux::current_plan(&exe)?, dry_run);

    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = (exe, dry_run);
        Ok(serde_json::json!({
            "status": "unsupported",
            "platform": std::env::consts::OS,
        }))
    }
}

/// What `service install` is going to do on macOS.
#[cfg(target_os = "macos")]
struct MacInstall {
    cli_bin: PathBuf,
    runtime: Option<RuntimeCopyPlan>,
    handler: MacUrlHandler,
    plan: MacOsServicePlan,
}

#[cfg(target_os = "macos")]
fn plan_macos_install(
    opts: &InstallOptions,
    exe: &Path,
    home: &Path,
) -> anyhow::Result<MacInstall> {
    let (cli_bin, runtime, handler) = match &opts.app {
        Some(app) => {
            let app = validate_packaged_app(app)?;
            let from_dir = exe
                .parent()
                .context("meshy-dcc executable has no parent directory")?
                .to_path_buf();
            let to_dir = home.join(".local").join("bin");
            let runtime = plan_runtime_copy(&from_dir, &to_dir);
            (
                to_dir.join("meshy-dcc"),
                Some(runtime),
                MacUrlHandler::App(app),
            )
        }
        None => match find_packaged_app(home) {
            Some(app) => (exe.to_path_buf(), None, MacUrlHandler::App(app)),
            None => (exe.to_path_buf(), None, MacUrlHandler::Generated),
        },
    };
    let plan = build_macos_plan(home, &cli_bin);
    Ok(MacInstall {
        cli_bin,
        runtime,
        handler,
        plan,
    })
}

#[cfg(target_os = "macos")]
fn copies_runtime(runtime: Option<&RuntimeCopyPlan>) -> bool {
    runtime.is_some_and(|runtime| runtime.action == RuntimeCopyAction::Copy)
}

/// Whether the LaunchAgent on disk is already the one `plan` writes.
#[cfg(target_os = "macos")]
fn launch_agent_unchanged(plan: &MacOsServicePlan) -> bool {
    std::fs::read_to_string(&plan.plist_path).is_ok_and(|existing| existing == plan.plist_xml)
}

/// Refuse a `service install` that would stop the running service while apps
/// would close with it. Changes nothing; installing checks once more right
/// before it stops the service.
#[cfg(target_os = "macos")]
pub async fn check_open_apps(opts: &InstallOptions, base_url: &str) -> anyhow::Result<()> {
    let Err(error) = open_apps::check(None) else {
        return Ok(());
    };
    let exe = meshy_dcc_updater::current_exe().context("resolving current meshy-dcc executable")?;
    let home = dirs::home_dir().context("could not determine user home directory")?;
    let install = plan_macos_install(opts, &exe, &home)?;
    let version = install
        .runtime
        .as_ref()
        .filter(|runtime| runtime.action == RuntimeCopyAction::KeepInstalled)
        .and_then(|runtime| runtime.installed_version.as_deref())
        .unwrap_or(env!("CARGO_PKG_VERSION"));
    if copies_runtime(install.runtime.as_ref())
        || !launch_agent_unchanged(&install.plan)
        || super::update::service_install_stops_gateway(base_url, version).await
    {
        return Err(error);
    }
    Ok(())
}

/// Which app handles `meshy-dcc://` on macOS.
#[cfg(target_os = "macos")]
enum MacUrlHandler {
    /// The applet `service install` generates in `~/Applications`.
    Generated,
    /// The Meshy DCC app.
    App(PathBuf),
}

#[cfg(target_os = "macos")]
impl MacUrlHandler {
    fn app_path<'a>(&'a self, plan: &'a MacOsServicePlan) -> &'a Path {
        match self {
            Self::Generated => &plan.app_bundle_path,
            Self::App(app) => app,
        }
    }

    fn describe(&self, plan: &MacOsServicePlan) -> serde_json::Value {
        serde_json::json!({
            "kind": match self { Self::Generated => "generated", Self::App(_) => "app" },
            "app_path": self.app_path(plan),
        })
    }
}

/// The bundle identifier in an app's `Info.plist`, if it has one.
#[cfg(target_os = "macos")]
fn macos_bundle_id(app: &Path) -> Option<String> {
    let info = app.join("Contents").join("Info.plist");
    if !info.is_file() {
        return None;
    }
    let out = std::process::Command::new(MACOS_PLIST_BUDDY_PATH)
        .args(["-c", "Print :CFBundleIdentifier"])
        .arg(&info)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Whether `path` is the applet `service install` generates (and may replace or remove).
#[cfg(target_os = "macos")]
fn is_generated_applet(path: &Path) -> bool {
    macos_bundle_id(path).as_deref() == Some(MACOS_URL_BUNDLE_ID)
}

/// The Meshy DCC app in `/Applications` or `~/Applications`, if installed.
#[cfg(target_os = "macos")]
fn find_packaged_app(home: &Path) -> Option<PathBuf> {
    packaged_app_candidates(home)
        .into_iter()
        .find(|app| macos_bundle_id(app).as_deref() == Some(MACOS_DESKTOP_BUNDLE_ID))
}

/// Check the `--app` path: the Meshy DCC app, somewhere it will stay.
#[cfg(target_os = "macos")]
fn validate_packaged_app(app: &Path) -> anyhow::Result<PathBuf> {
    let app = std::fs::canonicalize(app)
        .with_context(|| format!("Meshy DCC app not found at {}", app.display()))?;
    anyhow::ensure!(
        macos_bundle_id(&app).as_deref() == Some(MACOS_DESKTOP_BUNDLE_ID),
        "{} is not the Meshy DCC app",
        app.display()
    );
    if let Some(reason) = transient_app_location(&app) {
        anyhow::bail!(
            "Move Meshy DCC to the Applications folder and open it from there ({reason})."
        );
    }
    Ok(app)
}

/// Plan copying the binaries next to the running CLI into `to_dir`.
#[cfg(target_os = "macos")]
fn plan_runtime_copy(from_dir: &Path, to_dir: &Path) -> RuntimeCopyPlan {
    let bundled_version = env!("CARGO_PKG_VERSION").to_string();
    let complete = RUNTIME_BINARIES
        .iter()
        .all(|name| to_dir.join(name).is_file());
    let installed_version = complete
        .then(|| {
            let out = std::process::Command::new(to_dir.join("meshy-dcc"))
                .arg("--version")
                .stdin(std::process::Stdio::null())
                .output()
                .ok()?;
            out.status
                .success()
                .then(|| parse_cli_version_output(&String::from_utf8_lossy(&out.stdout)))
                .flatten()
        })
        .flatten();
    let action = decide_runtime_copy(&bundled_version, installed_version.as_deref());
    RuntimeCopyPlan {
        from_dir: from_dir.to_path_buf(),
        to_dir: to_dir.to_path_buf(),
        bundled_version,
        installed_version,
        action,
    }
}

/// Copies of the app's binaries next to the installed ones, which they do not
/// replace yet. Dropping them removes the copies.
#[cfg(target_os = "macos")]
struct StagedRuntime<'a> {
    plan: &'a RuntimeCopyPlan,
    copies: Vec<(tempfile::TempPath, PathBuf)>,
}

#[cfg(target_os = "macos")]
impl<'a> StagedRuntime<'a> {
    /// Copy the binaries, executable and without the quarantine flag the app
    /// may carry from the download.
    fn new(plan: &'a RuntimeCopyPlan) -> anyhow::Result<Self> {
        use std::os::unix::fs::PermissionsExt;

        let mut copies = Vec::new();
        if plan.action == RuntimeCopyAction::Copy {
            std::fs::create_dir_all(&plan.to_dir)
                .with_context(|| format!("creating {}", plan.to_dir.display()))?;
            for name in RUNTIME_BINARIES {
                let src = plan.from_dir.join(name);
                let tmp = plan.to_dir.join(format!(".{name}.{}", std::process::id()));
                let tmp = tempfile::TempPath::try_from_path(tmp)?;
                std::fs::copy(&src, &tmp).with_context(|| {
                    format!("copying {} to {}", src.display(), plan.to_dir.display())
                })?;
                std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
                clear_quarantine(&tmp);
                copies.push((tmp, plan.to_dir.join(name)));
            }
        }
        Ok(Self { plan, copies })
    }

    /// Put the copies in place, each with a rename, so a running gateway keeps
    /// its open file.
    fn install(self) -> anyhow::Result<()> {
        let server = self.plan.to_dir.join("meshy-dcc-server");
        // Without a copy, only repair an earlier single-binary install. A real
        // server there belongs to a newer installation.
        let link = !self.copies.is_empty() || !server.exists();
        for (copy, target) in self.copies {
            copy.persist(&target)
                .with_context(|| format!("replacing {}", target.display()))?;
        }
        if link {
            install_server_link(&self.plan.to_dir, &server)?;
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
fn install_server_link(dir: &Path, server: &Path) -> anyhow::Result<()> {
    let temp = tempfile::tempdir_in(dir)?;
    let link = temp.path().join("meshy-dcc-server");
    std::os::unix::fs::symlink("meshy-dcc", &link)?;
    std::fs::rename(link, server).with_context(|| format!("replacing {}", server.display()))
}

#[cfg(target_os = "macos")]
fn clear_quarantine(path: &Path) {
    use std::os::unix::ffi::OsStrExt;

    let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return;
    };
    let name = c"com.apple.quarantine";
    // Missing attribute is the usual case; nothing to report either way.
    let _ = unsafe { libc::removexattr(c_path.as_ptr(), name.as_ptr(), 0) };
}

/// The account's login shell (what Terminal starts), else `SHELL`: an app
/// opened from Finder may have no `SHELL`, or not the login one.
#[cfg(target_os = "macos")]
fn login_shell() -> Option<String> {
    // SAFETY: getpwuid returns a pointer into static storage or null; the
    // shell string is copied before any other call can overwrite it.
    let from_account = unsafe {
        let entry = libc::getpwuid(libc::getuid());
        if entry.is_null() || (*entry).pw_shell.is_null() {
            None
        } else {
            std::ffi::CStr::from_ptr((*entry).pw_shell)
                .to_str()
                .ok()
                .filter(|shell| !shell.is_empty())
                .map(str::to_string)
        }
    };
    from_account.or_else(|| std::env::var("SHELL").ok())
}

/// Append the PATH line to a shell profile, as `install-cli.sh` does.
#[cfg(target_os = "macos")]
fn append_path_line(profile: &Path, line: &str) -> anyhow::Result<()> {
    use std::io::Write;

    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(profile)
        .with_context(|| format!("opening {}", profile.display()))?;
    write!(file, "\n# meshy-dcc\n{line}\n")
        .with_context(|| format!("writing {}", profile.display()))?;
    Ok(())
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

/// Reload the service when its LaunchAgent or its runtime changes. Otherwise
/// leave a running one alone. The CLI checks the running version after
/// registration.
#[cfg(target_os = "macos")]
fn apply_macos_install(
    plan: &MacOsServicePlan,
    handler: &MacUrlHandler,
    runtime: Option<&RuntimeCopyPlan>,
) -> anyhow::Result<()> {
    // Only the generated applet may be replaced: anything else at that path
    // (the Meshy DCC app dragged to ~/Applications is found as `App` above)
    // belongs to the user.
    if matches!(handler, MacUrlHandler::Generated)
        && plan.app_bundle_path.exists()
        && !is_generated_applet(&plan.app_bundle_path)
    {
        anyhow::bail!(
            "{} is not the URL handler meshy-dcc generates; move it away and run `meshy-dcc service install` again",
            plan.app_bundle_path.display()
        );
    }

    let staged = runtime.map(StagedRuntime::new).transpose()?;
    let install_files = || -> anyhow::Result<()> {
        if let Some(staged) = staged {
            staged.install()?;
        }
        if let Some(parent) = plan.plist_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::create_dir_all(&plan.log_dir)?;
        if !launch_agent_unchanged(plan) {
            std::fs::write(&plan.plist_path, &plan.plist_xml)?;
        }
        Ok(())
    };
    if is_launch_agent_loaded(plan) {
        if copies_runtime(runtime) || !launch_agent_unchanged(plan) {
            replace_launch_agent(
                || open_apps::check(None),
                || boot_out(plan),
                install_files,
                || boot_in(plan),
            )?;
        } else {
            install_files()?;
            // Without -k this starts a stopped job but never replaces a live one.
            launchctl_start(&["kickstart", &service_target(plan)])?;
        }
    } else {
        install_files()?;
        boot_in(plan)?;
    }

    match handler {
        MacUrlHandler::Generated => {
            if !try_install_macos_osacompile_app(plan)? {
                install_macos_shell_fallback_app(plan)?;
            }
            if Path::new(MACOS_LSREGISTER_PATH).is_file() {
                let _ = std::process::Command::new(&plan.lsregister_command[0])
                    .args(&plan.lsregister_command[1..])
                    .status();
            }
        }
        MacUrlHandler::App(app) => {
            // The app replaces an applet an earlier CLI install generated.
            if is_generated_applet(&plan.app_bundle_path) {
                remove_generated_applet(&plan.app_bundle_path)?;
            }
            if Path::new(MACOS_LSREGISTER_PATH).is_file() {
                let _ = std::process::Command::new(MACOS_LSREGISTER_PATH)
                    .arg("-f")
                    .arg(app)
                    .status();
            }
        }
    }
    Ok(())
}

/// Stop the service, change its files and start it, unless `check` refuses.
/// Nothing comes between the check and the stop, so an app opened in between
/// has the least time to be missed. Once stopped, the service is started again
/// even if its files could not all be changed.
#[cfg(target_os = "macos")]
fn replace_launch_agent(
    check: impl FnOnce() -> anyhow::Result<()>,
    stop: impl FnOnce(),
    install_files: impl FnOnce() -> anyhow::Result<()>,
    start: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    check()?;
    stop();
    let installed = install_files();
    let started = start();
    installed.and(started)
}

#[cfg(target_os = "macos")]
fn gui_domain() -> String {
    // SAFETY: getuid has no preconditions and cannot fail.
    format!("gui/{}", unsafe { libc::getuid() })
}

#[cfg(target_os = "macos")]
fn service_target(plan: &MacOsServicePlan) -> String {
    format!("{}/{}", gui_domain(), plan.label)
}

#[cfg(target_os = "macos")]
fn is_launch_agent_loaded(plan: &MacOsServicePlan) -> bool {
    std::process::Command::new("launchctl")
        .arg("print")
        .arg(service_target(plan))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// By its label: the LaunchAgent it was loaded from may be gone. launchd then
/// answers before the job has ended, and refuses to load it again until it has.
#[cfg(target_os = "macos")]
fn boot_out(plan: &MacOsServicePlan) {
    let _ = std::process::Command::new("launchctl")
        .arg("bootout")
        .arg(service_target(plan))
        .output();
    // launchd kills a job that takes longer than its `ExitTimeOut` to end.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while is_launch_agent_loaded(plan) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

#[cfg(target_os = "macos")]
fn boot_in(plan: &MacOsServicePlan) -> anyhow::Result<()> {
    launchctl_start(&[
        "bootstrap",
        &gui_domain(),
        &plan.plist_path.display().to_string(),
    ])
}

#[cfg(target_os = "macos")]
fn launchctl_start(args: &[&str]) -> anyhow::Result<()> {
    let output = std::process::Command::new("launchctl")
        .args(args)
        .output()?;
    anyhow::ensure!(
        output.status.success(),
        "Could not start the login service: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

#[cfg(target_os = "linux")]
pub(super) fn restart_service() -> anyhow::Result<()> {
    use meshy_dcc_gateway_ensure::systemd;
    systemd::systemctl(&["restart", systemd::UNIT_NAME])
        .map(drop)
        .map_err(|error| anyhow::anyhow!("Could not restart the background service: {error}"))
}

#[cfg(target_os = "macos")]
pub(super) fn restart_service() -> anyhow::Result<()> {
    open_apps::check(None)?;
    let uid = unsafe { libc::getuid() };
    let output = std::process::Command::new("launchctl")
        .args([
            "kickstart",
            "-k",
            &format!("gui/{uid}/{MACOS_LAUNCH_AGENT_LABEL}"),
        ])
        .output()?;
    anyhow::ensure!(
        output.status.success(),
        "Could not restart the login service: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

#[cfg(target_os = "macos")]
fn apply_macos_uninstall(plan: &MacOsServicePlan) -> anyhow::Result<()> {
    if plan.plist_path.exists() {
        open_apps::check(None)?;
        boot_out(plan);
        std::fs::remove_file(&plan.plist_path)?;
    }
    if is_generated_applet(&plan.app_bundle_path) {
        remove_generated_applet(&plan.app_bundle_path)?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn remove_generated_applet(path: &Path) -> anyhow::Result<()> {
    if Path::new(MACOS_LSREGISTER_PATH).is_file() {
        let _ = std::process::Command::new(MACOS_LSREGISTER_PATH)
            .arg("-u")
            .arg(path)
            .status();
    }
    std::fs::remove_dir_all(path).with_context(|| format!("removing {}", path.display()))
}

#[cfg(any(windows, test))]
pub(super) fn windows_start_command(exe: &Path) -> std::process::Command {
    let mut command = std::process::Command::new(exe);
    command
        .args(WINDOWS_START_ARGS)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null());
    command
}

#[cfg(windows)]
fn apply_windows_install(plan: &WindowsServicePlan) -> anyhow::Result<()> {
    for cmd in windows_reg_add_commands(plan) {
        let status = std::process::Command::new(&cmd[0])
            .args(&cmd[1..])
            .stdout(std::process::Stdio::null())
            .status()
            .with_context(|| format!("failed to execute {}", cmd.join(" ")))?;
        anyhow::ensure!(status.success(), "command failed: {}", cmd.join(" "));
    }
    Ok(())
}

#[cfg(windows)]
fn apply_windows_uninstall(plan: &WindowsServicePlan) -> anyhow::Result<()> {
    for cmd in &plan.uninstall_commands {
        let _ = std::process::Command::new(&cmd[0]).args(&cmd[1..]).status();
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

    /// An app can open after the first check, while the new files are prepared.
    #[cfg(target_os = "macos")]
    #[test]
    fn an_app_that_opens_before_the_service_stops_leaves_everything_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = dir.path().join("bundle");
        let bin = dir.path().join("bin");
        for (folder, text) in [(&bundle, "new"), (&bin, "old")] {
            std::fs::create_dir(folder).unwrap();
            std::fs::write(folder.join("meshy-dcc"), text).unwrap();
        }
        let runtime = RuntimeCopyPlan {
            from_dir: bundle,
            to_dir: bin.clone(),
            bundled_version: "0.4.3".into(),
            installed_version: Some("0.4.2".into()),
            action: RuntimeCopyAction::Copy,
        };
        let files = || {
            let mut files: Vec<_> = std::fs::read_dir(&bin)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .map(|path| (path.clone(), std::fs::read_to_string(path).unwrap()))
                .collect();
            files.sort();
            files
        };
        let before = files();

        let staged = StagedRuntime::new(&runtime).unwrap();
        assert_eq!(files().len(), 2, "the copy is ready before the check");
        let refused = replace_launch_agent(
            || anyhow::bail!("Blender is open"),
            || panic!("the service was stopped"),
            || staged.install(),
            || panic!("the service was started"),
        );
        assert_eq!(refused.unwrap_err().to_string(), "Blender is open");
        assert_eq!(files(), before);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_stopped_service_is_started_again_even_when_its_files_cannot_be_changed() {
        let steps = std::cell::RefCell::new(Vec::new());
        let result = replace_launch_agent(
            || Ok(()),
            || steps.borrow_mut().push("stop"),
            || {
                steps.borrow_mut().push("files");
                anyhow::bail!("disk full")
            },
            || {
                steps.borrow_mut().push("start");
                Ok(())
            },
        );
        assert_eq!(result.unwrap_err().to_string(), "disk full");
        assert_eq!(*steps.borrow(), ["stop", "files", "start"]);
    }

    #[test]
    fn macos_plan_generates_valid_launch_agent_plist_and_url_handler_bundle() {
        let home = PathBuf::from("/tmp/fake-home");
        let bin = PathBuf::from("/usr/local/bin/meshy-dcc");
        let plan = build_macos_plan(&home, &bin);

        assert_eq!(plan.label, "ai.meshy.dcc.gateway");
        // Built with `join`, so compare the same way on every OS.
        assert_eq!(
            plan.plist_path,
            home.join("Library")
                .join("LaunchAgents")
                .join("ai.meshy.dcc.gateway.plist")
        );
        assert!(
            plan.plist_xml
                .contains("<string>ai.meshy.dcc.gateway</string>")
        );
        assert!(
            plan.plist_xml
                .contains("<string>/usr/local/bin/meshy-dcc</string>")
        );
        assert!(plan.plist_xml.contains("<string>gateway</string>"));
        // launchd runs the gateway itself, so it restarts it after a crash,
        // stops it on uninstall and keeps its output in the log files.
        assert!(!plan.plist_xml.contains("--daemon"));
        assert!(
            plan.plist_xml
                .contains("<string>--gateway-persist</string>")
        );
        // A clean exit is not restarted, so the service waits for the port
        // instead of exiting when a DCC app hosts the gateway.
        assert!(plan.plist_xml.contains("<string>--standby</string>"));
        // `MESHY_DCC_GATEWAY_PORT` in launchd's environment does not move it.
        let arguments: String = plan.plist_xml.split_whitespace().collect();
        assert!(arguments.contains(
            "<string>--host</string><string>127.0.0.1</string>\
             <string>--port</string><string>19765</string></array>"
        ));
        assert!(plan.plist_xml.contains("<key>RunAtLoad</key>"));

        let app = home.join("Applications").join("Meshy DCC.app");
        assert_eq!(plan.app_bundle_path, app);
        assert_eq!(
            plan.applet_executable_path,
            app.join("Contents").join("MacOS").join("applet")
        );
        assert!(
            plan.applescript_source
                .contains("on open location this_URL")
        );
        assert!(plan.applescript_source.contains("do shell script"));
        assert!(
            plan.applescript_source
                .contains("quoted form of \"/usr/local/bin/meshy-dcc\"")
        );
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
        assert_eq!(plan.lsregister_command[2], app.display().to_string());
    }

    #[test]
    fn windows_plan_generates_hkcu_url_scheme_and_startup_entries() {
        let bin = PathBuf::from(r"C:\Users\artist\AppData\Local\meshy-dcc\meshy-dcc.exe");
        let plan = build_windows_plan(&bin, None);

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
                && e.value_data.ends_with(r#" handle-url -- "%1""#)
        }));
        assert!(plan.entries.iter().any(|e| {
            e.key == r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run"
                && e.value_name.as_deref() == Some("MeshyDccGateway")
                && e.value_data.ends_with("gateway --daemon --gateway-persist")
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
        let start = windows_start_command(&bin);
        assert_eq!(start.get_program(), bin.as_os_str());
        assert!(
            start
                .get_args()
                .eq(["gateway", "--daemon", "--gateway-persist"])
        );
        let args = start
            .get_args()
            .map(|s| s.to_str().unwrap())
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(
            plan.entries[3].value_data,
            format!("\"{}\" {args}", bin.display())
        );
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
        let win_plan = build_windows_plan(&win_bin, None);
        assert!(win_plan.entries.iter().any(|e| {
            e.key == r"HKCU\Software\Classes\meshy-dcc\shell\open\command"
                && e.value_data
                    == r#""C:\Program Files\Meshy DCC\meshy-dcc.exe" handle-url -- "%1""#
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

    #[test]
    fn windows_plan_runs_through_the_launcher_when_installed() {
        let bin = PathBuf::from(r"C:\Users\artist\AppData\Local\Programs\Meshy DCC\meshy-dcc.exe");
        let launcher = PathBuf::from(
            r"C:\Users\artist\AppData\Local\Programs\Meshy DCC\meshy-dcc-launcher.exe",
        );
        let plan = build_windows_plan(&bin, Some(&launcher));
        let data: Vec<&str> = plan.entries.iter().map(|e| e.value_data.as_str()).collect();
        assert!(data.contains(
            &r#""C:\Users\artist\AppData\Local\Programs\Meshy DCC\meshy-dcc-launcher.exe" handle-url -- "%1""#
        ));
        assert!(data.contains(
            &r#""C:\Users\artist\AppData\Local\Programs\Meshy DCC\meshy-dcc-launcher.exe" gateway --daemon --gateway-persist"#
        ));
        assert!(!data.iter().any(|d| d.contains(r"\meshy-dcc.exe")));
    }

    #[test]
    fn runtime_copy_keeps_the_same_or_a_newer_installed_version() {
        use RuntimeCopyAction::{Copy, KeepInstalled};
        assert_eq!(decide_runtime_copy("0.3.0", None), Copy);
        assert_eq!(decide_runtime_copy("0.3.0", Some("0.2.4")), Copy);
        assert_eq!(decide_runtime_copy("0.3.0", Some("0.3.0")), KeepInstalled);
        assert_eq!(decide_runtime_copy("0.3.0", Some("0.3.1")), KeepInstalled);
        assert_eq!(decide_runtime_copy("0.3.0", Some("0.3.0-rc.1")), Copy);
        assert_eq!(decide_runtime_copy("0.3.0", Some("garbage")), Copy);

        assert_eq!(
            parse_cli_version_output("meshy-dcc 0.3.0\n").as_deref(),
            Some("0.3.0")
        );
        assert_eq!(
            parse_cli_version_output("meshy-dcc 0.3.0-rc.1").as_deref(),
            Some("0.3.0-rc.1")
        );
        assert_eq!(parse_cli_version_output("something 0.3.0"), None);
        assert_eq!(parse_cli_version_output("meshy-dcc not-a-version"), None);
        assert_eq!(parse_cli_version_output(""), None);
    }

    #[test]
    fn path_line_goes_to_the_login_shell_profile_once() {
        let home = PathBuf::from("/Users/artist");
        // Spelled out rather than joined, so the expected line is the same on
        // every OS.
        let dir = PathBuf::from("/Users/artist/.local/bin");
        assert_eq!(shell_profile_for(None, &home), Some(home.join(".zshrc")));
        assert_eq!(
            shell_profile_for(Some("/bin/zsh"), &home),
            Some(home.join(".zshrc"))
        );
        assert_eq!(
            shell_profile_for(Some("/opt/homebrew/bin/bash"), &home),
            Some(home.join(".bash_profile"))
        );
        assert_eq!(
            shell_profile_for(Some("/opt/homebrew/bin/fish"), &home),
            None
        );

        let line = path_export_line(&dir);
        assert_eq!(line, r#"export PATH="/Users/artist/.local/bin:$PATH""#);
        assert!(profile_needs_path_line("", &home, &dir));
        assert!(profile_needs_path_line("alias ll='ls -l'\n", &home, &dir));
        assert!(!profile_needs_path_line(
            &format!("\n# meshy-dcc\n{line}\n"),
            &home,
            &dir
        ));
        assert!(!profile_needs_path_line(
            r#"export PATH="$HOME/.local/bin:$PATH""#,
            &home,
            &dir
        ));
    }

    #[test]
    fn app_on_a_disk_image_or_translocated_is_not_registered() {
        assert!(transient_app_location(Path::new("/Volumes/Meshy DCC/Meshy DCC.app")).is_some());
        assert!(
            transient_app_location(Path::new(
                "/private/var/folders/x/T/AppTranslocation/ABC/d/Meshy DCC.app"
            ))
            .is_some()
        );
        assert!(transient_app_location(Path::new("/Applications/Meshy DCC.app")).is_none());
        assert!(
            transient_app_location(Path::new("/Users/artist/Applications/Meshy DCC.app")).is_none()
        );
        let candidates = packaged_app_candidates(Path::new("/Users/artist"));
        assert_eq!(candidates[0], PathBuf::from("/Applications/Meshy DCC.app"));
        assert_eq!(
            candidates[1],
            PathBuf::from("/Users/artist/Applications/Meshy DCC.app")
        );
    }

    #[cfg(target_os = "macos")]
    fn fake_app(dir: &Path, bundle_id: &str) -> PathBuf {
        let app = dir.join(MACOS_URL_APP_NAME);
        std::fs::create_dir_all(app.join("Contents")).unwrap();
        std::fs::write(
            app.join("Contents").join("Info.plist"),
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict><key>CFBundleIdentifier</key><string>{bundle_id}</string></dict></plist>
"#
            ),
        )
        .unwrap();
        app
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn only_the_generated_applet_counts_as_replaceable() {
        let dir = tempfile::tempdir().unwrap();
        let generated = fake_app(&dir.path().join("a"), MACOS_URL_BUNDLE_ID);
        let packaged = fake_app(&dir.path().join("b"), MACOS_DESKTOP_BUNDLE_ID);
        let other = fake_app(&dir.path().join("c"), "com.example.other");
        assert!(is_generated_applet(&generated));
        assert!(!is_generated_applet(&packaged));
        assert!(!is_generated_applet(&other));
        assert!(!is_generated_applet(&dir.path().join("missing.app")));

        assert!(validate_packaged_app(&packaged).is_ok());
        assert!(validate_packaged_app(&other).is_err());
        assert!(validate_packaged_app(&dir.path().join("missing.app")).is_err());

        let home = dir.path().join("home");
        assert_eq!(find_packaged_app(&home), None);
        let in_home = fake_app(&home.join("Applications"), MACOS_DESKTOP_BUNDLE_ID);
        // `/Applications` is checked first; this test only relies on the home copy.
        if macos_bundle_id(Path::new("/Applications/Meshy DCC.app")).as_deref()
            != Some(MACOS_DESKTOP_BUNDLE_ID)
        {
            assert_eq!(find_packaged_app(&home), Some(in_home));
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn runtime_copy_replaces_binaries_and_leaves_no_temporary_files() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("bundle");
        let to = dir.path().join("bin");
        std::fs::create_dir_all(&from).unwrap();
        for name in RUNTIME_BINARIES {
            std::fs::write(from.join(name), format!("new {name}")).unwrap();
        }
        std::fs::create_dir_all(&to).unwrap();
        std::fs::write(to.join("meshy-dcc"), "old").unwrap();
        std::fs::write(to.join("meshy-dcc-server"), "legacy").unwrap();

        let plan = plan_runtime_copy(&from, &to);
        assert_eq!(plan.action, RuntimeCopyAction::Copy);
        assert_eq!(plan.installed_version, None);
        StagedRuntime::new(&plan).unwrap().install().unwrap();

        let mut names: Vec<String> = std::fs::read_dir(&to)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["meshy-dcc", "meshy-dcc-server"]);
        let server = to.join("meshy-dcc-server");
        assert_eq!(std::fs::read_link(&server).unwrap(), Path::new("meshy-dcc"));
        assert_eq!(
            std::fs::read_to_string(to.join("meshy-dcc")).unwrap(),
            "new meshy-dcc"
        );
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(to.join("meshy-dcc"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o755);

        // An already current CLI may have been installed before the alias
        // was added. Repair the missing entry without recopying the CLI.
        let kept = RuntimeCopyPlan {
            action: RuntimeCopyAction::KeepInstalled,
            ..plan
        };
        std::fs::remove_file(&server).unwrap();
        std::fs::remove_dir_all(from).unwrap();
        StagedRuntime::new(&kept).unwrap().install().unwrap();
        assert_eq!(std::fs::read_link(&server).unwrap(), Path::new("meshy-dcc"));
        std::fs::remove_file(&server).unwrap();
        std::fs::write(&server, "separate").unwrap();
        StagedRuntime::new(&kept).unwrap().install().unwrap();
        assert_eq!(std::fs::read_to_string(&server).unwrap(), "separate");
    }
}
