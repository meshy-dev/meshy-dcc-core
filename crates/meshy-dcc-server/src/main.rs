//! Thin standalone wrapper around `meshy_dcc_server` (for development and
//! backwards-compatible builds; desktop releases ship the Multi-Call
//! `meshy-dcc` binary).

fn main() -> anyhow::Result<()> {
    // SAFETY: this is the first thing the process does, before the runtime
    // below or any other thread exists to read or write the environment.
    unsafe { meshy_dcc_updater::leave_staged::take_from_environment() };
    // Before an update can replace the file.
    let _ = meshy_dcc_updater::current_exe();
    // Before any gateway starts in this process.
    #[cfg(feature = "webapp-import")]
    meshy_dcc_webapp_bridge::register();
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(Box::pin(meshy_dcc_server::async_main()))
}
