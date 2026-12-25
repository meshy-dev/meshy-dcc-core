//! The systemd user service that `meshy-dcc service install` writes on Linux,
//! and what `systemctl --user` says about it.

#[cfg(any(target_os = "linux", test))]
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The unit's name, and its file name.
pub const UNIT_NAME: &str = "meshy-dcc-gateway.service";

/// Runs its arguments, for launchers that take any argument but not any program
/// path: systemd refuses one with a quote or a backslash in it. The shell
/// replaces itself with the program, so that is the unit's main process.
pub const RUN_ARGUMENTS: [&str; 3] = ["/bin/sh", "-c", r#"exec "$0" "$@""#];

/// Where the unit file can be, the first choice first. systemd reads
/// `$XDG_CONFIG_HOME/systemd/user` or, when its own environment does not set
/// that variable, `~/.config/systemd/user`.
#[must_use]
pub fn unit_paths(home: &Path, xdg_config_home: Option<OsString>) -> Vec<PathBuf> {
    let default = home.join(".config");
    let mut config_dirs: Vec<PathBuf> = xdg_config_home
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute() && *dir != default)
        .into_iter()
        .collect();
    config_dirs.push(default);
    config_dirs
        .into_iter()
        .map(|dir| dir.join("systemd/user").join(UNIT_NAME))
        .collect()
}

/// `ExecStart=` for `program` with `args`.
#[must_use]
pub fn exec_start(program: &str, args: &[&str]) -> String {
    let words: Vec<String> = RUN_ARGUMENTS
        .iter()
        .chain([&program])
        .chain(args)
        .map(|word| quote(word))
        .collect();
    format!("ExecStart={}", words.join(" "))
}

/// One word of a unit's command line. `%` starts a specifier and `$` a
/// variable, inside quotes too.
fn quote(word: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-".contains(c);
    if word.chars().all(plain) {
        return word.to_string();
    }
    let escaped = word
        .replace('\\', r"\\")
        .replace('"', "\\\"")
        .replace('%', "%%")
        .replace('$', "$$");
    format!("\"{escaped}\"")
}

/// The program and arguments that [`exec_start`] put in `unit`.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn unit_command(unit: &str) -> Vec<String> {
    let line = unit
        .lines()
        .find_map(|line| line.strip_prefix("ExecStart="))
        .unwrap_or_default();
    split_words(line)
        .iter()
        .map(|word| word.replace("%%", "%").replace("$$", "$"))
        .skip(RUN_ARGUMENTS.len())
        .collect()
}

/// Split what systemd writes as a list of words: `plain "quoted" $'quoted'`,
/// with backslash escapes. A quote inside a word is part of it: systemd 239
/// (RHEL 8) does not quote the words of `Environment=` at all, and prints
/// `[unprintable]` for one with a space. `_words` in the Python launcher's
/// `_gateway_service.py` reads the same way.
#[cfg(any(target_os = "linux", test))]
fn split_words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote = None;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => word.get_or_insert_default().push(match chars.next() {
                Some('n') => '\n',
                Some('t') => '\t',
                escaped => escaped.unwrap_or('\\'),
            }),
            '"' | '\''
                if quote.is_none()
                    && word
                        .as_ref()
                        .is_none_or(|word| word.is_empty() || word.ends_with('=')) =>
            {
                quote = Some(c);
                word.get_or_insert_default();
            }
            _ if quote == Some(c) => quote = None,
            '$' if quote.is_none() && chars.peek() == Some(&'\'') => {
                quote = chars.next();
                word.get_or_insert_default();
            }
            _ if quote.is_none() && c.is_ascii_whitespace() => words.extend(word.take()),
            _ => word.get_or_insert_default().push(c),
        }
    }
    words.extend(word);
    words
}

/// The variables in `NAME=value` words, where a later one wins.
#[cfg(any(target_os = "linux", test))]
fn variables(words: impl IntoIterator<Item = String>) -> HashMap<String, String> {
    words
        .into_iter()
        .filter_map(|word| {
            let (name, value) = word.split_once('=')?;
            Some((name.to_string(), value.to_string()))
        })
        .collect()
}

/// `systemctl show` output, one `Name=value` per line.
#[cfg(any(target_os = "linux", test))]
fn properties(output: &str) -> HashMap<String, String> {
    variables(output.lines().map(str::to_string))
}

/// Why systemd cannot run a service for this user, if it cannot.
#[cfg(target_os = "linux")]
#[must_use]
pub fn unavailable() -> Option<String> {
    let error = systemctl(&["show-environment"]).err()?;
    let wsl = std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .is_ok_and(|release| release.to_ascii_lowercase().contains("microsoft"));
    Some(describe_unavailable(&error, wsl))
}

#[cfg(any(target_os = "linux", test))]
fn describe_unavailable(error: &str, wsl: bool) -> String {
    let hint = if wsl {
        " In WSL, set `systemd=true` under `[boot]` in /etc/wsl.conf and run `wsl --shutdown`."
    } else {
        ""
    };
    format!("systemd does not run user services here ({error}).{hint}")
}

/// What systemd knows about the unit; `LoadState` is `not-found` when it has
/// none.
///
/// # Errors
/// What `systemctl` said when it could not ask.
#[cfg(target_os = "linux")]
pub fn unit_properties() -> Result<HashMap<String, String>, String> {
    let names = "--property=LoadState,ActiveState,UnitFileState,FragmentPath,MainPID,Environment";
    systemctl(&["show", names, UNIT_NAME]).map(|output| properties(&output))
}

/// The variables systemd starts services with: those of the user's session.
#[cfg(target_os = "linux")]
#[must_use]
pub fn user_environment() -> HashMap<String, String> {
    let output = systemctl(&["show-environment"]).unwrap_or_default();
    // One variable a line, its value quoted when it needs to be.
    variables(output.lines().flat_map(split_words))
}

/// The variables systemd starts the unit with next.
#[cfg(target_os = "linux")]
pub(crate) fn unit_environment(unit: &HashMap<String, String>) -> HashMap<String, String> {
    let own = unit.get("Environment").map(String::as_str);
    let mut environment = user_environment();
    environment.extend(variables(split_words(own.unwrap_or_default())));
    environment
}

/// Run `systemctl --user`; its output when it succeeded.
///
/// # Errors
/// What it said when it did not.
#[cfg(target_os = "linux")]
pub fn systemctl(args: &[&str]) -> Result<String, String> {
    let mut command = std::process::Command::new("systemctl");
    command
        .arg("--user")
        .args(args)
        .stdin(std::process::Stdio::null());
    if std::env::var_os("XDG_RUNTIME_DIR").is_none() {
        // Without it (`su`, cron) systemctl does not look for the user's
        // systemd, which may well be running.
        // SAFETY: getuid has no preconditions and cannot fail.
        let runtime_dir = format!("/run/user/{}", unsafe { libc::getuid() });
        if Path::new(&runtime_dir).is_dir() {
            command.env("XDG_RUNTIME_DIR", runtime_dir);
        }
    }
    let output = command.output().map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => "systemctl is not installed".to_string(),
        _ => format!("could not run systemctl: {error}"),
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        tracing::debug!(?args, %stderr, "systemctl failed");
        return Err(match stderr.lines().next() {
            Some(line) => line.trim_end_matches('.').to_string(),
            None => format!("systemctl {} failed", args.join(" ")),
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_line_reads_back_as_it_was_written() {
        for program in [
            "/home/artist/.local/bin/meshy-dcc",
            "/home/a b/meshy-dcc",
            "/home/美术/meshy-dcc",
            r#"/home/it's "50% $HOME" $$ %% a\b;#/meshy-dcc"#,
        ] {
            let line = exec_start(program, &["gateway", "--standby"]);
            assert_eq!(
                unit_command(&format!("[Service]\n{line}\nRestart=on-failure\n")),
                [program, "gateway", "--standby"]
            );
        }
        assert!(unit_command("[Service]\n").is_empty());
    }

    /// The escapes systemd.service(5) asks for.
    #[test]
    fn a_command_line_is_quoted_for_systemd() {
        assert_eq!(
            exec_start(r#"/a b/100%/$x/"q"\c"#, &["gateway"]),
            r#"ExecStart=/bin/sh -c "exec \"$$0\" \"$$@\"" "/a b/100%%/$$x/\"q\"\\c" gateway"#
        );
    }

    #[test]
    fn words_come_out_of_systemd_quoting() {
        assert_eq!(
            split_words(r#"A=1 "B=x \"y\"" $'C=it\'s\n' D=  E="#),
            ["A=1", r#"B=x "y""#, "C=it's\n", "D=", "E="]
        );
    }

    /// The Python launcher reads the same samples.
    #[test]
    fn the_words_systemd_writes_are_read_as_in_python() {
        let samples = include_str!("../../../tests/fixtures/systemd-words.json");
        let samples: Vec<serde_json::Value> = serde_json::from_str(samples).unwrap();
        for sample in samples {
            let words = split_words(sample["text"].as_str().unwrap());
            assert_eq!(serde_json::json!(words), sample["words"], "{sample}");
        }
    }

    #[test]
    fn unit_properties_are_read_by_name() {
        let unit = properties("LoadState=loaded\nMainPID=42\nEnvironment=A=1 \"B=x y\"\n");
        assert_eq!(unit["MainPID"], "42");
        let environment = variables(split_words(&unit["Environment"]));
        assert_eq!((&*environment["A"], &*environment["B"]), ("1", "x y"));
    }

    /// Printed by systemd 239 on Rocky Linux 8 for a unit with
    /// `Environment=A=1 "B=x y" "C=it's" "D=q\\"q" "E=美术"`.
    #[test]
    fn systemd_239_output_is_understood() {
        let unit = properties(
            r#"MainPID=367
Environment=A=1 [unprintable] C=it's D=q"q E=美术
LoadState=loaded
ActiveState=active
FragmentPath=/home/artist/.config/systemd/user/meshy-dcc-gateway.service
UnitFileState=enabled
"#,
        );
        assert_eq!(
            [
                &*unit["LoadState"],
                &unit["ActiveState"],
                &unit["UnitFileState"],
                &unit["MainPID"]
            ],
            ["loaded", "active", "enabled", "367"]
        );
        let environment = variables(split_words(&unit["Environment"]));
        let expected = [("A", "1"), ("C", "it's"), ("D", "q\"q"), ("E", "美术")];
        assert_eq!(
            environment,
            expected
                .map(|(name, value)| (name.into(), value.into()))
                .into()
        );

        let removed = properties(
            "MainPID=0\nEnvironment=\nLoadState=not-found\nActiveState=inactive\nFragmentPath=\nUnitFileState=\n",
        );
        assert_eq!(removed["LoadState"], "not-found");

        // `show-environment`
        let session = r#"HOME=/home/artist
PROBE=$'a b "c" $d \\e'
QUOTE=$'it\'s'
UNICODE=$'美术 x'"#;
        let session = variables(session.lines().flat_map(split_words));
        assert_eq!(session["PROBE"], r#"a b "c" $d \e"#);
        assert_eq!(
            [&*session["HOME"], &session["QUOTE"], &session["UNICODE"]],
            ["/home/artist", "it's", "美术 x"]
        );
    }

    #[test]
    fn the_unit_is_looked_for_where_systemd_reads_it() {
        let home = Path::new("/home/artist");
        let default = home.join(".config/systemd/user").join(UNIT_NAME);
        let paths = |dir: &str| unit_paths(home, Some(dir.into()));
        assert_eq!(unit_paths(home, None), vec![default.clone()]);
        assert_eq!(paths(""), vec![default.clone()]);
        assert_eq!(paths("/home/artist/.config"), vec![default.clone()]);
        // `is_absolute` wants a drive letter on Windows.
        #[cfg(unix)]
        assert_eq!(
            paths("/xdg"),
            [Path::new("/xdg/systemd/user").join(UNIT_NAME), default]
        );
    }

    #[test]
    fn a_missing_systemd_is_explained() {
        let error = "Failed to connect to bus: No medium found";
        let message = describe_unavailable(error, false);
        assert!(message.contains(error) && !message.contains("WSL"));
        assert!(describe_unavailable(error, true).contains("/etc/wsl.conf"));
    }
}
