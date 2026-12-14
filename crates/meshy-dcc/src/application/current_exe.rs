//! Real location of the running `meshy-dcc` executable, re-exported from
//! `meshy-dcc-ops`.

pub use meshy_dcc_ops::current_exe::{current_exe, resolve};

/// Test fixture: a real install directory and a separate directory whose
/// `meshy-dcc` is a symlink to the real binary. `None` when this host cannot
/// create symlinks (Windows without Developer Mode or admin rights).
#[cfg(test)]
pub(crate) fn symlinked_install(
    root: &std::path::Path,
) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
    let install_dir = root.join("install");
    let links_dir = root.join("links");
    std::fs::create_dir_all(&install_dir).unwrap();
    std::fs::create_dir_all(&links_dir).unwrap();
    let name = if cfg!(windows) {
        "meshy-dcc.exe"
    } else {
        "meshy-dcc"
    };
    let real_exe = install_dir.join(name);
    std::fs::write(&real_exe, b"real binary").unwrap();
    let link_exe = links_dir.join(name);
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(&real_exe, &link_exe);
    #[cfg(windows)]
    let linked = std::os::windows::fs::symlink_file(&real_exe, &link_exe);
    linked.ok()?;
    Some((real_exe, link_exe))
}
