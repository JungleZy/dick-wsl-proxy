//! Native Windows installer used by release packages and the desktop updater.
//!
//! The installer deliberately has no script interpreter dependency.  Package identity,
//! ownership, reparse-point policy, manifest hashes, controller quiescence and the
//! restartable transaction journal are checked before any installed file is moved.

#![allow(clippy::too_many_arguments)]

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString, c_void};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::FromRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, LocalFree,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW, SDDL_REVISION_1,
    SE_FILE_OBJECT,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACL, AclSizeInformation, DACL_SECURITY_INFORMATION, GetAce,
    GetAclInformation, GetSecurityDescriptorControl, GetTokenInformation, INHERIT_ONLY_ACE,
    IsValidSid, OWNER_SECURITY_INFORMATION, PSID, SE_DACL_PROTECTED, SECURITY_ATTRIBUTES,
    TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    CREATE_NEW, CreateDirectoryW, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_SHARE_READ, GetFileAttributesW, GetFullPathNameW,
};
use windows_sys::Win32::System::SystemServices::ACCESS_ALLOWED_ACE_TYPE;
use windows_sys::Win32::System::Threading::{
    CREATE_BREAKAWAY_FROM_JOB, CREATE_NO_WINDOW, GetCurrentProcess, OpenProcessToken,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONWARNING, MB_OK, MessageBoxW};
use windows_sys::core::PWSTR;
use zip::ZipArchive;

pub mod components;
mod desktop_process;
mod environments;
pub use environments::{check_environment_archive, check_environments, check_upgrade_archive};
mod portable;
use desktop_process::assert_gui_closed;
pub use desktop_process::current_process_creation_time;
pub use portable::check_upgrade_target;

const PRODUCT: &str = "wsl-proxy";
const MARKER_NAME: &str = ".wsl-proxy-install.json";
const TARGET: &str = "x86_64-pc-windows-msvc";
const ROOT_NAMES: &[&str] = &[
    "wsl-proxyctl.exe",
    "wsl-proxy-desktop.exe",
    "wsl-proxy-installer.exe",
    "USAGE.txt",
    "BUILD-RECORD.json",
    "Cargo.lock",
    "THIRD-PARTY-NOTICES.json",
];
const OPTIONAL_ROOT_NAMES: &[&str] = &["LICENSE"];
const HELPER_TIMEOUT: Duration = Duration::from_secs(15);
const GUI_TIMEOUT: Duration = Duration::from_secs(120);
const FILE_WRITE_MASK: u32 = 0xD0156;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ManifestFile {
    path: String,
    sha256: String,
    size: u64,
}

#[derive(Debug, Clone)]
struct Package {
    root: PathBuf,
    version: String,
    digest: String,
    files: HashMap<String, ManifestFile>,
    directories: HashSet<String>,
    legacy: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Marker {
    schema_version: u32,
    product: String,
    install_dir: String,
    owner_sid: String,
    installation_id: String,
    manifest_sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Transaction {
    schema_version: u32,
    product: String,
    owner_sid: String,
    id: String,
    install_dir: String,
    stage_dir: String,
    backup_dir: String,
    operation: String,
    old_digest: Option<String>,
    new_digest: Option<String>,
    old_files: Vec<ManifestFile>,
    new_files: Vec<ManifestFile>,
}

#[derive(Debug)]
struct InstallInfo {
    package: Package,
    marker: Marker,
}

#[derive(Debug)]
struct Gate {
    process: Child,
    pin: File,
    helper_dir: PathBuf,
    helper_exe: PathBuf,
    digest: String,
    legacy: bool,
}

#[derive(Debug, Clone)]
struct UpgradeArgs {
    zip: PathBuf,
    sha256: String,
    staging: PathBuf,
    install_dir: PathBuf,
    result: PathBuf,
    desktop_pid: u32,
    desktop_created: Option<u64>,
    tray: bool,
    version: String,
    from: String,
}

/// Entry point for `wsl-proxy-installer.exe`.
pub fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("component")
            if args.len() == 7
                && args[1] == "--install-dir"
                && args[3] == "--role"
                && args[5] == "--source" =>
        {
            let result = components::select(Path::new(&args[2]), &args[4], Path::new(&args[6]))?;
            println!("{}", json!({"component":args[4], "build":result}));
            Ok(())
        }
        Some("components") if args.len() == 3 && args[1] == "--install-dir" => {
            let root = normalize_path(Path::new(&args[2]))?;
            println!(
                "{}",
                serde_json::to_string(&components::report(&root)?).map_err(|e| e.to_string())?
            );
            Ok(())
        }
        Some("stage")
            if args.len() == 5 && args[1] == "--from-dir" && args[3] == "--install-dir" =>
        {
            environments::stage(
                &normalize_path(Path::new(&args[2]))?,
                &normalize_path(Path::new(&args[4]))?,
            )
        }
        Some("check") if args.len() == 3 && args[1] == "--install-dir" => {
            environments::report(&normalize_path(Path::new(&args[2]))?)
        }
        Some("install") | Some("uninstall") | Some("recover") => {
            let command = args[0].as_str();
            let options = parse_install_args(&args[1..])?;
            let source = options.source.unwrap_or(
                std::env::current_exe()
                    .map_err(|e| e.to_string())?
                    .parent()
                    .unwrap()
                    .to_path_buf(),
            );
            let output = run_install(
                &source,
                options.install_dir.as_deref(),
                command == "uninstall",
                options.allow_downgrade,
                command == "recover" || options.recover,
            )?;
            print!("{output}");
            Ok(())
        }
        Some("--upgrade-helper") => {
            let upgrade = parse_upgrade_args(&args[1..])?;
            bootstrap_upgrade_helper(upgrade)
        }
        Some("--upgrade-worker") => {
            let upgrade = parse_upgrade_args(&args[1..])?;
            upgrade_worker(upgrade)
        }
        _ => Err(usage()),
    }
}

#[derive(Default)]
struct InstallArgs {
    source: Option<PathBuf>,
    install_dir: Option<PathBuf>,
    allow_downgrade: bool,
    recover: bool,
}

fn parse_install_args(args: &[String]) -> Result<InstallArgs, String> {
    let mut result = InstallArgs::default();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--source" => result.source = Some(next_path(args, &mut index, "--source")?),
            "--install-dir" => {
                result.install_dir = Some(next_path(args, &mut index, "--install-dir")?)
            }
            "--allow-downgrade" => result.allow_downgrade = true,
            "--recover" => result.recover = true,
            unknown => return Err(format!("未知安装器参数：{unknown}\n{}", usage())),
        }
        index += 1;
    }
    Ok(result)
}

fn next_path(args: &[String], index: &mut usize, option: &str) -> Result<PathBuf, String> {
    *index += 1;
    args.get(*index)
        .map(PathBuf::from)
        .ok_or_else(|| format!("{option} 缺少路径参数"))
}

fn parse_upgrade_args(args: &[String]) -> Result<UpgradeArgs, String> {
    let mut values: HashMap<&str, String> = HashMap::new();
    let mut index = 0;
    while index < args.len() {
        let option = args[index].as_str();
        if !option.starts_with("--") {
            return Err(format!("升级助手参数无效：{option}"));
        }
        let key = option.trim_start_matches('-');
        if !matches!(
            key,
            "zip"
                | "sha256"
                | "staging"
                | "install-dir"
                | "result"
                | "desktop-pid"
                | "desktop-created"
                | "tray"
                | "version"
                | "from"
        ) {
            return Err(format!("升级助手参数未知：{option}"));
        }
        index += 1;
        let value = args.get(index).ok_or_else(|| format!("{option} 缺少值"))?;
        values.insert(key, value.clone());
        index += 1;
    }
    let path = |key: &str| {
        values
            .get(key)
            .map(PathBuf::from)
            .ok_or_else(|| format!("--{key} 缺少值"))
    };
    let text = |key: &str| {
        values
            .get(key)
            .cloned()
            .ok_or_else(|| format!("--{key} 缺少值"))
    };
    Ok(UpgradeArgs {
        tray: match values.get("tray").map(String::as_str) {
            Some("1") => true,
            None | Some("0") => false,
            _ => return Err("--tray 无效".into()),
        },
        zip: path("zip")?,
        sha256: text("sha256")?,
        staging: path("staging")?,
        // Match the desktop image using the same absolute Win32 path as the
        // install transaction, including when the helper changes directory.
        install_dir: normalize_path(&path("install-dir")?)?,
        result: path("result")?,
        desktop_pid: text("desktop-pid")?
            .parse()
            .ok()
            .filter(|pid| *pid != 0)
            .ok_or("--desktop-pid 无效")?,
        desktop_created: values
            .get("desktop-created")
            .map(|stamp| stamp.parse().map_err(|_| "--desktop-created 无效"))
            .transpose()?,
        version: text("version")?,
        from: text("from")?,
    })
}

fn usage() -> String {
    "用法：\n  wsl-proxy-installer.exe components --install-dir dir\n  wsl-proxy-installer.exe component --install-dir dir --role desktop|hyperv|hyperv-idle|wsl --source unpacked-dir\n  wsl-proxy-installer.exe stage --from-dir dir --install-dir new-dir\n  wsl-proxy-installer.exe check --install-dir dir\n  wsl-proxy-installer.exe install [--source dir] [--install-dir dir] [--allow-downgrade] [--recover]\n  wsl-proxy-installer.exe uninstall [--source dir] [--install-dir dir] [--recover]\n  wsl-proxy-installer.exe recover [--source dir] [--install-dir dir]\n".into()
}

fn sha256_file(path: &Path) -> Result<String, String> {
    assert_no_reparse(path)?;
    let mut file = File::open(path).map_err(|e| format!("读取 {} 失败：{e}", path.display()))?;
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 128 * 1024];
    loop {
        let count = file.read(&mut buffer).map_err(|e| e.to_string())?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    Ok(format!("{:x}", hash.finalize()))
}

fn write_new_json<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let bytes = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    let mut file = security::create_private_file(path)?;
    file.write_all(&bytes).map_err(|e| e.to_string())?;
    file.flush().map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())
}

fn read_json(path: &Path) -> Result<Value, String> {
    assert_no_reparse(path)?;
    let metadata = fs::metadata(path).map_err(|e| e.to_string())?;
    if !metadata.is_file() || metadata.len() > 4 * 1024 * 1024 {
        return Err(format!("JSON 文件无效或过大：{}", path.display()));
    }
    let bytes = fs::read(path).map_err(|e| e.to_string())?;
    let text = if bytes.starts_with(&[0xff, 0xfe]) {
        let (chunks, _) = bytes[2..].as_chunks::<2>();
        let units: Vec<u16> = chunks.iter().map(|b| u16::from_le_bytes(*b)).collect();
        String::from_utf16(&units).map_err(|e| e.to_string())?
    } else {
        String::from_utf8(bytes).map_err(|e| e.to_string())?
    };
    serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|e| e.to_string())
}

fn exact_fields(value: &Value, fields: &[&str]) -> Result<(), String> {
    let object = value.as_object().ok_or("元数据不是 JSON 对象")?;
    let mut actual: Vec<&str> = object.keys().map(String::as_str).collect();
    actual.sort_unstable();
    let mut expected = fields.to_vec();
    expected.sort_unstable();
    if actual != expected {
        return Err("元数据字段不符合固定格式，拒绝猜测归属".into());
    }
    Ok(())
}

fn parse_version(value: &str) -> Result<(u64, u64, u64), String> {
    let parts: Vec<_> = value.split('.').collect();
    if parts.len() != 3
        || parts.iter().any(|part| {
            part.is_empty()
                || (part.len() > 1 && part.starts_with('0'))
                || !part.bytes().all(|b| b.is_ascii_digit())
        })
    {
        return Err(format!("只支持数字 major.minor.patch 版本：{value}"));
    }
    Ok((
        parts[0].parse().map_err(|_| "版本号过大".to_owned())?,
        parts[1].parse().map_err(|_| "版本号过大".to_owned())?,
        parts[2].parse().map_err(|_| "版本号过大".to_owned())?,
    ))
}

fn compare_version(left: &str, right: &str) -> Result<std::cmp::Ordering, String> {
    Ok(parse_version(left)?.cmp(&parse_version(right)?))
}

fn normalize_path(path: &Path) -> Result<PathBuf, String> {
    let text = path.to_str().ok_or("路径不是有效的 Windows 文本")?;
    if text.trim().is_empty()
        || text.starts_with("\\\\")
        || text
            .chars()
            .any(|c| c.is_control() || "\"*?<>|".contains(c))
    {
        return Err("只允许本机绝对目录，不允许 UNC、设备或通配符路径".into());
    }
    let wide: Vec<u16> = OsStr::new(text).encode_wide().chain([0]).collect();
    let mut buffer = vec![0u16; 512];
    loop {
        let length = unsafe {
            GetFullPathNameW(
                wide.as_ptr(),
                buffer.len() as u32,
                buffer.as_mut_ptr(),
                std::ptr::null_mut(),
            )
        };
        if length == 0 {
            return Err(format!(
                "路径规范化失败：{}",
                std::io::Error::last_os_error()
            ));
        }
        if length as usize >= buffer.len() {
            if length as usize > 32_768 {
                return Err("路径过长".into());
            }
            buffer.resize(length as usize + 1, 0);
            continue;
        }
        let full = OsString::from_wide(&buffer[..length as usize]);
        let full = PathBuf::from(full);
        let text = full.to_string_lossy();
        if !text.as_bytes().get(1).is_some_and(|b| *b == b':') || text.len() <= 3 {
            return Err("只允许盘符下的本机路径".into());
        }
        return Ok(PathBuf::from(text.trim_end_matches(['\\', '/'])));
    }
}

pub(crate) fn assert_no_reparse(path: &Path) -> Result<(), String> {
    let full = normalize_path(path)?;
    let text = full.to_string_lossy();
    let root = &text[..3];
    let mut cursor = PathBuf::from(root);
    for component in text[3..].split(['\\', '/']).filter(|part| !part.is_empty()) {
        if component.ends_with(['.', ' ']) || is_reserved_component(component) {
            return Err(format!("不安全的 Windows 路径组件：{component}"));
        }
        cursor.push(component);
        let wide: Vec<u16> = cursor.as_os_str().encode_wide().chain([0]).collect();
        let attributes = unsafe { GetFileAttributesW(wide.as_ptr()) };
        if attributes == u32::MAX {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(2) || error.raw_os_error() == Some(3) {
                continue;
            }
            return Err(format!("检查路径失败 {}：{error}", cursor.display()));
        }
        if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(format!("不允许重解析点：{}", cursor.display()));
        }
    }
    Ok(())
}

fn is_reserved_component(component: &str) -> bool {
    let stem = component.split('.').next().unwrap_or(component);
    matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn is_data_name(name: &str) -> bool {
    if matches!(
        name,
        "desktop.sqlite"
            | crate::deployment::HANDOFF
            | crate::deployment::HANDOFF_TEMP
            | crate::deployment::NEXT
    ) {
        return true;
    }
    if let Some(suffix) = name.strip_prefix("desktop.sqlite-") {
        return matches!(suffix, "wal" | "shm" | "journal" | "migrating");
    }
    if let Some(rest) = name.strip_prefix("environment-progress-") {
        return rest.len() >= 6
            && rest.len() <= 262
            && (rest.ends_with(".json") || rest.ends_with(".tmp"));
    }
    if let Some(rest) = name
        .strip_prefix("diagnostics-")
        .and_then(|x| x.strip_suffix(".json"))
    {
        return (1..=24).contains(&rest.len()) && rest.bytes().all(|b| b.is_ascii_digit());
    }
    if let Some(rest) = name
        .strip_prefix("io-")
        .and_then(|x| x.strip_suffix(".tmp"))
    {
        let mut parts = rest.split('-');
        let a = parts.next().unwrap_or_default();
        let b = parts.next().unwrap_or_default();
        return parts.next().is_none()
            && (1..=10).contains(&a.len())
            && (1..=20).contains(&b.len())
            && a.bytes().all(|x| x.is_ascii_digit())
            && b.bytes().all(|x| x.is_ascii_digit());
    }
    false
}

fn is_allowed_root(name: &str) -> bool {
    ROOT_NAMES.contains(&name) || OPTIONAL_ROOT_NAMES.contains(&name)
}

fn relative_allowed(name: &str) -> bool {
    if is_allowed_root(name) {
        return true;
    }
    let Some(rest) = name.strip_prefix("licenses/") else {
        return false;
    };
    let mut parts = rest.split('/');
    let Some(directory) = parts.next() else {
        return false;
    };
    let Some(file) = parts.next() else {
        return false;
    };
    parts.next().is_none()
        && directory.len() >= 3
        && directory.contains('-')
        && directory
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.+-".contains(&b))
        && !file.is_empty()
        && file
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        && !name.contains("..")
}

mod security {
    use super::*;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;

    #[derive(Clone)]
    pub(super) struct Identity {
        pub(super) sid: String,
        pub(super) elevated: bool,
    }

    pub(super) fn identity() -> Result<Identity, String> {
        let mut token: HANDLE = std::ptr::null_mut();
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(format!(
                "读取当前用户令牌失败：{}",
                std::io::Error::last_os_error()
            ));
        }
        let result = (|| unsafe {
            let mut needed = 0u32;
            let _ = GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
            if needed == 0 || needed > 1 << 20 {
                return Err("当前用户令牌大小无效".to_owned());
            }
            let mut buffer = vec![0u8; needed as usize];
            if GetTokenInformation(
                token,
                TokenUser,
                buffer.as_mut_ptr().cast(),
                needed,
                &mut needed,
            ) == 0
            {
                return Err(format!(
                    "读取当前用户 SID 失败：{}",
                    std::io::Error::last_os_error()
                ));
            }
            let user = &*(buffer.as_ptr().cast::<TOKEN_USER>());
            if user.User.Sid.is_null() || IsValidSid(user.User.Sid) == 0 {
                return Err("当前用户 SID 无效".into());
            }
            use windows_sys::Win32::Security::{TOKEN_ELEVATION, TokenElevation};
            let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
            if GetTokenInformation(
                token,
                TokenElevation,
                (&mut elevation as *mut TOKEN_ELEVATION).cast(),
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &mut needed,
            ) == 0
            {
                return Err("无法确认当前进程的权限级别".into());
            }
            Ok(Identity {
                sid: sid_string(user.User.Sid)?,
                elevated: elevation.TokenIsElevated != 0,
            })
        })();
        unsafe { CloseHandle(token) };
        result
    }

    fn sid_string(sid: PSID) -> Result<String, String> {
        let mut output: PWSTR = std::ptr::null_mut();
        if unsafe { ConvertSidToStringSidW(sid, &mut output) } == 0 || output.is_null() {
            return Err(format!(
                "转换 SID 失败：{}",
                std::io::Error::last_os_error()
            ));
        }
        let result = unsafe {
            let mut length = 0;
            while *output.add(length) != 0 {
                length += 1;
            }
            String::from_utf16_lossy(std::slice::from_raw_parts(output, length))
        };
        unsafe { LocalFree(output.cast()) };
        Ok(result)
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Ownership {
        Portable,
        Trusted,
        CreatedPrivate,
    }

    pub(super) fn assert_owned(path: &Path) -> Result<(), String> {
        check_owner(path, Ownership::Trusted)
    }

    // A portable copy can inherit a shared drive's ACL. Only check ownership
    // here. Installer-managed paths and transaction storage still need a
    // private DACL, as does any operation running with an elevated token.
    pub(super) fn assert_portable_owner(path: &Path) -> Result<(), String> {
        check_owner(path, Ownership::Portable)
    }

    fn check_owner(path: &Path, ownership: Ownership) -> Result<(), String> {
        super::assert_no_reparse(path)?;
        let identity = identity()?;
        let path_wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut owner: PSID = std::ptr::null_mut();
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let mut descriptor = std::ptr::null_mut();
        let result = unsafe {
            GetNamedSecurityInfoW(
                path_wide.as_ptr(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                std::ptr::null_mut(),
                &mut dacl,
                std::ptr::null_mut(),
                &mut descriptor,
            )
        };
        if result != 0 || descriptor.is_null() {
            return Err(format!(
                "读取路径权限失败 {}（错误码 {result}）",
                path.display()
            ));
        }
        let check = (|| unsafe {
            if owner.is_null() || IsValidSid(owner) == 0 {
                return Err(format!("路径没有有效所有者：{}", path.display()));
            }
            let owner_sid = sid_string(owner)?;
            let trusted = [identity.sid.as_str(), "S-1-5-18", "S-1-5-32-544"];
            if !trusted.contains(&owner_sid.as_str()) {
                return Err(format!("路径所有者不受信任：{}", path.display()));
            }
            if dacl.is_null() {
                return Err(format!("路径没有明确 DACL：{}", path.display()));
            }
            if ownership == Ownership::CreatedPrivate {
                let (mut flags, mut revision) = (0, 0);
                if owner_sid != identity.sid
                    || GetSecurityDescriptorControl(descriptor, &mut flags, &mut revision) == 0
                    || flags & SE_DACL_PROTECTED == 0
                {
                    return Err(format!("无法确认新建路径的私有权限：{}", path.display()));
                }
            }
            if ownership == Ownership::Portable && !identity.elevated {
                return Ok(());
            }
            let mut information =
                std::mem::zeroed::<windows_sys::Win32::Security::ACL_SIZE_INFORMATION>();
            let information_ptr: *mut c_void = (&mut information
                as *mut windows_sys::Win32::Security::ACL_SIZE_INFORMATION)
                .cast();
            if GetAclInformation(
                dacl,
                information_ptr,
                std::mem::size_of_val(&information) as u32,
                AclSizeInformation,
            ) == 0
            {
                return Err(format!(
                    "读取路径 DACL 失败：{}",
                    std::io::Error::last_os_error()
                ));
            }
            for index in 0..information.AceCount {
                let mut ace: *mut c_void = std::ptr::null_mut();
                if GetAce(dacl, index, &mut ace) == 0 || ace.is_null() {
                    return Err("读取路径 ACE 失败".into());
                }
                let header = &*(ace.cast::<windows_sys::Win32::Security::ACE_HEADER>());
                if header.AceType != ACCESS_ALLOWED_ACE_TYPE as u8
                    || u32::from(header.AceFlags) & INHERIT_ONLY_ACE != 0
                {
                    continue;
                }
                let allowed = &*(ace.cast::<ACCESS_ALLOWED_ACE>());
                if allowed.Mask & FILE_WRITE_MASK == 0 {
                    continue;
                }
                let sid = sid_string((&allowed.SidStart as *const u32).cast_mut().cast())?;
                // OWNER RIGHTS names the owner checked above, not a user group.
                if sid != "S-1-3-4" && !trusted.contains(&sid.as_str()) {
                    return Err(format!("路径允许不受信任身份写入：{}", path.display()));
                }
            }
            Ok(())
        })();
        unsafe { LocalFree(descriptor.cast()) };
        check
    }

    // No post-creation owner changes. On a volume granting Modify, even
    // the creator of a directory can lack WRITE_OWNER. Supply the owner and
    // protected DACL at creation so no shared, writable scratch space exists.
    struct PrivateDescriptor(*mut c_void);

    impl Drop for PrivateDescriptor {
        fn drop(&mut self) {
            // SAFETY: the descriptor was allocated by the SDDL converter.
            unsafe { LocalFree(self.0) };
        }
    }

    impl PrivateDescriptor {
        fn new(directory: bool) -> Result<Self, String> {
            let sid = identity()?.sid;
            let flags = if directory { "OICI" } else { "" };
            let sddl =
                format!("O:{sid}D:P(A;{flags};FA;;;{sid})(A;{flags};FA;;;SY)(A;{flags};FA;;;BA)");
            let wide: Vec<u16> = sddl.encode_utf16().chain([0]).collect();
            let mut descriptor = std::ptr::null_mut();
            // SAFETY: the SID is produced by Windows, the input is NUL
            // terminated, and the output pointer lives until the call returns.
            if unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    wide.as_ptr(),
                    SDDL_REVISION_1,
                    &mut descriptor,
                    std::ptr::null_mut(),
                )
            } == 0
            {
                return Err(format!(
                    "创建私有安全描述符失败：{}",
                    std::io::Error::last_os_error()
                ));
            }
            Ok(Self(descriptor))
        }

        fn attributes(&self) -> SECURITY_ATTRIBUTES {
            SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: self.0,
                bInheritHandle: 0,
            }
        }
    }

    pub(super) fn create_private_directory(path: &Path) -> Result<(), String> {
        assert_no_reparse(path)?;
        let sd = PrivateDescriptor::new(true)?;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: the descriptor and path remain live for CreateDirectoryW.
        if unsafe { CreateDirectoryW(wide.as_ptr(), &sd.attributes()) } == 0 {
            return Err(format!(
                "创建私有目录 {} 失败：{}",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }
        if let Err(error) = check_owner(path, Ownership::CreatedPrivate) {
            // Never recurse into an unverified directory.
            let _ = fs::remove_dir(path);
            return Err(error);
        }
        Ok(())
    }

    pub(super) fn create_private_file(path: &Path) -> Result<File, String> {
        assert_no_reparse(path)?;
        let sd = PrivateDescriptor::new(false)?;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: arguments stay live for the call. CREATE_NEW never opens
        // an existing file. File assumes sole ownership of the returned handle.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_WRITE,
                0,
                &sd.attributes(),
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(format!(
                "创建私有文件 {} 失败：{}",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: CreateFileW succeeded and no other File owns this handle.
        let file = unsafe { File::from_raw_handle(handle) };
        if let Err(error) = check_owner(path, Ownership::CreatedPrivate) {
            drop(file);
            let _ = fs::remove_file(path);
            return Err(error);
        }
        Ok(file)
    }
}

pub fn create_machine_directory(path: &Path) -> Result<(), String> {
    security::create_private_directory(path)
}

fn new_private_directory(path: &Path) -> Result<(), String> {
    let parent = path.parent().ok_or("暂存目录没有父目录")?;
    security::assert_owned(parent)?;
    security::create_private_directory(path)
}

fn copy_program_file(source: &Path, destination: &Path) -> Result<(), String> {
    let mut input =
        File::open(source).map_err(|e| format!("读取 {} 失败：{e}", source.display()))?;
    let mut output = security::create_private_file(destination)?;
    std::io::copy(&mut input, &mut output)
        .map_err(|e| format!("复制 {} 失败：{e}", source.display()))?;
    Ok(())
}

fn data_only(path: &Path) -> Result<bool, String> {
    for entry in fs::read_dir(path).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let metadata = fs::symlink_metadata(entry.path()).map_err(|e| e.to_string())?;
        assert_no_reparse(&entry.path())?;
        if metadata.file_type().is_symlink()
            || metadata.is_dir()
            || !is_data_name(&entry.file_name().to_string_lossy())
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn package_file_names(manifest: &Value) -> Result<Vec<ManifestFile>, String> {
    let files = manifest["files"]
        .as_array()
        .ok_or("manifest.files 不是数组")?;
    let mut result = Vec::with_capacity(files.len());
    let mut seen = HashSet::new();
    for value in files {
        exact_fields(value, &["path", "sha256", "size"])?;
        let entry: ManifestFile =
            serde_json::from_value(value.clone()).map_err(|e| e.to_string())?;
        if !relative_allowed(&entry.path)
            || !seen.insert(entry.path.to_ascii_lowercase())
            || !entry.sha256.as_bytes().iter().all(u8::is_ascii_hexdigit)
            || entry.sha256.len() != 64
        {
            return Err("manifest.files 含有无效或重复记录".into());
        }
        result.push(entry);
    }
    Ok(result)
}

fn collect_directories(files: &[ManifestFile]) -> HashSet<String> {
    let mut result = HashSet::new();
    for file in files {
        let mut path = Path::new(&file.path).parent();
        while let Some(directory) = path {
            let text = directory.to_string_lossy().replace('\\', "/");
            if text.is_empty() || text == "." {
                break;
            }
            result.insert(text);
            path = directory.parent();
        }
    }
    result
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Layout {
    Source,
    Installed,
    Portable,
    // The only extra entry allowed during the locked file switch.
    Switching,
}

fn get_package(root: &Path, layout: Layout) -> Result<Package, String> {
    verify_package(root, layout, None)
}

/// A portable transaction moves whole root entries. During recovery the
/// payload can be split across two directories, never two copies of an entry.
fn verify_package(root: &Path, layout: Layout, other: Option<&Path>) -> Result<Package, String> {
    assert_no_reparse(root)?;
    if !root.is_dir() {
        return Err(format!("包目录不存在：{}", root.display()));
    }
    let select = |name: &str| -> Result<PathBuf, String> {
        let Some(other) = other else {
            return Ok(root.to_path_buf());
        };
        let top = name.split('/').next().unwrap();
        let exists = |dir: &Path| dir.join(top).try_exists().map_err(|e| e.to_string());
        match (exists(root)?, exists(other)?) {
            (true, false) => Ok(root.to_path_buf()),
            (false, true) => Ok(other.to_path_buf()),
            _ => Err(format!("升级事务条目缺失或重复：{top}")),
        }
    };
    let manifest_path = select("release.json")?.join("release.json");
    let manifest = read_json(&manifest_path)?;
    exact_fields(
        &manifest,
        &[
            "schema_version",
            "product",
            "version",
            "target",
            "architecture",
            "kind",
            "files",
            "payload",
            "verification",
            "licenses",
        ],
    )?;
    let schema = manifest["schema_version"].as_u64();
    let product = manifest["product"].as_str();
    let target = manifest["target"].as_str();
    let architecture = manifest["architecture"].as_str();
    if schema != Some(1)
        || product != Some(PRODUCT)
        || target != Some(TARGET)
        || architecture != Some("x64")
    {
        return Err("release manifest 的产品或平台不受支持".into());
    }
    let version = manifest["version"]
        .as_str()
        .ok_or("release manifest 缺少版本")?
        .to_owned();
    parse_version(&version)?;
    let kind = manifest["kind"]
        .as_str()
        .ok_or("release manifest 缺少类型")?;
    if kind == "qa-vintage-not-published" {
        if version != "0.1.0" {
            return Err("QA vintage 只允许 0.1.0".into());
        }
    } else if kind == "release-candidate" {
        if compare_version(&version, "0.1.0")? != std::cmp::Ordering::Greater {
            return Err("发布候选包版本必须高于 0.1.0".into());
        }
    } else {
        return Err("不支持的包类型".into());
    }
    exact_fields(&manifest["payload"], &["backend", "desktop", "installer"])?;
    if manifest["payload"]["backend"] != "wsl-proxyctl.exe"
        || manifest["payload"]["desktop"] != "wsl-proxy-desktop.exe"
        || manifest["payload"]["installer"] != "wsl-proxy-installer.exe"
    {
        return Err("manifest 必须命名固定的同目录三个 EXE".into());
    }
    let files = package_file_names(&manifest)?;
    for required in ROOT_NAMES {
        if !files.iter().any(|entry| entry.path == *required) {
            return Err(format!("包缺少必要文件：{required}"));
        }
    }
    let mut file_map = HashMap::new();
    for entry in &files {
        let path = select(&entry.path)?.join(entry.path.replace('/', "\\"));
        assert_no_reparse(&path)?;
        let metadata = fs::metadata(&path).map_err(|_| format!("包文件不存在：{}", entry.path))?;
        if !metadata.is_file()
            || metadata.len() != entry.size
            || sha256_file(&path)? != entry.sha256.to_ascii_lowercase()
        {
            return Err(format!("包文件缺失或已修改：{}", entry.path));
        }
        file_map.insert(entry.path.clone(), entry.clone());
    }
    walk_package(root, layout, &file_map)?;
    if let Some(other) = other {
        walk_package(other, Layout::Source, &file_map)?;
    }
    Ok(Package {
        root: root.to_path_buf(),
        version,
        digest: sha256_file(&manifest_path)?,
        files: file_map,
        directories: collect_directories(&files),
        legacy: manifest["version"] == "0.1.0",
    })
}

fn walk_package(
    root: &Path,
    layout: Layout,
    files: &HashMap<String, ManifestFile>,
) -> Result<(), String> {
    let mut pending = vec![(root.to_path_buf(), String::new())];
    while let Some((directory, relative)) = pending.pop() {
        for entry in fs::read_dir(&directory).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let metadata = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
            assert_no_reparse(&path)?;
            if metadata.file_type().is_symlink() {
                return Err(format!("包内含重解析点：{}", path.display()));
            }
            let current = if relative.is_empty() {
                name.clone()
            } else {
                format!("{relative}/{name}")
            };
            if relative.is_empty() && is_data_name(&name) && layout != Layout::Source {
                if !metadata.is_file() {
                    return Err(format!("运行时数据不是普通文件：{name}"));
                }
                continue;
            }
            if layout == Layout::Switching && current == portable::WORK && metadata.is_dir() {
                security::assert_owned(&path)?;
                continue;
            }
            if matches!(layout, Layout::Portable | Layout::Switching)
                && relative.is_empty()
                && metadata.is_dir()
                && portable::is_scratch(&name)
            {
                // 0.9.8 could fail before its private DACL was applied. An
                // empty, trusted leftover is inert. Never reuse or delete it.
                if fs::read_dir(&path)
                    .map_err(|e| e.to_string())?
                    .next()
                    .is_none()
                {
                    security::assert_portable_owner(&path)?;
                } else {
                    security::assert_owned(&path)?;
                }
                continue;
            }
            if metadata.is_dir() {
                if !files
                    .keys()
                    .any(|file| file.starts_with(&(current.clone() + "/")))
                {
                    return Err(format!("包内含未授权目录：{current}"));
                }
                if layout == Layout::Installed {
                    security::assert_owned(&path)?;
                }
                pending.push((path, current));
            } else if metadata.is_file() {
                if current == "release.json"
                    || (layout == Layout::Installed && current == MARKER_NAME)
                {
                    continue;
                }
                if !files.contains_key(&current) {
                    return Err(format!("包内含未授权文件：{current}"));
                }
                if layout == Layout::Installed {
                    security::assert_owned(&path)?;
                }
            } else {
                return Err(format!("包内含未知文件类型：{current}"));
            }
        }
    }
    Ok(())
}

fn get_install(path: &Path, logical_path: &Path) -> Result<InstallInfo, String> {
    security::assert_owned(path)?;
    let marker_path = path.join(MARKER_NAME);
    let marker_value = read_json(&marker_path)?;
    exact_fields(
        &marker_value,
        &[
            "schema_version",
            "product",
            "install_dir",
            "owner_sid",
            "installation_id",
            "manifest_sha256",
        ],
    )?;
    let marker: Marker = serde_json::from_value(marker_value).map_err(|e| e.to_string())?;
    let identity = security::identity()?;
    if marker.schema_version != 1
        || marker.product != PRODUCT
        || marker.owner_sid != identity.sid
        || !same_path(Path::new(&marker.install_dir), logical_path)
        || uuid::Uuid::parse_str(&marker.installation_id).is_err()
    {
        return Err(format!("安装归属记录不匹配：{}", path.display()));
    }
    security::assert_owned(&marker_path)?;
    let package = get_package(path, Layout::Installed)?;
    if marker.manifest_sha256 != package.digest {
        return Err("已安装 manifest 被修改，请从完整的可信包恢复".into());
    }
    Ok(InstallInfo { package, marker })
}

fn same_path(left: &Path, right: &Path) -> bool {
    left.to_string_lossy()
        .trim_end_matches(['\\', '/'])
        .eq_ignore_ascii_case(right.to_string_lossy().trim_end_matches(['\\', '/']))
}

fn overlaps(left: &Path, right: &Path) -> bool {
    let normalize = |path: &Path| {
        let mut value = path
            .to_string_lossy()
            .replace('/', "\\")
            .to_ascii_lowercase();
        if !value.ends_with('\\') {
            value.push('\\');
        }
        value
    };
    let left = normalize(left);
    let right = normalize(right);
    left.starts_with(&right) || right.starts_with(&left)
}

// Resolve the effective path before checking the installation. The implicit
// Programs directory must have the same gates as an explicit --install-dir.
fn checked_install_target(
    value: Option<&Path>,
    state_dir: impl FnOnce() -> Result<PathBuf, String>,
    package: Option<&Path>,
    has_machines: bool,
) -> Result<PathBuf, String> {
    let target = if let Some(path) = value {
        path.to_path_buf()
    } else {
        let state = state_dir()?;
        state
            .parent()
            .ok_or("无法取得 LocalAppData")?
            .join("Programs/WslProxy")
    };
    let target = normalize_path(&target)?;
    assert_no_reparse(&target)?;
    if crate::deployment::pending(&target)?.is_some() {
        return Err("原 WSL 后台尚未交接，暂不能修改程序。".into());
    }
    if let Some(source) = package
        && (has_machines
            || target
                .join("release.json")
                .try_exists()
                .map_err(|e| e.to_string())?)
    {
        environments::require_support(&read_json(&source.join("release.json"))?)?;
    }
    Ok(target)
}

fn validate_managed_target(target: &Path, default_target: bool) -> Result<(), String> {
    assert_no_reparse(target)?;
    let parent = target.parent().ok_or("安装目录没有父目录")?;
    if !parent.exists() {
        if default_target {
            new_private_directory(parent)?;
        } else {
            return Err("自定义安装目录的父目录必须已经存在".into());
        }
    }
    security::assert_owned(parent)?;
    let leaf = target
        .file_name()
        .and_then(|x| x.to_str())
        .unwrap_or_default();
    if leaf.starts_with(".wsl-proxy-") || target.to_string_lossy().len() > 180 {
        return Err("安装目录名称保留或路径超过 180 个字符".into());
    }
    Ok(())
}

fn assert_separate(source: &Path, target: &Path) -> Result<(), String> {
    if same_path(source, target) || overlaps(source, target) {
        return Err("请从安装目录外的完整解压包运行，源目录和安装目录不能重叠".into());
    }
    Ok(())
}

fn copy_package(
    package: &Package,
    destination: &Path,
    logical_path: &Path,
    id: &str,
) -> Result<(), String> {
    copy_payload(package, destination)?;
    let marker = Marker {
        schema_version: 1,
        product: PRODUCT.into(),
        install_dir: logical_path.to_string_lossy().into_owned(),
        owner_sid: security::identity()?.sid,
        installation_id: id.to_owned(),
        manifest_sha256: package.digest.clone(),
    };
    write_new_json(&destination.join(MARKER_NAME), &marker)?;
    let copied = get_install(destination, logical_path)?;
    if copied.package.digest != package.digest {
        return Err("暂存发布的 manifest 与已验证源不一致".into());
    }
    Ok(())
}

fn copy_payload(package: &Package, destination: &Path) -> Result<(), String> {
    new_private_directory(destination)?;
    fill_payload(package, destination)
}

fn fill_payload(package: &Package, destination: &Path) -> Result<(), String> {
    let mut directories: Vec<_> = package.directories.iter().collect();
    directories.sort_by_key(|path| path.len());
    for directory in directories {
        let path = destination.join(directory.replace('/', "\\"));
        security::create_private_directory(&path)?;
    }
    let mut names: Vec<_> = package.files.keys().cloned().collect();
    names.sort_unstable();
    names.push("release.json".into());
    for name in names {
        let source = package.root.join(name.replace('/', "\\"));
        let destination_path = destination.join(name.replace('/', "\\"));
        copy_program_file(&source, &destination_path)?;
    }
    Ok(())
}

fn move_data(from: &Path, to: &Path, gate: &mut Gate) -> Result<(), String> {
    let mut items = Vec::new();
    for entry in fs::read_dir(from).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        if entry.file_type().map_err(|e| e.to_string())?.is_file()
            && is_data_name(&entry.file_name().to_string_lossy())
        {
            items.push(entry.path());
        }
    }
    if items.is_empty() {
        return Ok(());
    }
    if !to.exists() {
        new_private_directory(to)?;
    }
    security::assert_owned(to)?;
    for item in items {
        security::assert_owned(&item)?;
        let name = item.file_name().ok_or("运行时数据没有文件名")?;
        let destination = to.join(name);
        assert_no_reparse(&destination)?;
        if destination.exists() {
            return Err(format!(
                "运行时数据同时存在于两个目录：{}",
                name.to_string_lossy()
            ));
        }
        gate.assert_live()?;
        fs::rename(&item, destination).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn remove_data_backup(path: &Path, target: &Path, gate: &mut Gate) -> Result<(), String> {
    security::assert_owned(path)?;
    if !data_only(path)? {
        return Err(format!("备份含有非运行时数据，保留它：{}", path.display()));
    }
    move_data(path, target, gate)?;
    gate.assert_live()?;
    fs::remove_dir(path).map_err(|e| e.to_string())
}

fn transaction_path(target: &Path) -> PathBuf {
    PathBuf::from(format!("{}.wsl-proxy-transaction.json", target.display()))
}

fn read_transaction(target: &Path) -> Result<Transaction, String> {
    let path = transaction_path(target);
    security::assert_owned(&path)?;
    let value = read_json(&path)?;
    exact_fields(
        &value,
        &[
            "schema_version",
            "product",
            "owner_sid",
            "id",
            "install_dir",
            "stage_dir",
            "backup_dir",
            "operation",
            "old_digest",
            "new_digest",
            "old_files",
            "new_files",
        ],
    )?;
    let tx: Transaction = serde_json::from_value(value).map_err(|e| e.to_string())?;
    let identity = security::identity()?;
    let id = uuid::Uuid::parse_str(&tx.id).map_err(|_| "事务 ID 无效")?;
    let parent = target.parent().ok_or("事务目标没有父目录")?;
    if tx.schema_version != 1
        || tx.product != PRODUCT
        || tx.owner_sid != identity.sid
        || !same_path(Path::new(&tx.install_dir), target)
        || tx.operation != "install" && tx.operation != "uninstall"
        || tx.stage_dir
            != parent
                .join(format!(".wsl-proxy-stage-{}", id.simple()))
                .to_string_lossy()
        || tx.backup_dir
            != parent
                .join(format!(".wsl-proxy-backup-{}", id.simple()))
                .to_string_lossy()
    {
        return Err("事务归属或路径布局无效，请保留它以便人工检查".into());
    }
    for digest in [&tx.old_digest, &tx.new_digest] {
        if let Some(digest) = digest
            && (digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err("事务 manifest digest 无效".into());
        }
    }
    Ok(tx)
}

fn assert_transaction_install(path: &Path, tx: &Transaction, digest: &str) -> Result<(), String> {
    let install = get_install(path, Path::new(&tx.install_dir))?;
    if install.package.digest != digest || install.marker.installation_id != tx.id {
        return Err(format!("事务目录身份不匹配：{}", path.display()));
    }
    Ok(())
}

fn remove_recorded_install(
    path: &Path,
    tx: &Transaction,
    digest: &str,
    records: &[ManifestFile],
    gate: &mut Gate,
) -> Result<(), String> {
    security::assert_owned(path)?;
    let mut files = HashMap::new();
    for entry in records {
        if !relative_allowed(&entry.path)
            || files.insert(entry.path.clone(), entry.clone()).is_some()
        {
            return Err("事务清理 allowlist 无效".into());
        }
    }
    for required in ROOT_NAMES {
        if !files.contains_key(*required) {
            return Err("事务清理 allowlist 不完整".into());
        }
    }
    let directories = collect_directories(records);
    let mut pending = vec![(path.to_path_buf(), String::new())];
    while let Some((directory, relative)) = pending.pop() {
        for entry in fs::read_dir(&directory).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if relative.is_empty() && is_data_name(&name) {
                continue;
            }
            let current = if relative.is_empty() {
                name.clone()
            } else {
                format!("{relative}/{name}")
            };
            let metadata = fs::symlink_metadata(entry.path()).map_err(|e| e.to_string())?;
            assert_no_reparse(&entry.path())?;
            if metadata.file_type().is_symlink()
                || metadata.is_dir() && !directories.contains(&current)
            {
                return Err(format!("事务含有未授权条目：{current}"));
            }
            security::assert_owned(&entry.path())?;
            if metadata.is_dir() {
                pending.push((entry.path(), current));
            } else if current == "release.json" {
                if sha256_file(&entry.path())? != digest {
                    return Err("记录的 release manifest 已修改".into());
                }
            } else if current == MARKER_NAME {
                let marker: Marker =
                    serde_json::from_value(read_json(&entry.path())?).map_err(|e| e.to_string())?;
                if marker.schema_version != 1
                    || marker.product != PRODUCT
                    || marker.owner_sid != security::identity()?.sid
                    || marker.install_dir != tx.install_dir
                    || marker.installation_id != tx.id
                    || marker.manifest_sha256 != digest
                {
                    return Err("记录的安装 marker 已改变".into());
                }
            } else {
                let record = files
                    .get(&current)
                    .ok_or_else(|| format!("事务含有未授权文件：{current}"))?;
                let metadata = fs::metadata(entry.path()).map_err(|e| e.to_string())?;
                if metadata.len() != record.size || sha256_file(&entry.path())? != record.sha256 {
                    return Err(format!("事务文件已修改：{current}"));
                }
            }
        }
    }
    move_data(path, Path::new(&tx.install_dir), gate)?;
    for name in files.keys() {
        gate.assert_live()?;
        let file = path.join(name.replace('/', "\\"));
        if file.exists() {
            fs::remove_file(file).map_err(|e| e.to_string())?;
        }
    }
    let mut dirs: Vec<_> = directories.into_iter().collect();
    dirs.sort_by_key(|x| std::cmp::Reverse(x.len()));
    for directory in dirs {
        let path = path.join(directory.replace('/', "\\"));
        if path.exists() {
            gate.assert_live()?;
            fs::remove_dir(&path).map_err(|e| e.to_string())?;
        }
    }
    for name in ["release.json", MARKER_NAME] {
        let file = path.join(name);
        if file.exists() {
            gate.assert_live()?;
            fs::remove_file(file).map_err(|e| e.to_string())?;
        }
    }
    fs::remove_dir(path).map_err(|e| e.to_string())
}

fn invoke_control(
    backend: &Path,
    digest: &str,
    arguments: &[&str],
    input: Option<&str>,
) -> Result<(i32, String, String), String> {
    let pin = pin_program(backend, digest)?;
    let mut child = Command::new(backend)
        .args(arguments)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("启动 controller 失败：{e}"))?;
    drop(pin);
    if let Some(input) = input {
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(input.as_bytes())
                .map_err(|e| e.to_string())?;
            stdin.write_all(b"\n").map_err(|e| e.to_string())?;
        }
    } else {
        drop(child.stdin.take());
    }
    wait_for_control(child)
}

fn pin_program(path: &Path, digest: &str) -> Result<File, String> {
    assert_no_reparse(path)?;
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(path)
        .map_err(|e| format!("锁定 {} 失败：{e}", path.display()))?;
    if !sha256_file(path)?.eq_ignore_ascii_case(digest) {
        return Err("程序在执行前发生变化，拒绝启动".into());
    }
    Ok(file)
}

fn wait_for_control(mut child: Child) -> Result<(i32, String, String), String> {
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut stdout = String::new();
                let mut stderr = String::new();
                if let Some(mut pipe) = child.stdout.take() {
                    pipe.read_to_string(&mut stdout)
                        .map_err(|e| e.to_string())?;
                }
                if let Some(mut pipe) = child.stderr.take() {
                    pipe.read_to_string(&mut stderr)
                        .map_err(|e| e.to_string())?;
                }
                return Ok((status.code().unwrap_or(1), stdout, stderr));
            }
            Ok(None) if started.elapsed() >= HELPER_TIMEOUT => {
                return Err("controller 15 秒没有回答，未强制终止它".into());
            }
            Ok(None) => thread::sleep(Duration::from_millis(50)),
            Err(error) => return Err(error.to_string()),
        }
    }
}

fn parse_json_text(text: &str) -> Result<Value, String> {
    serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|e| e.to_string())
}

fn assert_idle(value: &Value, legacy: bool) -> Result<(), String> {
    if value.get("code").is_some() {
        return Err("controller 正在活动、需要恢复或状态未知，请先显式检查或恢复".into());
    }
    if let Some(sessions) = value.get("sessions").and_then(Value::as_array) {
        for session in sessions {
            assert_idle(session, false)?;
        }
        return Ok(());
    }
    if value["phase"] != "idle"
        || !value["active_target"].is_null()
        || value["config_generation"].as_i64() != Some(0)
    {
        return Err("controller 正在活动、需要恢复或状态未知，安装器不会停止 session".into());
    }
    if !legacy
        && (!value
            .get("operation_generation")
            .is_some_and(Value::is_number)
            || value["operation_generation"].as_i64().unwrap_or(-1) < 0)
    {
        return Err("controller 没有经过验证的 operation generation".into());
    }
    Ok(())
}

fn close_idle_broker(installed: Option<&InstallInfo>, source: &Package) -> Result<(), String> {
    let package = installed.map(|x| &x.package).unwrap_or(source);
    let backend = package.root.join("wsl-proxyctl.exe");
    let digest = package.files["wsl-proxyctl.exe"].sha256.clone();
    let (code, text, error) = invoke_control(&backend, &digest, &["status"], None)?;
    if code == 0 {
        assert_idle(&parse_json_text(&text)?, package.legacy)?;
        return Ok(());
    }
    let failure = parse_json_text(&text)?;
    if failure["code"] != "controller_busy" {
        return Err(format!(
            "controller 状态检查失败，没有修改文件：{text} {error}"
        ));
    }
    let (code, text, _) =
        invoke_control(&backend, &digest, &["rpc"], Some(r#"{"command":"status"}"#))?;
    if code != 0 {
        return Err(format!(
            "另一个 controller/session 或外部 portable broker 持有锁，请先确认空闲：{text}"
        ));
    }
    assert_idle(&parse_json_text(&text)?, package.legacy)?;
    let (code, text, _) = invoke_control(
        &backend,
        &digest,
        &["rpc"],
        Some(r#"{"command":"shutdown_daemon"}"#),
    )?;
    if code != 0 || parse_json_text(&text)?["shutdown"] != true {
        return Err("经过认证的空闲 broker 没有确认 shutdown，拒绝安装".into());
    }
    Ok(())
}

impl Gate {
    fn assert_live(&mut self) -> Result<(), String> {
        if self
            .process
            .try_wait()
            .map_err(|e| e.to_string())?
            .is_some()
        {
            return Err("maintenance lock 已丢失，请保留事务文件并用 recover 处理".into());
        }
        Ok(())
    }

    fn stop(mut self) -> Result<(), String> {
        let mut failure = None;
        if self
            .process
            .try_wait()
            .map_err(|e| e.to_string())?
            .is_none()
        {
            if !self.legacy
                && let Some(mut stdin) = self.process.stdin.take()
            {
                let _ = stdin.write_all(b"release\n");
            }
            let started = Instant::now();
            while self
                .process
                .try_wait()
                .map_err(|e| e.to_string())?
                .is_none()
            {
                if started.elapsed() >= Duration::from_secs(5) {
                    failure = Some(format!(
                        "maintenance helper PID {} 未退出，未强制终止",
                        self.process.id()
                    ));
                    break;
                }
                thread::sleep(Duration::from_millis(50));
            }
        }
        if failure.is_none()
            && let Some(status) = self.process.try_wait().map_err(|e| e.to_string())?
            && !status.success()
        {
            failure = Some("maintenance helper 返回错误，请检查 controller 状态".into());
        }
        drop(self.pin);
        if failure.is_none() {
            security::assert_owned(&self.helper_dir)?;
            if sha256_file(&self.helper_exe)? != self.digest {
                failure = Some("maintenance helper 已改变，拒绝清理".into());
            } else {
                let _ = fs::remove_file(&self.helper_exe);
                let _ = fs::remove_dir(&self.helper_dir);
            }
        }
        failure.map_or(Ok(()), Err)
    }
}

fn start_maintenance(package: &Package, parent: &Path) -> Result<Gate, String> {
    let helper_dir = parent.join(format!(
        ".wsl-proxy-helper-{}",
        uuid::Uuid::new_v4().simple()
    ));
    new_private_directory(&helper_dir)?;
    let source = package.root.join("wsl-proxyctl.exe");
    let digest = package.files["wsl-proxyctl.exe"].sha256.clone();
    let helper_exe = helper_dir.join("wsl-proxyctl.exe");
    let pin = pin_program(&source, &digest)?;
    copy_program_file(&source, &helper_exe)?;
    let _copy_pin = pin_program(&helper_exe, &digest)?;
    let mut child = Command::new(&helper_exe)
        .arg(if package.legacy {
            "session"
        } else {
            "maintenance"
        })
        .current_dir(&helper_dir)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("启动 maintenance helper 失败：{e}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or("maintenance helper 没有 stdout")?;
    let mut reader = BufReader::new(stdout);
    let started = Instant::now();
    let mut line = String::new();
    while line.is_empty() {
        if started.elapsed() >= HELPER_TIMEOUT {
            let _ = child.wait();
            let _ = fs::remove_dir_all(&helper_dir);
            return Err("maintenance handshake 超时，文件没有改变".into());
        }
        if reader.read_line(&mut line).map_err(|e| e.to_string())? == 0 {
            break;
        }
    }
    if line.trim().is_empty() {
        return Err("maintenance helper 没有返回 JSON handshake".into());
    }
    let value = parse_json_text(&line)?;
    if value.get("code").is_some() {
        return Err(format!("maintenance 拒绝：{line}"));
    }
    if package.legacy {
        if value["phase"] != "idle" || value["pid"].as_u64() != Some(child.id() as u64) {
            return Err("maintenance handshake 不匹配".into());
        }
    } else if value["protocol"] == 2 {
        if value["maintenance"] != true
            || value["phase"] != "idle"
            || value["version"] != package.version
            || value["pid"].as_u64() != Some(child.id() as u64)
        {
            return Err("maintenance handshake 不匹配".into());
        }
    } else if value["maintenance"] != true
        || value["protocol"] != 1
        || value["phase"] != "idle"
        || value["version"] != package.version
        || value["pid"].as_u64() != Some(child.id() as u64)
        || value["operation_generation"].as_i64().unwrap_or(-1) < 0
    {
        return Err("maintenance handshake 不匹配".into());
    }
    if child.try_wait().map_err(|e| e.to_string())?.is_some() {
        return Err("maintenance helper 未持有锁就退出".into());
    }
    Ok(Gate {
        process: child,
        pin,
        helper_dir,
        helper_exe,
        digest,
        legacy: package.legacy,
    })
}

fn recover_transaction(target: &Path, gate: &mut Gate) -> Result<(), String> {
    let tx = read_transaction(target)?;
    gate.assert_live()?;
    if tx.operation == "uninstall" {
        if Path::new(&tx.stage_dir).exists() {
            return Err("uninstall 暂存目录异常存在，请保留它".into());
        }
        if target.exists() && !data_only(target)? {
            assert_transaction_install(
                target,
                &tx,
                tx.old_digest.as_deref().ok_or("缺少旧版本 digest")?,
            )?;
            if Path::new(&tx.backup_dir).exists() {
                return Err("uninstall 的目标和备份同时存在，请保留它们".into());
            }
            gate.assert_live()?;
            fs::rename(target, &tx.backup_dir).map_err(|e| e.to_string())?;
        }
        if Path::new(&tx.backup_dir).exists() {
            remove_recorded_install(
                Path::new(&tx.backup_dir),
                &tx,
                tx.old_digest.as_deref().ok_or("缺少旧版本 digest")?,
                &tx.old_files,
                gate,
            )?;
        }
    } else {
        let restored_data = tx.old_digest.is_none() && target.exists() && data_only(target)?;
        if target.exists()
            && fs::read_dir(target)
                .map_err(|e| e.to_string())?
                .next()
                .is_some()
            && !restored_data
        {
            let present = get_install(target, target)?;
            let present_digest = present.package.digest.as_str();
            if present.marker.installation_id != tx.id
                || ![tx.old_digest.as_deref(), tx.new_digest.as_deref()]
                    .into_iter()
                    .flatten()
                    .any(|digest| digest == present_digest)
            {
                return Err("中断目标与记录的已拥有版本不一致".into());
            }
            if Path::new(&tx.backup_dir).exists() {
                if Some(present.package.digest.as_str()) != tx.new_digest.as_deref() {
                    return Err("旧目标和备份同时存在，请保留它们".into());
                }
                if tx.old_digest.is_none() {
                    remove_data_backup(Path::new(&tx.backup_dir), target, gate)?;
                } else {
                    remove_recorded_install(
                        Path::new(&tx.backup_dir),
                        &tx,
                        tx.old_digest.as_deref().unwrap(),
                        &tx.old_files,
                        gate,
                    )?;
                }
            }
        } else if restored_data {
            if Path::new(&tx.backup_dir).exists() {
                return Err("运行时数据同时存在于目标和备份".into());
            }
        } else if Path::new(&tx.backup_dir).exists() {
            if let Some(old_digest) = tx.old_digest.as_deref() {
                assert_transaction_install(Path::new(&tx.backup_dir), &tx, old_digest)?;
            } else if !data_only(Path::new(&tx.backup_dir))? {
                return Err("备份含有非运行时数据".into());
            }
            gate.assert_live()?;
            fs::rename(&tx.backup_dir, target).map_err(|e| e.to_string())?;
        } else if tx.old_digest.is_some() {
            return Err("旧安装已丢失，请保留事务和暂存目录".into());
        }
        if Path::new(&tx.stage_dir).exists() {
            remove_recorded_install(
                Path::new(&tx.stage_dir),
                &tx,
                tx.new_digest.as_deref().ok_or("缺少新版本 digest")?,
                &tx.new_files,
                gate,
            )?;
        }
    }
    gate.assert_live()?;
    fs::remove_file(transaction_path(target)).map_err(|e| e.to_string())
}

fn save_result(
    path: &Path,
    ok: bool,
    stage: &str,
    output: &str,
    args: &UpgradeArgs,
) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let temporary = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
    let value = json!({
        "schema_version": 1,
        "ok": ok,
        "stage": stage,
        "version": args.version,
        "from": args.from,
        "install_dir": args.install_dir,
        "package": args.staging.join("package"),
        "output": output,
        "finished_at": format!("{:?}", SystemTime::now()),
    });
    let mut file = security::create_private_file(&temporary)?;
    serde_json::to_writer(&mut file, &value).map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())?;
    drop(file);
    fs::rename(&temporary, path).map_err(|e| e.to_string())?;
    Ok(())
}

fn extract_zip(zip_path: &Path, package: &Path) -> Result<(), String> {
    new_private_directory(package)?;
    let file = File::open(zip_path).map_err(|e| e.to_string())?;
    let mut archive = ZipArchive::new(file).map_err(|e| format!("ZIP 无效：{e}"))?;
    let mut names = HashSet::new();
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).map_err(|e| e.to_string())?;
        let enclosed = entry
            .enclosed_name()
            .ok_or("ZIP 含有越界路径")?
            .to_path_buf();
        if enclosed.as_os_str().is_empty() || !names.insert(enclosed.clone()) {
            return Err("ZIP 含有空路径或重复文件".into());
        }
        if entry.is_dir() {
            let path = package.join(&enclosed);
            fs::create_dir_all(&path).map_err(|e| e.to_string())?;
            security::assert_owned(&path)?;
            continue;
        }
        if entry
            .unix_mode()
            .is_some_and(|mode| mode & 0o170000 == 0o120000)
        {
            return Err("ZIP 不允许符号链接".into());
        }
        if enclosed.components().any(|component| {
            matches!(
                component,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            )
        }) {
            return Err("ZIP 含有不安全路径".into());
        }
        let path = package.join(&enclosed);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let mut output = security::create_private_file(&path)?;
        std::io::copy(&mut entry, &mut output).map_err(|e| e.to_string())?;
        output.sync_all().map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn run_install(
    source_root: &Path,
    install_dir: Option<&Path>,
    uninstall: bool,
    allow_downgrade: bool,
    recover: bool,
) -> Result<String, String> {
    if !cfg!(target_arch = "x86_64") {
        return Err("此安装包只支持 Windows x64".into());
    }
    let fleet = environments::guard()?;
    let source = normalize_path(source_root)?;
    let target = checked_install_target(
        install_dir,
        crate::paths::state_dir,
        (!uninstall && !recover).then_some(source.as_path()),
        fleet.len() > 1,
    )?;
    if !uninstall && !recover && target.join("release.json").is_file() {
        let manifest = read_json(&source.join("release.json"))?;
        components::check_full_version(
            &target,
            manifest["version"].as_str().ok_or("安装包缺少版本号")?,
        )?;
    }
    if !uninstall && install_dir.is_some() && portable::is_portable(&target)? {
        return portable::run(&source, &target, recover);
    }
    validate_managed_target(&target, install_dir.is_none())?;
    if !uninstall || recover {
        assert_separate(&source, &target)?;
    }
    let source_package = get_package(
        &source,
        if same_path(&source, &target) {
            Layout::Installed
        } else {
            Layout::Source
        },
    )?;
    let tx_path = transaction_path(&target);
    let has_transaction = tx_path.exists();
    if has_transaction && !recover {
        return Err(format!(
            "发现未完成的安装事务：{}。请从完整包重新运行 recover",
            tx_path.display()
        ));
    }
    if recover && !has_transaction {
        return Err("所选安装目录没有归属明确的中断事务".into());
    }
    let mut installed = None;
    let mut empty_target = false;
    let mut data_target = false;
    if target.exists() {
        security::assert_owned(&target)?;
        if !target.is_dir() {
            return Err("安装路径不是目录".into());
        }
        let mut entries = fs::read_dir(&target).map_err(|e| e.to_string())?;
        if entries.next().is_none() {
            empty_target = true;
        } else if data_only(&target)? {
            data_target = true;
        } else {
            installed = Some(get_install(&target, &target)?);
        }
    }
    if recover {
        let tx = read_transaction(&target)?;
        if (uninstall && tx.operation != "uninstall") || (!uninstall && tx.operation != "install") {
            return Err("必须使用创建事务的同一个 install/uninstall 入口恢复".into());
        }
    } else if uninstall && installed.is_none() {
        if empty_target {
            return Err("所选空目录不是拥有的安装目录，没有删除它".into());
        }
        if data_target {
            return Ok(format!(
                "{} 只剩运行时数据，没有已安装程序，没有修改文件\n",
                target.display()
            ));
        }
        return Ok(format!(
            "{} 没有已安装程序，没有修改文件\n",
            target.display()
        ));
    }
    if !uninstall
        && !recover
        && let Some(current) = &installed
    {
        match compare_version(&source_package.version, &current.package.version)? {
            std::cmp::Ordering::Less if !allow_downgrade => {
                return Err("默认拒绝版本降级，显式 --allow-downgrade 才能安装已验证的旧包".into());
            }
            std::cmp::Ordering::Equal if source_package.digest != current.package.digest => {
                return Err("同版本 manifest 不同，拒绝模糊替换".into());
            }
            _ => {}
        }
    }
    assert_gui_closed(&target)?;
    close_idle_broker(installed.as_ref(), &source_package)?;
    let mut gate = start_maintenance(
        &source_package,
        target.parent().ok_or("安装目录没有父目录")?,
    )?;
    let result = (|| {
        gate.assert_live()?;
        assert_gui_closed(&target)?;
        assert_no_reparse(&target)?;
        if recover {
            recover_transaction(&target, &mut gate)?;
            return Ok(format!(
                "已恢复 {} 的归属事务。请检查版本后再次运行 install\n",
                target.display()
            ));
        }
        if let Some(previous) = &installed {
            let current = get_install(&target, &target)?;
            if current.package.digest != previous.package.digest
                || current.marker.installation_id != previous.marker.installation_id
            {
                return Err("取得 maintenance lock 时安装目录发生变化，没有修改".into());
            }
        } else if target.exists() {
            security::assert_owned(&target)?;
            if data_target && !data_only(&target)? {
                return Err("取得 maintenance lock 时目标新增了非数据文件".into());
            }
            if !data_target
                && fs::read_dir(&target)
                    .map_err(|e| e.to_string())?
                    .next()
                    .is_some()
            {
                return Err("取得 maintenance lock 时目标变成非空".into());
            }
        }
        if !uninstall
            && installed
                .as_ref()
                .is_some_and(|x| x.package.digest == source_package.digest)
        {
            return Ok(format!(
                "已验证 v{} 已安装于 {}，没有修改文件\n",
                source_package.version,
                target.display()
            ));
        }
        let id = installed
            .as_ref()
            .map(|x| x.marker.installation_id.clone())
            .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
        let parent = target.parent().ok_or("安装目录没有父目录")?;
        let tx = Transaction {
            schema_version: 1,
            product: PRODUCT.into(),
            owner_sid: security::identity()?.sid,
            id: id.clone(),
            install_dir: target.to_string_lossy().into_owned(),
            stage_dir: parent
                .join(format!(".wsl-proxy-stage-{id}"))
                .to_string_lossy()
                .into_owned(),
            backup_dir: parent
                .join(format!(".wsl-proxy-backup-{id}"))
                .to_string_lossy()
                .into_owned(),
            operation: if uninstall {
                "uninstall".into()
            } else {
                "install".into()
            },
            old_digest: installed.as_ref().map(|x| x.package.digest.clone()),
            new_digest: if !uninstall {
                Some(source_package.digest.clone())
            } else {
                None
            },
            old_files: installed
                .as_ref()
                .map(|x| x.package.files.values().cloned().collect())
                .unwrap_or_default(),
            new_files: if !uninstall {
                source_package.files.values().cloned().collect()
            } else {
                Vec::new()
            },
        };
        for path in [&tx.stage_dir, &tx.backup_dir] {
            assert_no_reparse(Path::new(path))?;
            if Path::new(path).exists() {
                return Err(format!("保留的事务目录已存在，请检查它：{path}"));
            }
        }
        write_new_json(&tx_path, &tx)?;
        let operation = (|| {
            if uninstall {
                gate.assert_live()?;
                fs::rename(&target, &tx.backup_dir).map_err(|e| e.to_string())?;
            } else {
                copy_package(&source_package, Path::new(&tx.stage_dir), &target, &id)?;
                gate.assert_live()?;
                if installed.is_some() || data_target {
                    fs::rename(&target, &tx.backup_dir).map_err(|e| e.to_string())?;
                } else if target.exists() {
                    fs::remove_dir(&target).map_err(|e| e.to_string())?;
                }
                if let Err(error) = (|| {
                    gate.assert_live()?;
                    fs::rename(&tx.stage_dir, &target).map_err(|e| e.to_string())
                })() {
                    if (installed.is_some() || data_target)
                        && !target.exists()
                        && gate
                            .process
                            .try_wait()
                            .map_err(|e| e.to_string())?
                            .is_none()
                    {
                        if let Some(previous) = &installed {
                            assert_transaction_install(
                                Path::new(&tx.backup_dir),
                                &tx,
                                &previous.package.digest,
                            )?;
                        } else if !data_only(Path::new(&tx.backup_dir))? {
                            return Err("备份含有非运行时数据".into());
                        }
                        fs::rename(&tx.backup_dir, &target).map_err(|e| e.to_string())?;
                    }
                    return Err(error);
                }
                get_install(&target, &target)?;
            }
            recover_transaction(&target, &mut gate)
        })();
        operation.map_err(|error| {
            format!(
                "maintenance 事务没有完成：{error}。请保留 {} 及其 stage/backup，使用 recover，不要启动应用",
                tx_path.display()
            )
        })?;
        if uninstall {
            Ok(format!(
                "已从 {} 卸载拥有的程序文件，用户配置和恢复记录保留\n",
                target.display()
            ))
        } else {
            Ok(format!(
                "已安装经过校验的 v{} 到 {}。SHA256 证明一致性，不证明发布者身份\n",
                source_package.version,
                target.display()
            ))
        }
    })();
    finish_maintenance(gate, result)
}

fn finish_maintenance(gate: Gate, result: Result<String, String>) -> Result<String, String> {
    let stop = gate.stop();
    match (result, stop) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), Ok(())) => Err(error),
        (Ok(_), Err(error)) => Err(error),
        (Err(error), Err(stop_error)) => {
            Err(format!("{error}；maintenance 清理也失败：{stop_error}"))
        }
    }
}

fn validate_cache(args: &UpgradeArgs) -> Result<(), String> {
    parse_version(&args.version)?;
    parse_version(&args.from)?;
    let staging = normalize_path(&args.staging)?;
    security::assert_owned(&staging)?;
    let updates = staging.parent().ok_or("下载缓存没有父目录")?;
    let name = format!("wsl-proxy-{}-windows-x64.zip", args.version);
    if overlaps(&staging, &args.install_dir)
        || overlaps(&normalize_path(&args.result)?, &args.install_dir)
        || !same_path(&normalize_path(&args.zip)?, &staging.join(name))
        || !same_path(&normalize_path(&args.result)?, &updates.join("result.json"))
    {
        return Err("升级缓存、下载文件、结果文件或目标目录不匹配".into());
    }
    assert_no_reparse(&args.zip)?;
    assert_no_reparse(&args.result)
}

/// The worker cannot remove its own executable on Windows. Only remove
/// recognized artifacts for the running version after a successful restart.
pub fn clean_upgrade_cache() {
    let Ok(state) = crate::paths::state_dir() else {
        return;
    };
    let version = env!("CARGO_PKG_VERSION");
    let dir = state.join("updates").join(version);
    if security::assert_owned(&dir).is_err() {
        return;
    }
    let Ok(entries) = fs::read_dir(&dir) else {
        return;
    };
    let zip = format!("wsl-proxy-{version}-windows-x64.zip");
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let helper = name
            .strip_prefix("wsl-proxy-installer-helper-")
            .and_then(|rest| rest.strip_suffix(".exe"))
            .is_some_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()));
        if (name == zip || helper) && security::assert_owned(&entry.path()).is_ok() {
            let _ = fs::remove_file(entry.path());
        }
    }
    let _ = fs::remove_dir(dir);
}

fn bootstrap_upgrade_helper(args: UpgradeArgs) -> Result<(), String> {
    validate_cache(&args)?;
    let current = std::env::current_exe().map_err(|e| e.to_string())?;
    let helper = args.staging.join(format!(
        "wsl-proxy-installer-helper-{}.exe",
        uuid::Uuid::new_v4().simple()
    ));
    copy_program_file(&current, &helper)?;
    let _pin = pin_program(&helper, &sha256_file(&current)?)?;
    let mut command = Command::new(&helper);
    command.arg("--upgrade-worker");
    if args.tray {
        command.args(["--tray", "1"]);
    }
    if let Some(created) = args.desktop_created {
        command.arg("--desktop-created").arg(created.to_string());
    }
    command
        .args([
            "--zip",
            &args.zip.to_string_lossy(),
            "--sha256",
            &args.sha256,
            "--staging",
            &args.staging.to_string_lossy(),
            "--install-dir",
            &args.install_dir.to_string_lossy(),
            "--result",
            &args.result.to_string_lossy(),
            "--desktop-pid",
            &args.desktop_pid.to_string(),
            "--version",
            &args.version,
            "--from",
            &args.from,
        ])
        .current_dir(args.staging)
        .creation_flags(CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    match command.spawn() {
        Ok(_) => Ok(()),
        Err(error) if error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => command
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string()),
        Err(error) => Err(error.to_string()),
    }
}

fn upgrade_worker(mut args: UpgradeArgs) -> Result<(), String> {
    validate_cache(&args)?;
    // Never recursively remove a directory passed by a caller, or a previous
    // attempt's recovery package. This worker owns only its new scratch space.
    args.staging = args
        .staging
        .join(format!("worker-{}", uuid::Uuid::new_v4().simple()));
    new_private_directory(&args.staging)?;
    let worker_result = (|| {
        desktop_process::wait_for_exit(
            &args.install_dir,
            args.desktop_pid,
            args.desktop_created,
            GUI_TIMEOUT,
        )?;
        // A new instance may have been opened while the original was closing.
        assert_gui_closed(&args.install_dir)?;
        if compare_version(&args.version, &args.from)? != std::cmp::Ordering::Greater {
            return Err("一键升级只接受更高版本".into());
        }
        check_upgrade_target(&args.install_dir, &args.from)?;
        let zip = pin_program(&args.zip, &args.sha256)
            .map_err(|e| format!("无法确认已下载的安装包：{e}"))?;
        let package_dir = args.staging.join("package");
        extract_zip(&args.zip, &package_dir)?;
        let manifest = read_json(&package_dir.join("release.json"))?;
        environments::require_support(&manifest)?;
        if manifest["version"] != args.version {
            return Err(format!(
                "包版本 {} 与预期 {} 不同",
                manifest["version"], args.version
            ));
        }
        if args.tray {
            let output = components::automatic(&args.install_dir, &package_dir)?;
            save_result(&args.result, true, "installed", &output, &args)?;
            drop(zip);
            let _ = fs::remove_dir_all(&args.staging);
            return Ok(());
        }
        let output = run_install(&package_dir, Some(&args.install_dir), false, false, false)?;
        let desktop = args.install_dir.join("wsl-proxy-desktop.exe");
        let digest = manifest["files"]
            .as_array()
            .and_then(|files| files.iter().find(|f| f["path"] == "wsl-proxy-desktop.exe"))
            .and_then(|f| f["sha256"].as_str())
            .ok_or("新包缺少桌面程序哈希")?;
        let _pin = pin_program(&desktop, digest)?;
        save_result(&args.result, true, "installed", &output, &args)?;
        Command::new(desktop)
            .args(args.tray.then_some("--tray"))
            .current_dir(&args.install_dir)
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| e.to_string())?;
        drop(zip);
        let _ = fs::remove_dir_all(&args.staging);
        Ok(())
    })();
    if let Err(error) = worker_result {
        let stage = if transaction_path(&args.install_dir).is_file()
            || args.install_dir.join(portable::WORK).is_dir()
        {
            "interrupted"
        } else {
            "failed"
        };
        let reported = save_result(&args.result, false, stage, &error, &args);
        if stage == "interrupted" {
            show_recovery_message(&args);
        } else {
            let _ = fs::remove_dir_all(&args.staging);
            // A late busy signal must not leave a tray user without a desktop.
            // Only reopen an intact, verified installation of the prior build.
            if args.tray
                && assert_gui_closed(&args.install_dir).is_ok()
                && check_upgrade_target(&args.install_dir, &args.from).is_ok()
                && let Ok(package) = get_package(
                    &args.install_dir,
                    if args.install_dir.join(MARKER_NAME).is_file() {
                        Layout::Installed
                    } else {
                        Layout::Portable
                    },
                )
            {
                let desktop = args.install_dir.join("wsl-proxy-desktop.exe");
                if let Ok(_pin) =
                    pin_program(&desktop, &package.files["wsl-proxy-desktop.exe"].sha256)
                {
                    let _ = Command::new(desktop)
                        .arg("--tray")
                        .current_dir(&args.install_dir)
                        .creation_flags(CREATE_NO_WINDOW)
                        .spawn();
                }
            }
        }
        reported.map_err(|e| format!("{error}。无法记录升级结果：{e}"))?;
    }
    Ok(())
}

fn show_recovery_message(args: &UpgradeArgs) {
    let text = format!(
        "升级到 {} 时文件替换中途中断，事务记录已保留。请先不要打开 WSL Proxy，在命令行运行：\n\n\"{}\" recover --source \"{}\" --install-dir \"{}\"",
        args.version,
        std::env::current_exe()
            .map(|x| x.display().to_string())
            .unwrap_or_default(),
        args.staging.join("package").display(),
        args.install_dir.display()
    );
    let wide: Vec<u16> = text.encode_utf16().chain([0]).collect();
    let title: Vec<u16> = "WSL Proxy 升级没有完成".encode_utf16().chain([0]).collect();
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            wide.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONWARNING,
        );
    }
}
