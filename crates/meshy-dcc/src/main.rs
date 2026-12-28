use std::ffi::OsStr;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use meshy_dcc::presentation::cli;
use meshy_dcc::presentation::output::{ErrorEnvelope, ExitCode, OutputFormat, OutputWriter};

const MAIN_THREAD_STACK_BYTES: usize = 8 * 1024 * 1024;

/// Detect `meshy-dcc-server` multi-call invocation from `argv[0]` (e.g. a
/// symlink, hardlink, or alias named `meshy-dcc-server` or `meshy-dcc-server.exe`).
fn is_server_multicall_argv0(argv0: Option<&OsStr>) -> bool {
    argv0
        .and_then(|raw| Path::new(raw).file_stem())
        .and_then(OsStr::to_str)
        .is_some_and(|stem| stem.eq_ignore_ascii_case("meshy-dcc-server"))
}

/// Server-runtime subcommands that install their own graceful SIGINT/SIGTERM
/// shutdown handler instead of exiting immediately with `ExitCode::Cancelled`.
fn uses_server_signal_handler() -> bool {
    matches!(
        std::env::args().nth(1).as_deref(),
        Some("serve" | "server" | "auto" | "sidecar" | "translate")
    )
}

fn main() {
    // SAFETY: this is the first thing the process does. The tokio runtime is
    // built below in `run_runtime`, so no other thread exists yet to read or
    // write the environment.
    unsafe { meshy_dcc_updater::leave_staged::take_from_environment() };
    // Before an update can replace the file.
    let _ = meshy_dcc_updater::current_exe();
    // Before any gateway starts in this process.
    #[cfg(feature = "webapp-import")]
    meshy_dcc_webapp_bridge::register();

    // Windows defaults the main thread to a 1 MiB stack, which unoptimized
    // builds of the top-level CLI async state machine exceed. Match the 8 MiB
    // stack used on macOS/Linux before entering the Tokio runtime.
    let handle = std::thread::Builder::new()
        .name("meshy-dcc-main".to_string())
        .stack_size(MAIN_THREAD_STACK_BYTES)
        .spawn(run_runtime)
        .expect("spawn meshy-dcc main thread");
    if let Err(payload) = handle.join() {
        std::panic::resume_unwind(payload);
    }
}

fn run_runtime() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(MAIN_THREAD_STACK_BYTES)
        .build()
        .expect("build tokio runtime");
    runtime.block_on(Box::pin(async_main()));
}

async fn async_main() {
    // Gateways and DCCs this command starts outlive it; on Windows they would
    // otherwise keep the caller's output pipes open.
    meshy_dcc_gateway_ensure::keep_std_handles_from_children();

    // Multi-call argv[0] dispatch: invoking the binary as `meshy-dcc-server`
    // routes straight into the server CLI surface (preserving symlink,
    // hardlink, alias, and upgrade compatibility). Because this executable is
    // always the Multi-Call `meshy-dcc` binary, pass `"meshy-dcc"` explicitly
    // as its update identity regardless of how `argv[0]` / `current_exe()`
    // spells the link name.
    if is_server_multicall_argv0(std::env::args_os().next().as_deref()) {
        #[cfg(feature = "gateway")]
        {
            match Box::pin(meshy_dcc_server::async_main_for_binary(
                meshy_dcc_server::update::MULTICALL_CLI_BINARY_NAME,
            ))
            .await
            {
                Ok(()) => std::process::exit(ExitCode::Success.as_i32()),
                Err(e) => {
                    eprintln!("Error: {e:#}");
                    std::process::exit(ExitCode::GeneralError.as_i32());
                }
            }
        }
        #[cfg(not(feature = "gateway"))]
        {
            let writer = OutputWriter::new(OutputFormat::auto_detect());
            let envelope = ErrorEnvelope::new(
                "FEATURE_DISABLED",
                "this meshy-dcc binary was built as client-only (without the `gateway` feature) and cannot run in `meshy-dcc-server` multi-call mode; install the desktop Multi-Call build or connect to an existing gateway with --base-url",
                ExitCode::Unavailable,
            );
            let _ = writer.write_error(&envelope);
            std::process::exit(ExitCode::Unavailable.as_i32());
        }
    }

    let cancelled = Arc::new(AtomicBool::new(false));
    if !uses_server_signal_handler() {
        let cancelled_clone = cancelled.clone();

        // SIGINT handler → exit code 5 (Cancelled) per ADR 018.
        tokio::spawn(async move {
            tokio::signal::ctrl_c().await.ok();
            cancelled_clone.store(true, Ordering::SeqCst);
            // A `doctor` adapter probe runs outside the terminal's process group.
            // SIGHUP, SIGQUIT and SIGTERM are hooked where the first probe starts.
            meshy_dcc::application::adapter_import::stop_running_probe();
            // An import this command waits for stops too, unless it is already
            // importing into the application.
            meshy_dcc::application::cloud_import::cancel_waiting_imports().await;
            // Write cancellation error to stderr and exit immediately.
            let writer = OutputWriter::new(OutputFormat::Human);
            let envelope = ErrorEnvelope::new(
                "CANCELLED",
                "operation cancelled by signal (SIGINT)",
                ExitCode::Cancelled,
            );
            let _ = writer.write_error(&envelope);
            std::process::exit(ExitCode::Cancelled.as_i32());
        });
    }

    // Check for cancellation before running.
    if cancelled.load(Ordering::SeqCst) {
        std::process::exit(ExitCode::Cancelled.as_i32());
    }

    let result = Box::pin(cli::run()).await;

    match result {
        Ok(()) => std::process::exit(ExitCode::Success.as_i32()),
        Err(e) => {
            // Error already handled in run_with_args; fallback for uncaught errors.
            let writer = OutputWriter::new(OutputFormat::Human);
            let envelope =
                ErrorEnvelope::new("INTERNAL_ERROR", format!("{e:#}"), ExitCode::GeneralError);
            let _ = writer.write_error(&envelope);
            std::process::exit(ExitCode::GeneralError.as_i32());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::is_server_multicall_argv0;
    use std::ffi::OsStr;

    #[test]
    fn multicall_argv0_detects_meshy_dcc_server_variants() {
        assert!(is_server_multicall_argv0(Some(OsStr::new(
            "meshy-dcc-server"
        ))));
        assert!(is_server_multicall_argv0(Some(OsStr::new(
            "/usr/local/bin/meshy-dcc-server"
        ))));
        assert!(is_server_multicall_argv0(Some(OsStr::new(
            "meshy-dcc-server.exe"
        ))));
        assert!(is_server_multicall_argv0(Some(OsStr::new(
            "MESHY-DCC-SERVER.EXE"
        ))));
        assert!(!is_server_multicall_argv0(Some(OsStr::new("meshy-dcc"))));
        assert!(!is_server_multicall_argv0(Some(OsStr::new(
            "/usr/local/bin/meshy-dcc"
        ))));
        assert!(!is_server_multicall_argv0(None));
    }
}
