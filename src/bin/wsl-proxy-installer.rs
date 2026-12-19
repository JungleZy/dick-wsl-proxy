#[cfg(target_os = "windows")]
fn main() {
    if let Err(error) = wsl_proxyctl::installer::run() {
        eprintln!("{error}");
        std::process::exit(1);
    }
}

#[cfg(not(target_os = "windows"))]
fn main() {
    eprintln!("wsl-proxy-installer.exe 只能在 Windows 上运行");
    std::process::exit(1);
}
