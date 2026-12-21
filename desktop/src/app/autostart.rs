//! Current-user startup registration for the desktop console.

use std::io;

use winreg::RegKey;
use winreg::enums::HKEY_CURRENT_USER;

const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const VALUE_NAME: &str = "WSLProxyLab";
/// 开机自启时带的参数：只显示托盘图标和状态岛，不弹主窗口（决策 49）。
pub(crate) const TRAY_ARG: &str = "--tray";

/// 这次是不是开机自启拉起的。
pub(crate) fn started_to_tray() -> bool {
    std::env::args_os().skip(1).any(|arg| arg == TRAY_ARG)
}

fn registration() -> Result<Option<String>, String> {
    let current_user = RegKey::predef(HKEY_CURRENT_USER);
    let run = match current_user.open_subkey(RUN_KEY) {
        Ok(run) => run,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("autostart_open_failed:{error}")),
    };
    match run.get_value::<String, _>(VALUE_NAME) {
        Ok(command) => Ok(Some(command)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("autostart_read_failed:{error}")),
    }
}

fn command(executable: &std::path::Path) -> String {
    format!("\"{}\" {TRAY_ARG}", executable.display())
}

fn launcher() -> Result<std::path::PathBuf, String> {
    let dir = wsl_proxyctl::paths::data_dir()?;
    if dir != wsl_proxyctl::paths::program_dir()? {
        return Ok(dir.join("wsl-proxy-desktop.exe"));
    }
    std::env::current_exe().map_err(|error| error.to_string())
}

pub(crate) fn enabled() -> Result<bool, String> {
    let executable = launcher()?;
    Ok(registration()?.is_some_and(|s| s.eq_ignore_ascii_case(&command(&executable))))
}

// Recognise only the two forms written by this app. Opening another intact
// copy (e.g. a test build) must not silently redirect future login launches.
fn needs_refresh(
    saved: &str,
    current: &std::path::Path,
    exists: impl Fn(&std::path::Path) -> bool,
) -> bool {
    if saved.eq_ignore_ascii_case(&command(current)) {
        return false;
    }
    let image = saved.strip_suffix(" --tray").unwrap_or(saved);
    let Some(path) = image.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
        return false;
    };
    let path = std::path::Path::new(path);
    path.is_absolute()
        && path
            .file_name()
            .is_some_and(|s| s.eq_ignore_ascii_case("wsl-proxy-desktop.exe"))
        && (path == current || !exists(path))
}

pub(crate) fn refresh() {
    if let Ok(Some(saved)) = registration()
        && let Ok(current) = launcher()
        && needs_refresh(&saved, &current, |p| p.try_exists().unwrap_or(true))
    {
        let _ = set_enabled(true);
    }
}

pub(crate) fn set_enabled(value: bool) -> Result<(), String> {
    let current_user = RegKey::predef(HKEY_CURRENT_USER);
    let (run, _) = current_user
        .create_subkey(RUN_KEY)
        .map_err(|error| format!("autostart_open_failed:{error}"))?;
    if value {
        let executable = launcher()?;
        run.set_value(VALUE_NAME, &command(&executable))
            .map_err(|error| format!("autostart_write_failed:{error}"))?;
    } else {
        match run.delete_value(VALUE_NAME) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("autostart_remove_failed:{error}")),
        }
    }
    Ok(())
}

#[test]
fn startup_repairs_a_move_without_stealing_another_installation() {
    let here = std::path::Path::new(r"D:\Desktop App\wsl-proxy-desktop.exe");
    let old = std::path::Path::new(r"D:\Older\wsl-proxy-desktop.exe");
    assert_eq!(
        command(here),
        r#""D:\Desktop App\wsl-proxy-desktop.exe" --tray"#
    );
    assert!(!needs_refresh(&command(here), here, |_| true));
    assert!(needs_refresh(
        &format!("\"{}\"", here.display()),
        here,
        |_| true
    ));
    assert!(!needs_refresh(&command(old), here, |_| true));
    assert!(needs_refresh(&command(old), here, |_| false));
    assert!(!needs_refresh("", here, |_| false));
    assert!(!needs_refresh(r#""D:\custom.exe" --tray"#, here, |_| false));
    assert!(!needs_refresh(
        r#""D:\wsl-proxy-desktop.exe" --attach-wsl "D:\wsl-proxyctl.exe""#,
        here,
        |_| false
    ));
}
