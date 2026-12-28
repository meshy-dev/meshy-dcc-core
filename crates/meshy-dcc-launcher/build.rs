// The Windows URL association gets the executable's friendly name from
// FileDescription. Keep the launcher filename stable for existing shortcuts.
use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=launcher.rc");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let source = out.join("launcher.rc");
    let version = format!(
        "{},{},{},0",
        env!("CARGO_PKG_VERSION_MAJOR"),
        env!("CARGO_PKG_VERSION_MINOR"),
        env!("CARGO_PKG_VERSION_PATCH")
    );
    fs::write(
        &source,
        include_str!("launcher.rc")
            .replace("@NUMERIC@", &version)
            .replace("@VERSION@", env!("CARGO_PKG_VERSION")),
    )
    .unwrap();
    let resource = out.join("launcher.res");
    let status = if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        let rc = find_msvc_tools::find_windows_sdk(&env::var("CARGO_CFG_TARGET_ARCH").unwrap())
            .and_then(|sdk| {
                sdk.path()
                    .map(|dir| dir.join("rc.exe"))
                    .find(|p| p.is_file())
            })
            .unwrap_or_else(|| "rc.exe".into());
        Command::new(rc)
            .args(["/nologo", "/fo"])
            .arg(&resource)
            .arg(source)
            .status()
    } else {
        Command::new("windres")
            .args(["-O", "coff"])
            .arg(source)
            .arg(&resource)
            .status()
    };
    assert!(status.expect("Windows resource compiler").success());
    println!(
        "cargo:rustc-link-arg-bin=meshy-dcc-launcher={}",
        resource.display()
    );
}
