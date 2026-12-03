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
    std::env::args().skip(1).any(|arg| arg == TRAY_ARG)
}

pub(crate) fn enabled() -> Result<bool, String> {
    let current_user = RegKey::predef(HKEY_CURRENT_USER);
    let run = current_user
        .open_subkey(RUN_KEY)
        .map_err(|error| format!("autostart_open_failed:{error}"))?;
    match run.get_value::<String, _>(VALUE_NAME) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("autostart_read_failed:{error}")),
    }
}

/// 已开启自启时按现在的写法重写一遍：旧版本写的命令行不带 [`TRAY_ARG`]，
/// 程序挪过位置时路径也会过时。读写失败都不影响启动，下次再试。
pub(crate) fn refresh() {
    if enabled() == Ok(true) {
        let _ = set_enabled(true);
    }
}

pub(crate) fn set_enabled(value: bool) -> Result<(), String> {
    let current_user = RegKey::predef(HKEY_CURRENT_USER);
    let (run, _) = current_user
        .create_subkey(RUN_KEY)
        .map_err(|error| format!("autostart_open_failed:{error}"))?;
    if value {
        let executable = std::env::current_exe().map_err(|error| error.to_string())?;
        let command = format!("\"{}\" {TRAY_ARG}", executable.display());
        run.set_value(VALUE_NAME, &command)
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
