//! Build the Linux service with the same Windows Rust distribution as the
//! controller. No WSL, host C cross-compiler or prebuilt guest is required.
use std::{env, path::PathBuf, process::Command};

fn main() {
    for path in [
        "hyperv-guest/src",
        "hyperv-guest/Cargo.toml",
        "hyperv-guest/Cargo.lock",
        "src/controller/hyperv/wire.rs",
        "src/controller/hyperv/file_stream.rs",
    ] {
        println!("cargo:rerun-if-changed={path}");
    }
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let dir = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("guest");
    let target = "x86_64-unknown-linux-musl";
    let status = Command::new(env::var_os("CARGO").unwrap())
        .args([
            "build",
            "--manifest-path",
            "hyperv-guest/Cargo.toml",
            "--locked",
            "--release",
            "--target",
            target,
            "--target-dir",
        ])
        .arg(&dir)
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTFLAGS")
        .env("CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER", "rust-lld")
        .status()
        .expect("start guest build");
    assert!(
        status.success(),
        "Hyper-V guest build failed. Install its standard library with rustup target add x86_64-unknown-linux-musl"
    );
    println!(
        "cargo:rustc-env=HYPERV_GUEST={}",
        dir.join(target).join("release/wpl-hyperv-guest").display()
    );
}
