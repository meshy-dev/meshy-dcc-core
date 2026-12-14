use std::path::Path;
use std::process::Command;

use tempfile::TempDir;

fn cli_bin() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_meshy-dcc"))
}

fn link_or_copy_as_server(dir: &Path) -> std::path::PathBuf {
    let dest = dir.join(format!("meshy-dcc-server{}", std::env::consts::EXE_SUFFIX));
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(cli_bin(), &dest).expect("symlink meshy-dcc-server");
    }
    #[cfg(not(unix))]
    {
        std::fs::copy(cli_bin(), &dest).expect("copy meshy-dcc-server");
    }
    dest
}

#[test]
fn multicall_explicit_subcommands_expose_server_help_and_catalog() {
    #[cfg(feature = "gateway")]
    for subcommand in ["serve", "server", "sidecar", "translate", "capture"] {
        let output = Command::new(cli_bin())
            .args([subcommand, "--help"])
            .output()
            .expect("run multicall subcommand --help");
        assert!(
            output.status.success(),
            "`meshy-dcc {subcommand} --help` failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let output = Command::new(cli_bin())
        .args(["catalog", "search", "--query", "blender"])
        .output()
        .expect("run `meshy-dcc catalog search`");
    assert!(
        output.status.success(),
        "`meshy-dcc catalog search` failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout).to_ascii_lowercase();
    assert!(
        stdout.contains("blender"),
        "expected blender in catalog search output: {stdout}"
    );
}

#[test]
fn multicall_argv0_dispatches_meshy_dcc_server_alias() {
    let dir = TempDir::new().unwrap();
    let server_alias = link_or_copy_as_server(dir.path());

    let version_out = Command::new(&server_alias)
        .arg("--version")
        .output()
        .expect("run meshy-dcc-server --version");
    #[cfg(feature = "gateway")]
    {
        assert!(
            version_out.status.success(),
            "meshy-dcc-server --version failed: {}",
            String::from_utf8_lossy(&version_out.stderr)
        );
        let stdout = String::from_utf8_lossy(&version_out.stdout);
        assert!(
            stdout.contains(env!("CARGO_PKG_VERSION")),
            "expected package version in output: {stdout}"
        );

        let help_out = Command::new(&server_alias)
            .arg("--help")
            .output()
            .expect("run meshy-dcc-server --help");
        assert!(
            help_out.status.success(),
            "meshy-dcc-server --help failed: {}",
            String::from_utf8_lossy(&help_out.stderr)
        );
        let help_stdout = String::from_utf8_lossy(&help_out.stdout);
        assert!(
            help_stdout.contains("sidecar") && help_stdout.contains("gateway"),
            "expected server subcommands in argv[0] dispatch help: {help_stdout}"
        );

        let catalog_out = Command::new(&server_alias)
            .args(["catalog", "search", "--query", "blender"])
            .output()
            .expect("run meshy-dcc-server catalog search");
        assert!(
            catalog_out.status.success(),
            "meshy-dcc-server catalog search failed: {}",
            String::from_utf8_lossy(&catalog_out.stderr)
        );
        let catalog_stdout = String::from_utf8_lossy(&catalog_out.stdout).to_ascii_lowercase();
        assert!(
            catalog_stdout.contains("blender"),
            "expected blender in meshy-dcc-server catalog output: {catalog_stdout}"
        );
    }

    #[cfg(not(feature = "gateway"))]
    {
        assert!(!version_out.status.success());
        let stderr = String::from_utf8_lossy(&version_out.stderr);
        assert!(
            stderr.contains("FEATURE_DISABLED") && stderr.contains("client-only"),
            "expected structured client-only refusal, got: {stderr}"
        );
    }
}
