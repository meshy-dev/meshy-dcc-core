//! `meshy-dcc-launcher` runs the `meshy-dcc` next to it with the same
//! arguments and no console window.
//!
//! `meshy-dcc.exe` is a console program, so Windows opens a console window
//! whenever it is started outside a terminal. The Windows installer points the
//! `meshy-dcc://` link handler, the startup entry and the Start menu shortcut
//! at this launcher instead.
//!
//! When a command the user started (`handle-url` from a link, `ui` from the
//! shortcut) fails, its error is shown in a message box. The startup entry
//! (`gateway --daemon`) fails silently; the gateway keeps its own log.

#![cfg_attr(windows, windows_subsystem = "windows")]

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};

const CLI: &str = if cfg!(windows) {
    "meshy-dcc.exe"
} else {
    "meshy-dcc"
};

/// Longest error text shown in the message box.
const MAX_MESSAGE_CHARS: usize = 600;

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err((message, code)) => {
            if reports_errors(&args) {
                show_error(&message);
            }
            ExitCode::from(code)
        }
    }
}

fn run(args: &[OsString]) -> Result<(), (String, u8)> {
    let cli = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(CLI)))
        .filter(|cli| cli.is_file())
        .ok_or_else(|| {
            (
                format!("{CLI} was not found next to meshy-dcc-launcher. Reinstall Meshy DCC."),
                1,
            )
        })?;

    // The error output goes to a file rather than a pipe: a gateway the
    // command starts could hold an inherited pipe open after it exits.
    let err_path = error_file_path();
    let stderr = std::fs::File::create(&err_path)
        .map(Stdio::from)
        .unwrap_or_else(|_| Stdio::null());

    let mut command = Command::new(&cli);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr);
    hide_console(&mut command);
    let status = command
        .status()
        .map_err(|err| (format!("Could not start {}: {err}", cli.display()), 1))?;

    let output = std::fs::read_to_string(&err_path).unwrap_or_default();
    let _ = std::fs::remove_file(&err_path);
    if status.success() {
        return Ok(());
    }
    let code = status
        .code()
        .and_then(|code| u8::try_from(code).ok())
        .filter(|code| *code != 0)
        .unwrap_or(1);
    let message =
        error_message(&output).unwrap_or_else(|| format!("meshy-dcc stopped with {status}."));
    Err((message, code))
}

fn error_file_path() -> PathBuf {
    std::env::temp_dir().join(format!("meshy-dcc-launcher-{}.err", std::process::id()))
}

/// Whether a failure of this command is shown to the user: the ones a person
/// started, not the startup entry.
fn reports_errors(args: &[OsString]) -> bool {
    args.iter().any(|arg| arg == "handle-url" || arg == "ui")
}

/// The message to show for what `meshy-dcc` wrote to stderr: the `message` of
/// its JSON error, or else the last lines of text.
fn error_message(stderr: &str) -> Option<String> {
    for line in stderr.lines().rev() {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
            continue;
        };
        if let Some(message) = value
            .pointer("/error/message")
            .and_then(serde_json::Value::as_str)
            .filter(|message| !message.trim().is_empty())
        {
            return Some(truncate(message.trim()));
        }
    }
    let lines: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let tail = lines[lines.len().saturating_sub(5)..].join("\n");
    (!tail.is_empty()).then(|| truncate(&tail))
}

fn truncate(text: &str) -> String {
    if text.chars().count() <= MAX_MESSAGE_CHARS {
        return text.to_string();
    }
    let mut out: String = text.chars().take(MAX_MESSAGE_CHARS).collect();
    out.push('…');
    out
}

#[cfg(windows)]
fn hide_console(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    command.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_console(_command: &mut Command) {}

#[cfg(windows)]
fn show_error(message: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MessageBoxW,
    };

    let wide = |text: &str| -> Vec<u16> { text.encode_utf16().chain(std::iter::once(0)).collect() };
    let text = wide(message);
    let caption = wide("Meshy DCC");
    // SAFETY: both strings are NUL-terminated UTF-16 buffers that outlive the call.
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            caption.as_ptr(),
            MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
        );
    }
}

#[cfg(not(windows))]
fn show_error(message: &str) {
    eprintln!("Meshy DCC: {message}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shows_the_json_error_message() {
        let stderr = r#"{"error":{"code":"INVALID_INPUT","message":"rejected import URL: URL host is not in the Meshy CDN allowlist: evil.example","exit_code":2}}"#;
        assert_eq!(
            error_message(stderr).as_deref(),
            Some("rejected import URL: URL host is not in the Meshy CDN allowlist: evil.example")
        );
        let with_log = format!("2026-12-01 WARN something\n{stderr}\n");
        assert!(
            error_message(&with_log)
                .unwrap()
                .starts_with("rejected import URL")
        );
    }

    #[test]
    fn falls_back_to_the_last_lines_of_text() {
        let stderr = "one\ntwo\n\nthree\nfour\nfive\nsix\n";
        assert_eq!(
            error_message(stderr).as_deref(),
            Some("two\nthree\nfour\nfive\nsix")
        );
        assert_eq!(error_message(""), None);
        assert_eq!(error_message("  \n "), None);
        let long = "x".repeat(MAX_MESSAGE_CHARS + 10);
        assert_eq!(
            error_message(&long).unwrap().chars().count(),
            MAX_MESSAGE_CHARS + 1
        );
    }

    #[test]
    fn only_commands_a_person_started_report_errors() {
        let args = |list: &[&str]| list.iter().map(OsString::from).collect::<Vec<_>>();
        assert!(reports_errors(&args(&[
            "handle-url",
            "meshy-dcc://open?tab=connectors"
        ])));
        assert!(reports_errors(&args(&["ui"])));
        assert!(!reports_errors(&args(&["gateway", "--daemon"])));
        assert!(!reports_errors(&args(&[])));
    }
}
