fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        // Windows MSVC defaults the main thread to a 1 MiB stack; match the
        // 8 MiB stack used on macOS and Linux.
        println!("cargo:rustc-link-arg-bins=/STACK:8388608");
    }
}
