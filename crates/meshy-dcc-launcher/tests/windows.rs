#![cfg(windows)]

#[test]
fn link_handler_has_the_product_name() {
    let result = std::process::Command::new("powershell.exe")
        .env("LAUNCHER", env!("CARGO_BIN_EXE_meshy-dcc-launcher"))
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "(Get-Item -LiteralPath $env:LAUNCHER).VersionInfo.FileDescription",
        ])
        .output()
        .unwrap();
    assert!(result.status.success());
    assert_eq!(String::from_utf8_lossy(&result.stdout).trim(), "Meshy DCC");
}
