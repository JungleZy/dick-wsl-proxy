//! 把环境里的一个应用放到 Windows 桌面（决策 52）：建一个快捷方式，用 WSL 自带的
//! `wslg.exe` 以默认用户启动它，和 WSL 给图形应用建的开始菜单项一样，不弹控制台窗口。
//! 启动参数由后台在环境里按桌面文件解析好（和应用窗口里点启动走同一段解析）。
//!
//! 快捷方式由 Windows 自带的 PowerShell 经 `WScript.Shell` 写；要写的值都放在环境变量里
//! 传给它，不拼进脚本，应用名里有引号也不会变成命令。

use std::fs;
use std::os::windows::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

/// 建一个快捷方式要的全部信息。
#[derive(Clone, Debug)]
pub(crate) struct Request {
    /// 发行版名称，`wslg.exe -d` 用。
    pub(crate) distro: String,
    pub(crate) app_name: String,
    /// 桌面文件 ID，给快捷方式图标的文件起名用。
    pub(crate) app_id: String,
    /// 后台解析好的启动参数，第一个是程序。
    pub(crate) argv: Vec<String>,
    /// 应用的图标（`\\wsl.localhost\…` 下的 PNG 或 SVG）；没有时为空。
    pub(crate) icon: Option<PathBuf>,
    /// 发行版自带的图标（安装目录下的 `shortcut.ico`）；没有时为空。
    pub(crate) distro_icon: Option<PathBuf>,
}

/// 建好快捷方式，返回它在桌面上的路径。同名的快捷方式会被覆盖。
pub(crate) fn create(request: &Request) -> Result<PathBuf, String> {
    let wslg = wslg()?;
    let icon = icon_location(request, &wslg);
    let arguments = arguments(&request.distro, &request.argv);
    let name = format!(
        "{} ({}).lnk",
        file_name(&request.app_name),
        file_name(&request.distro)
    );
    let script = "$ErrorActionPreference = 'Stop'; \
        $desktop = [Environment]::GetFolderPath('Desktop'); \
        $path = Join-Path $desktop $env:WPL_SHORTCUT_NAME; \
        $link = (New-Object -ComObject WScript.Shell).CreateShortcut($path); \
        $link.TargetPath = $env:WPL_SHORTCUT_TARGET; \
        $link.Arguments = $env:WPL_SHORTCUT_ARGUMENTS; \
        $link.IconLocation = $env:WPL_SHORTCUT_ICON; \
        $link.Description = $env:WPL_SHORTCUT_DESCRIPTION; \
        $link.Save(); \
        [Console]::Out.Write($path)";
    let output = Command::new(super::update::powershell()?)
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("WPL_SHORTCUT_NAME", &name)
        .env("WPL_SHORTCUT_TARGET", &wslg)
        .env("WPL_SHORTCUT_ARGUMENTS", &arguments)
        .env("WPL_SHORTCUT_ICON", format!("{},0", icon.display()))
        .env(
            "WPL_SHORTCUT_DESCRIPTION",
            format!("在 WSL 环境 {} 里启动 {}", request.distro, request.app_name),
        )
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("启动 PowerShell 失败：{error}"))?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        let detail: String = detail.trim().chars().take(200).collect();
        return Err(format!("写快捷方式失败（{}）：{detail}", output.status));
    }
    let path = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if path.is_empty() {
        return Err("写快捷方式失败：PowerShell 没有返回路径".into());
    }
    Ok(PathBuf::from(path))
}

/// WSL 自带的 `wslg.exe`：商店版 WSL 装在 `Program Files\WSL` 下。
fn wslg() -> Result<PathBuf, String> {
    let roots = ["ProgramW6432", "ProgramFiles"]
        .into_iter()
        .filter_map(|name| std::env::var_os(name).map(PathBuf::from))
        .chain([PathBuf::from(r"C:\Program Files")]);
    for root in roots {
        let path = root.join(r"WSL\wslg.exe");
        if path.is_file() {
            return Ok(path);
        }
    }
    Err("没有找到 wslg.exe：这台机器的 WSL 太旧，请先在「设置 › WSL 平台」里升级 WSL".into())
}

/// 快捷方式的图标：应用自己的 PNG 图标（转成 ICO 存在本机状态目录），没有或用不了时
/// 用发行版自带的图标，再没有就用 `wslg.exe` 的。
fn icon_location(request: &Request, wslg: &Path) -> PathBuf {
    let converted = request.icon.as_deref().and_then(|icon| {
        let bytes = read_small(icon)?;
        let ico = png_to_ico(&bytes)?;
        let directory = wsl_proxyctl::paths::state_dir()
            .ok()?
            .join("shortcut-icons");
        fs::create_dir_all(&directory).ok()?;
        let stem = request
            .app_id
            .strip_suffix(".desktop")
            .unwrap_or(&request.app_id);
        let path = directory.join(format!(
            "{}-{}.ico",
            file_name(&request.distro),
            file_name(stem)
        ));
        fs::write(&path, ico).ok()?;
        Some(path)
    });
    converted
        .or_else(|| request.distro_icon.clone().filter(|path| path.is_file()))
        .unwrap_or_else(|| wslg.to_path_buf())
}

/// 读图标文件；超过 4 MiB 的不读，那不会是图标。
fn read_small(path: &Path) -> Option<Vec<u8>> {
    let size = fs::metadata(path).ok()?.len();
    (size <= 4 * 1024 * 1024)
        .then(|| fs::read(path).ok())
        .flatten()
}

/// PNG 原样包进一个 ICO（Windows Vista 起认这种 ICO）。只收边长不超过 256 的 PNG；
/// SVG 和更大的图返回 `None`，换用别的图标。
pub(crate) fn png_to_ico(png: &[u8]) -> Option<Vec<u8>> {
    const SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
    if png.len() < 24 || &png[..8] != SIGNATURE || &png[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes(png[16..20].try_into().ok()?);
    let height = u32::from_be_bytes(png[20..24].try_into().ok()?);
    if width == 0 || height == 0 || width > 256 || height > 256 {
        return None;
    }
    let size = u32::try_from(png.len()).ok()?;
    let mut ico = Vec::with_capacity(22 + png.len());
    ico.extend_from_slice(&[0, 0, 1, 0, 1, 0]);
    // 256 在目录项里写成 0。
    ico.push((width % 256) as u8);
    ico.push((height % 256) as u8);
    ico.extend_from_slice(&[0, 0, 1, 0, 32, 0]);
    ico.extend_from_slice(&size.to_le_bytes());
    ico.extend_from_slice(&22u32.to_le_bytes());
    ico.extend_from_slice(png);
    Some(ico)
}

/// `wslg.exe` 的参数：`-d 发行版 --cd ~ -- 程序 参数…`，每个都按 Windows 命令行的规则加引号。
pub(crate) fn arguments(distro: &str, argv: &[String]) -> String {
    let mut parts = vec![
        "-d".to_owned(),
        quote(distro),
        "--cd".into(),
        "~".into(),
        "--".into(),
    ];
    parts.extend(argv.iter().map(|arg| quote(arg)));
    parts.join(" ")
}

/// 按 `CommandLineToArgvW` 的规则给一个参数加引号：有空白或引号才加，引号前的反斜杠加倍。
fn quote(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
        return arg.to_owned();
    }
    let mut quoted = String::from("\"");
    let mut backslashes = 0;
    for character in arg.chars() {
        match character {
            '\\' => backslashes += 1,
            '"' => {
                quoted.push_str(&"\\".repeat(backslashes * 2 + 1));
                quoted.push('"');
                backslashes = 0;
            }
            other => {
                quoted.push_str(&"\\".repeat(backslashes));
                quoted.push(other);
                backslashes = 0;
            }
        }
    }
    quoted.push_str(&"\\".repeat(backslashes * 2));
    quoted.push('"');
    quoted
}

/// 文件名里不能有的字符换成下划线。
fn file_name(text: &str) -> String {
    let name: String = text
        .trim()
        .chars()
        .map(|character| {
            if character.is_control() || r#"<>:"/\|?*"#.contains(character) {
                '_'
            } else {
                character
            }
        })
        .collect();
    let name = name.trim_end_matches(['.', ' ']).to_owned();
    if name.is_empty() {
        "应用".into()
    } else {
        name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_are_quoted_the_way_windows_splits_them() {
        let argv = vec![
            "/usr/local/bin/chrome".to_owned(),
            "--profile-directory=Default".to_owned(),
            "a b".to_owned(),
            r#"say "hi""#.to_owned(),
            String::new(),
        ];
        assert_eq!(
            arguments("Ubuntu Dev", &argv),
            r#"-d "Ubuntu Dev" --cd ~ -- /usr/local/bin/chrome --profile-directory=Default "a b" "say \"hi\"" """#
        );
        assert_eq!(quote(r"C:\dir\"), r"C:\dir\");
        assert_eq!(quote(r"C:\my dir\"), r#""C:\my dir\\""#);
    }

    #[test]
    fn a_small_png_is_wrapped_into_an_ico() {
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        png.extend_from_slice(&256u32.to_be_bytes());
        png.extend_from_slice(&48u32.to_be_bytes());
        png.extend_from_slice(b"rest");
        let ico = png_to_ico(&png).unwrap();
        assert_eq!(&ico[..6], &[0, 0, 1, 0, 1, 0]);
        assert_eq!((ico[6], ico[7]), (0, 48));
        assert_eq!(
            u32::from_le_bytes(ico[14..18].try_into().unwrap()),
            png.len() as u32
        );
        assert_eq!(&ico[22..], &png[..]);
        let mut big = png.clone();
        big[16..20].copy_from_slice(&512u32.to_be_bytes());
        assert_eq!(png_to_ico(&big), None);
        assert_eq!(
            png_to_ico(b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>"),
            None
        );
    }

    #[test]
    fn file_names_drop_what_windows_refuses() {
        assert_eq!(file_name("A/B: C?"), "A_B_ C_");
        assert_eq!(file_name("  "), "应用");
        assert_eq!(file_name("Name."), "Name");
    }
}
