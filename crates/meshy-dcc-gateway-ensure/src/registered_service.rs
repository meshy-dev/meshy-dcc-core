//! The background service that `meshy-dcc service install` registers.
//!
//! Every launcher (the CLI, the sidecar and server guardians) asks here before
//! it starts a gateway. With a service registered for the endpoint, the
//! gateway stays up without hosts, and on macOS launchd and on Linux systemd
//! runs it, so it comes back after a crash.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use meshy_dcc_updater::settings::{self, SETTINGS_FILE_ENV};
use meshy_dcc_updater::telemetry::{self, disabled_reason_from};

use crate::GatewayLaunchContext;
use crate::launch_flags::LaunchFlags;
#[cfg(target_os = "linux")]
use crate::systemd;

/// macOS LaunchAgent label, and the name of its plist without `.plist`.
pub const MACOS_LAUNCH_AGENT_LABEL: &str = "ai.meshy.dcc.gateway";
/// The `HKCU` key of the Windows sign-in entry, and the entry's name.
pub const WINDOWS_RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
pub const WINDOWS_RUN_VALUE_NAME: &str = "MeshyDccGateway";

/// The port a gateway serves unless told otherwise.
pub const DEFAULT_GATEWAY_PORT: u16 = 19765;

/// Gateway settings that come from the environment only. launchd and systemd
/// start the service without the caller's environment, so a caller that sets one to
/// something else launches its gateway itself.
/// `python/meshy_dcc_core/constants.py` has the same list.
const SERVICE_BLIND_ENV: [&str; 19] = [
    "MESHY_DCC_ADMIN_PATH",
    "MESHY_DCC_DATA_DIR",
    "MESHY_DCC_GATEWAY_ADMIN_DB",
    "MESHY_DCC_GATEWAY_ADMIN_RETENTION_DAYS",
    "MESHY_DCC_GATEWAY_ALLOWED_HOSTS",
    "MESHY_DCC_GATEWAY_ALLOWED_ORIGINS",
    "MESHY_DCC_GATEWAY_AUDIT_DIR",
    "MESHY_DCC_GATEWAY_AUDIT_MAX_BYTES",
    "MESHY_DCC_GATEWAY_AUDIT_MAX_ROWS",
    "MESHY_DCC_GATEWAY_CIRCUIT_FAILURE_THRESHOLD",
    "MESHY_DCC_GATEWAY_CIRCUIT_OPEN_SECS",
    "MESHY_DCC_GATEWAY_HTTP_BODY_LIMIT_BYTES",
    "MESHY_DCC_GATEWAY_RATE_LIMIT_PER_MINUTE",
    "MESHY_DCC_GATEWAY_READ_RETRY_MAX",
    "MESHY_DCC_GATEWAY_RESPONSE_FORMAT",
    "MESHY_DCC_GATEWAY_XFF_TRUSTED_DEPTH",
    "MESHY_DCC_RELAY_SOURCES",
    "MESHY_DCC_SETTINGS_FILE",
    "MESHY_DCC_STALE_TIMEOUT",
];

/// Whether the service, which starts with the environment `service`, does what
/// `caller` asks for: it has the settings above that `caller` sets, and sends
/// no telemetry that `caller` turned off. `saved_telemetry` is the saved
/// setting in the caller's settings file.
fn service_does_as_asked(
    caller: impl Fn(&str) -> Option<String>,
    service: impl Fn(&str) -> Option<String>,
    saved_telemetry: bool,
) -> bool {
    let asked = |name: &str| caller(name).filter(|value| !value.is_empty());
    let has = |name: &str| service(name).filter(|value| !value.is_empty());
    // Another settings file may say anything, so it counts as on. A relative
    // path is another file in the service's directory.
    let file = asked(SETTINGS_FILE_ENV);
    let same_file =
        has(SETTINGS_FILE_ENV) == file && file.is_none_or(|file| Path::new(&file).is_absolute());
    let saved_telemetry = saved_telemetry || !same_file;
    let service_sends = disabled_reason_from(&service, saved_telemetry, false).is_none();
    let turned_off = disabled_reason_from(&caller, true, false).is_some();
    !(service_sends && turned_off)
        && SERVICE_BLIND_ENV
            .iter()
            .all(|name| asked(name).is_none() || asked(name) == has(name))
}

/// The registered service: what it runs, and the plist (macOS) or unit file
/// (Linux) saying so.
#[derive(Debug, Clone)]
pub struct RegisteredService {
    program: PathBuf,
    args: Vec<String>,
    #[cfg_attr(windows, allow(dead_code))]
    definition: PathBuf,
}

/// The service registered for the gateway at `host:port`, if any. A gateway on
/// another port is not the service's, even on a computer that has one.
#[must_use]
pub fn registered_service(host: &str, port: u16) -> Option<RegisteredService> {
    if !matches!(host, "127.0.0.1" | "localhost") {
        return None;
    }
    read_registration().filter(|service| service.port() == port)
}

/// The idle timeout for a gateway nobody chose one for: none (0) for the
/// registered service's endpoint, else `default`.
#[must_use]
pub fn default_idle_timeout(host: &str, port: u16, default: u64) -> u64 {
    match registered_service(host, port) {
        Some(_) => 0,
        None => default,
    }
}

/// The idle timeout for the replacement of a gateway running with `running`. A
/// built-in default was not a choice, so the registered service's endpoint
/// drops it; any other value was chosen and stays.
#[must_use]
pub fn replacement_idle_timeout(host: &str, port: u16, running: u64) -> u64 {
    use crate::idle_timeout::{AUTO_ENSURE_DEFAULT, CLI_AUTO_ENSURE_DEFAULT, SERVER_DEFAULT};
    if [SERVER_DEFAULT, AUTO_ENSURE_DEFAULT, CLI_AUTO_ENSURE_DEFAULT].contains(&running) {
        default_idle_timeout(host, port, running)
    } else {
        running
    }
}

/// Have launchd or systemd start the gateway described by `context` instead of
/// launching `exe` directly. `None`, so the caller launches it, when that does
/// not have the service loaded or would run something else: another program or
/// registry, a network listener, an idle timeout, different `flags`, without a
/// setting of this environment or with telemetry this environment turns off.
#[must_use]
pub fn start_registered_service(
    exe: &Path,
    registry_dir: &Path,
    context: &GatewayLaunchContext,
    flags: &LaunchFlags,
) -> Option<RegisteredService> {
    let saved_telemetry = settings::get_bool(telemetry::SETTING, true);
    matching_service(exe, registry_dir, context, flags, saved_telemetry)
        .filter(RegisteredService::start)
}

/// Whether the service would run the gateway described by `context` if telemetry
/// were off in the saved settings too, and not only in this environment.
#[must_use]
pub fn only_telemetry_keeps_service_out(
    exe: &Path,
    registry_dir: &Path,
    context: &GatewayLaunchContext,
    flags: &LaunchFlags,
) -> bool {
    let matches = |saved| matching_service(exe, registry_dir, context, flags, saved).is_some();
    settings::get_bool(telemetry::SETTING, true) && !matches(true) && matches(false)
}

/// The loaded service, when it runs the gateway described by `context`.
fn matching_service(
    exe: &Path,
    registry_dir: &Path,
    context: &GatewayLaunchContext,
    flags: &LaunchFlags,
    saved_telemetry: bool,
) -> Option<RegisteredService> {
    let service = registered_service(context.host.as_deref()?, context.port?)?;
    let same = context.gateway_idle_timeout_secs == Some(0)
        && context.remote_port.unwrap_or(0) == 0
        && same_path(exe, &service.program)
        && same_path(registry_dir, &meshy_dcc_paths::home_registry_dir().ok()?);
    if !same {
        return None;
    }
    let environment = service.environment()?;
    let service_env = |name: &str| environment.get(name).cloned();
    let as_asked = flags.match_service(&service.args, service_env)
        && service_does_as_asked(
            |name| std::env::var(name).ok(),
            service_env,
            saved_telemetry,
        );
    as_asked.then_some(service)
}

impl RegisteredService {
    #[cfg(any(target_os = "linux", target_os = "macos", windows, test))]
    fn from_command(command: Vec<String>, definition: PathBuf) -> Option<Self> {
        let mut command = command.into_iter();
        Some(Self {
            program: PathBuf::from(command.next()?),
            args: command.collect(),
            definition,
        })
    }

    fn port(&self) -> u16 {
        let mut args = self.args.iter().skip_while(|arg| *arg != "--port");
        args.nth(1)
            .and_then(|port| port.parse().ok())
            .unwrap_or(DEFAULT_GATEWAY_PORT)
    }
}

fn same_path(a: &Path, b: &Path) -> bool {
    let resolve = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    resolve(a) == resolve(b)
}

// ── macOS ──────────────────────────────────────────────────────────────────

#[cfg(target_os = "macos")]
fn read_registration() -> Option<RegisteredService> {
    let plist = meshy_dcc_paths::user_home()?
        .join("Library/LaunchAgents")
        .join(format!("{MACOS_LAUNCH_AGENT_LABEL}.plist"));
    let xml = std::fs::read_to_string(&plist).ok()?;
    RegisteredService::from_command(program_arguments(&xml), plist)
}

/// `ProgramArguments` of the plist `service install` writes.
#[cfg(any(target_os = "macos", test))]
fn program_arguments(plist: &str) -> Vec<String> {
    let array = plist
        .split_once("<key>ProgramArguments</key>")
        .and_then(|(_, rest)| rest.split_once("</array>"))
        .map_or("", |(array, _)| array);
    array
        .split("<string>")
        .skip(1)
        .filter_map(|item| item.split_once("</string>"))
        .map(|(value, _)| {
            value
                .replace("&lt;", "<")
                .replace("&gt;", ">")
                .replace("&quot;", "\"")
                .replace("&apos;", "'")
                .replace("&amp;", "&")
        })
        .collect()
}

#[cfg(target_os = "macos")]
impl RegisteredService {
    /// What launchd says about the service when it loaded this plist. launchd
    /// knows jobs by user and label only, so the path is what tells this home's
    /// service from another's.
    fn loaded_job(&self) -> Option<String> {
        loaded_job().filter(|job| {
            job_field(job, "path").is_some_and(|path| same_path(Path::new(path), &self.definition))
        })
    }

    /// The variables launchd starts the loaded service with next.
    fn environment(&self) -> Option<HashMap<String, String>> {
        self.loaded_job().map(|job| job_environment(&job))
    }

    /// The process launchd runs for the service now.
    #[must_use]
    pub fn pid(&self) -> Option<u32> {
        service_process()
    }

    /// Ask launchd to start the service. Does nothing while it runs.
    pub fn start(&self) -> bool {
        launchctl(&["kickstart", &launch_target()]).is_some()
    }

    /// End the service's process when it only waits for the port that the
    /// gateway `gateway_pid` serves: it would take the port over with the
    /// release it was started from. A clean exit is not restarted by launchd.
    pub fn stop_standby(&self, gateway_pid: u32) {
        let listeners = crate::listener_pids_on_port(self.port());
        let waits = |pid| listeners.contains(&gateway_pid) && !listeners.contains(&pid);
        if self.loaded_job().is_some() && self.pid().is_some_and(waits) {
            let _ = launchctl(&["kill", "SIGTERM", &launch_target()]);
        }
    }
}

/// What launchd says about the job with our label, whichever home it is from.
#[cfg(target_os = "macos")]
fn loaded_job() -> Option<String> {
    launchctl(&["print", &launch_target()])
}

/// The process launchd runs for that job now.
#[cfg(target_os = "macos")]
pub(crate) fn service_process() -> Option<u32> {
    job_field(&loaded_job()?, "pid")?.parse().ok()
}

#[cfg(target_os = "macos")]
fn launch_target() -> String {
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    format!("gui/{uid}/{MACOS_LAUNCH_AGENT_LABEL}")
}

/// Run `launchctl`; its output when it succeeded.
#[cfg(target_os = "macos")]
fn launchctl(args: &[&str]) -> Option<String> {
    let output = std::process::Command::new("launchctl")
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        tracing::debug!(
            ?args,
            stderr = %String::from_utf8_lossy(&output.stderr).trim(),
            "launchctl failed"
        );
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The first `name = value` line of `launchctl print`, which lists the job's
/// own fields before those of its sections.
#[cfg(any(target_os = "macos", test))]
fn job_field<'a>(job: &'a str, name: &str) -> Option<&'a str> {
    job.lines()
        .filter_map(|line| line.trim().split_once(" = "))
        .find_map(|(key, value)| (key == name).then_some(value))
}

/// The variables launchd starts the job with next, from its `launchctl print`:
/// `NAME => value` lines in the sections for the inherited, the default and the
/// job's own environment, where a later section wins.
#[cfg(any(target_os = "macos", test))]
fn job_environment(job: &str) -> HashMap<String, String> {
    let mut in_environment = false;
    let mut variables = HashMap::new();
    for line in job.lines().map(str::trim_start) {
        if let Some((name, value)) = line.split_once(" =>").filter(|_| in_environment) {
            let value = value.strip_prefix(' ').unwrap_or(value);
            variables.insert(name.to_string(), value.to_string());
        } else if let Some(section) = line.strip_suffix(" = {") {
            in_environment = section == "environment" || section.ends_with(" environment");
        } else if line == "}" {
            in_environment = false;
        }
    }
    variables
}

// ── Linux ──────────────────────────────────────────────────────────────────

#[cfg(target_os = "linux")]
fn read_registration() -> Option<RegisteredService> {
    let home = meshy_dcc_paths::user_home()?;
    systemd::unit_paths(&home, std::env::var_os("XDG_CONFIG_HOME"))
        .into_iter()
        .find_map(|path| {
            let unit = std::fs::read_to_string(&path).ok()?;
            RegisteredService::from_command(systemd::unit_command(&unit), path)
        })
}

#[cfg(target_os = "linux")]
impl RegisteredService {
    /// What systemd says about the unit when it loaded this file, not one of
    /// another home.
    fn loaded_unit(&self) -> Option<HashMap<String, String>> {
        systemd::unit_properties().ok().filter(|unit| {
            unit.get("FragmentPath")
                .is_some_and(|path| same_path(Path::new(path), &self.definition))
        })
    }

    /// The variables systemd starts the loaded service with next.
    fn environment(&self) -> Option<HashMap<String, String>> {
        self.loaded_unit()
            .map(|unit| systemd::unit_environment(&unit))
    }

    /// The process systemd runs for the service now.
    #[must_use]
    pub fn pid(&self) -> Option<u32> {
        let pid = self.loaded_unit()?.get("MainPID")?.parse().ok()?;
        (pid != 0).then_some(pid)
    }

    /// Ask systemd to start the service. Does nothing while it runs.
    pub fn start(&self) -> bool {
        systemd::systemctl(&["start", systemd::UNIT_NAME]).is_ok()
    }

    /// As on macOS. systemd does not restart a unit it was asked to stop.
    pub fn stop_standby(&self, gateway_pid: u32) {
        let listeners = crate::listener_pids_on_port(self.port());
        let waits = |pid| listeners.contains(&gateway_pid) && !listeners.contains(&pid);
        if self.pid().is_some_and(waits) {
            let _ = systemd::systemctl(&["stop", systemd::UNIT_NAME]);
        }
    }
}

// ── Windows ────────────────────────────────────────────────────────────────

#[cfg(windows)]
fn read_registration() -> Option<RegisteredService> {
    let mut command = std::process::Command::new("reg");
    command.args(["query", WINDOWS_RUN_KEY, "/v", WINDOWS_RUN_VALUE_NAME]);
    crate::port_holders::hidden_console(&mut command);
    let output = command.output().ok().filter(|out| out.status.success())?;
    let line = run_entry(&String::from_utf8_lossy(&output.stdout))?;
    RegisteredService::from_command(split_command(&line), PathBuf::new())
}

/// The command of the sign-in entry in `reg query` output
/// (`    MeshyDccGateway    REG_SZ    "C:\...\meshy-dcc.exe" gateway ...`).
#[cfg(any(windows, test))]
fn run_entry(output: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let rest = line.trim().strip_prefix(WINDOWS_RUN_VALUE_NAME)?;
        let (_, command) = rest.trim_start().split_once(char::is_whitespace)?;
        Some(command.trim().to_string())
    })
}

/// Split a sign-in command: a program, quoted when `service install` wrote
/// it, and plain arguments.
#[cfg(any(windows, test))]
fn split_command(command: &str) -> Vec<String> {
    let (program, args) = match command.strip_prefix('"') {
        Some(rest) => rest.split_once('"').unwrap_or((rest, "")),
        None => command.split_once(' ').unwrap_or((command, "")),
    };
    std::iter::once(program)
        .chain(args.split_whitespace())
        .map(str::to_string)
        .collect()
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn read_registration() -> Option<RegisteredService> {
    None
}

/// Only launchd and systemd can be asked to run the service; elsewhere it is
/// launched like any other gateway.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
impl RegisteredService {
    fn environment(&self) -> Option<HashMap<String, String>> {
        None
    }

    #[must_use]
    pub fn pid(&self) -> Option<u32> {
        None
    }

    pub fn start(&self) -> bool {
        false
    }

    pub fn stop_standby(&self, _gateway_pid: u32) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    fn service(args: &[&str]) -> RegisteredService {
        let command = std::iter::once(&"/opt/meshy-dcc")
            .chain(args)
            .map(ToString::to_string)
            .collect();
        RegisteredService::from_command(command, PathBuf::new()).unwrap()
    }

    #[test]
    fn the_service_owns_the_port_its_command_names_or_the_default() {
        assert_eq!(service(&["gateway", "--gateway-persist"]).port(), 19765);
        assert_eq!(service(&["gateway", "--port", "29765"]).port(), 29765);
        assert_eq!(service(&["gateway", "--port"]).port(), 19765);
    }

    fn as_asked(caller: &[(&str, &str)], service: &[(&str, &str)], saved_telemetry: bool) -> bool {
        let lookup = |variables: &[(&str, &str)], name: &str| {
            let found = variables.iter().find(|(key, _)| *key == name);
            found.map(|(_, value)| value.to_string())
        };
        service_does_as_asked(
            |name| lookup(caller, name),
            |name| lookup(service, name),
            saved_telemetry,
        )
    }

    #[test]
    fn telemetry_counts_only_when_the_service_would_send_what_the_caller_turned_off() {
        let off: [&[(&str, &str)]; 4] = [
            &[("MESHY_DCC_TELEMETRY", "0")],
            &[("DO_NOT_TRACK", "1")],
            &[("MESHY_DCC_TELEMETRY", "")],
            &[("CI", "true")],
        ];
        let on: [&[(&str, &str)]; 3] = [
            &[],
            &[("MESHY_DCC_TELEMETRY", "1")],
            &[("DO_NOT_TRACK", "0")],
        ];
        let mut all = off.map(|variables| (variables, true)).to_vec();
        all.extend(on.map(|variables| (variables, false)));
        for saved in [true, false] {
            for (service, service_off) in &all {
                for (caller, caller_off) in &all {
                    let sends = saved && !service_off;
                    assert_eq!(
                        as_asked(caller, service, saved),
                        !(sends && *caller_off),
                        "saved {saved}, service {service:?}, caller {caller:?}"
                    );
                }
            }
        }
        // The saved setting is the service's only when both read the same file.
        let file = std::env::temp_dir().join("settings.json");
        let file = [(SETTINGS_FILE_ENV, file.to_str().unwrap())];
        assert!(!as_asked(off[0], &file, false));
        assert!(as_asked(&[off[0][0], file[0]], &file, false));
        let relative = [(SETTINGS_FILE_ENV, "settings.json")];
        assert!(!as_asked(&[off[0][0], relative[0]], &relative, false));
    }

    #[test]
    fn settings_count_unless_the_service_has_the_same() {
        let database = [("MESHY_DCC_GATEWAY_ADMIN_DB", "/tmp/a.db")];
        assert!(!as_asked(&database, &[], true));
        assert!(!as_asked(&database, &[(database[0].0, "/tmp/b.db")], true));
        assert!(as_asked(&database, &database, true));
        assert!(as_asked(&[], &database, true));
        assert!(as_asked(&[(database[0].0, "")], &[], true));
    }

    #[test]
    fn the_job_environment_comes_from_its_environment_sections() {
        let job = "gui/501/ai.meshy.dcc.gateway = {\n\tpath = /a/b.plist\n\n\targuments = {\n\
            \t\tDO_NOT_TRACK => 1\n\t}\n\n\tinherited environment = {\n\t\tA => 0\n\
            \t\tB => x = y => z\n\t}\n\n\tdefault environment = {\n\t\tPATH => /bin\n\t}\n\n\
            \tenvironment = {\n\t\tA => 1\n\t\tD => \n\t\tE =>\n\t}\n\n\tpid = 42\n\tsemaphores = {\n\
            \t\tC => 0\n\t}\n}";
        let expected = [
            ("A", "1"),
            ("B", "x = y => z"),
            ("PATH", "/bin"),
            ("D", ""),
            ("E", ""),
        ];
        assert_eq!(
            job_environment(job),
            expected.map(|(k, v)| (k.to_string(), v.to_string())).into()
        );
        assert!(job_environment("").is_empty());
    }

    #[test]
    fn a_replacement_keeps_a_chosen_idle_timeout() {
        assert_eq!(replacement_idle_timeout("127.0.0.1", 19765, 120), 120);
        // Nothing is registered for another host, so the default stays too.
        assert_eq!(replacement_idle_timeout("192.0.2.1", 19765, 30), 30);
    }

    #[test]
    fn the_command_is_read_from_the_launch_agent() {
        let plist = "<dict><key>Label</key><string>x</string>\
            <key>ProgramArguments</key><array>\n<string>/Users/a &amp; b/meshy-dcc</string>\
            <string>gateway</string></array><key>K</key><string>z</string></dict>";
        assert_eq!(
            program_arguments(plist),
            ["/Users/a & b/meshy-dcc", "gateway"]
        );
        assert!(program_arguments("not a plist").is_empty());
    }

    #[test]
    fn the_command_is_read_from_the_windows_sign_in_entry() {
        let output = "\r\nHKEY_CURRENT_USER\\Software\\...\\Run\r\n    \
            MeshyDccGateway    REG_SZ    \"C:\\Program Files\\Meshy\\meshy-dcc.exe\" gateway --daemon\r\n\r\n";
        let command = split_command(&run_entry(output).unwrap());
        assert_eq!(
            command,
            [
                "C:\\Program Files\\Meshy\\meshy-dcc.exe",
                "gateway",
                "--daemon"
            ]
        );
        assert_eq!(run_entry("ERROR: not found"), None);
    }

    #[test]
    fn job_fields_come_from_the_job_not_its_sections() {
        let job = "gui/501/ai.meshy.dcc.gateway = {\n\tpath = /a/b.plist\n\tstate = running\n\
            \tprogram = /opt/meshy-dcc\n\tpid = 42\n\tenvironment = {\n\t\tpath = nope\n\t}\n}";
        assert_eq!(job_field(job, "path"), Some("/a/b.plist"));
        assert_eq!(job_field(job, "pid"), Some("42"));
        assert_eq!(job_field(job, "exit"), None);
    }
}
