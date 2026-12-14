use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use meshy_dcc::presentation::cli;
use meshy_dcc::presentation::output::{ErrorEnvelope, ExitCode, OutputWriter};

const MAIN_THREAD_STACK_BYTES: usize = 8 * 1024 * 1024;

fn main() {
    // SAFETY: this is the first thing the process does. The tokio runtime is
    // built below in `run_runtime`, so no other thread exists yet to read or
    // write the environment.
    unsafe { meshy_dcc_updater::leave_staged::take_from_environment() };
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
    let cancelled = Arc::new(AtomicBool::new(false));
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
        let writer = OutputWriter::new(meshy_dcc::presentation::output::OutputFormat::Human);
        let envelope = ErrorEnvelope::new(
            "CANCELLED",
            "operation cancelled by signal (SIGINT)",
            ExitCode::Cancelled,
        );
        let _ = writer.write_error(&envelope);
        std::process::exit(ExitCode::Cancelled.as_i32());
    });

    // Check for cancellation before running.
    if cancelled.load(Ordering::SeqCst) {
        std::process::exit(ExitCode::Cancelled.as_i32());
    }

    let result = Box::pin(cli::run()).await;

    match result {
        Ok(()) => std::process::exit(ExitCode::Success.as_i32()),
        Err(e) => {
            // Error already handled in run_with_args; fallback for uncaught errors.
            let writer = OutputWriter::new(meshy_dcc::presentation::output::OutputFormat::Human);
            let envelope =
                ErrorEnvelope::new("INTERNAL_ERROR", format!("{e:#}"), ExitCode::GeneralError);
            let _ = writer.write_error(&envelope);
            std::process::exit(ExitCode::GeneralError.as_i32());
        }
    }
}
