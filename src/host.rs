use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Distro {
    pub id: String,
    pub name: String,
    pub base_path: String,
    pub version: u32,
}

#[derive(Debug)]
pub struct ControllerLock {
    #[cfg(windows)]
    _file: std::fs::File,
}

#[derive(Debug)]
pub enum LockError {
    #[cfg(windows)]
    Busy,
    Other(String),
}

#[cfg(windows)]
pub(crate) use windows::system_directory;
#[cfg(windows)]
pub use windows::{
    acquire, data_dir, distributions, guest_script, guest_script_observed,
    guest_script_with_timeout, ipv6_scope_id, launch_user_script, state_dir,
    user_script_with_timeout, wsl_command, wsl_executable,
};

/// Whether this process runs with the administrator elevation token. Only the
/// platform check reports it: `wsl --update` may ask Windows for elevation.
pub fn elevated() -> bool {
    #[cfg(windows)]
    {
        windows::elevated()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Windows' successful boot counter. A missing counter is never evidence of
/// a restart. Wall-clock times can move while the same WSL VM is running.
pub fn windows_boot_id() -> Option<std::num::NonZeroU32> {
    #[cfg(windows)]
    {
        use winreg::RegKey;
        use winreg::enums::{HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_64KEY};
        let key = RegKey::predef(HKEY_LOCAL_MACHINE)
            .open_subkey_with_flags(
                r"SYSTEM\CurrentControlSet\Control\Session Manager\Memory Management\PrefetchParameters",
                KEY_READ | KEY_WOW64_64KEY,
            )
            .ok()?;
        std::num::NonZeroU32::new(key.get_value("BootId").ok()?)
    }
    #[cfg(not(windows))]
    {
        None
    }
}

#[cfg(not(windows))]
pub fn wsl_executable() -> Result<std::path::PathBuf, String> {
    Err("unsupported_platform: Windows host required".into())
}

/// Registered names of the distributions WSL reports as running. Listing does
/// not start a stopped distribution.
pub fn running_distributions() -> Result<Vec<String>, String> {
    let output = wsl_command(
        &["--list".into(), "--running".into(), "--quiet".into()],
        None,
        std::time::Duration::from_secs(10),
    )?;
    Ok(parse_running(&output))
}

/// The part of a failed guest run worth showing in status: its last non-empty
/// line, which for a Python traceback is the exception, capped at 300
/// characters because the captured stderr can reach a megabyte.
pub(crate) fn failure_tail(error: &str) -> &str {
    let line = error
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    match line.char_indices().nth(300) {
        Some((end, _)) => &line[..end],
        None => line,
    }
}

fn parse_running(output: &str) -> Vec<String> {
    output
        .lines()
        .map(|line| line.trim().trim_start_matches('\u{feff}').trim())
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

#[cfg(not(windows))]
pub fn state_dir() -> Result<std::path::PathBuf, String> {
    Err("unsupported_platform: Windows host required".into())
}

#[cfg(not(windows))]
pub fn data_dir() -> Result<std::path::PathBuf, String> {
    Err("unsupported_platform: Windows host required".into())
}

#[cfg(not(windows))]
pub fn distributions() -> Result<Vec<Distro>, String> {
    Err("unsupported_platform: Windows host required".into())
}

#[cfg(not(windows))]
pub fn guest_script(_distro: &Distro, _script: &str) -> Result<String, String> {
    Err("unsupported_platform: Windows host required".into())
}

#[cfg(not(windows))]
pub fn guest_script_with_timeout(
    _distro: &Distro,
    _script: &str,
    _timeout: std::time::Duration,
) -> Result<String, String> {
    Err("unsupported_platform: Windows host required".into())
}

#[cfg(not(windows))]
pub fn guest_script_observed(
    _distro: &Distro,
    _script: &str,
    _timeout: std::time::Duration,
    _observe: &mut dyn FnMut(&str),
) -> Result<String, String> {
    Err("unsupported_platform: Windows host required".into())
}

#[cfg(not(windows))]
pub fn user_script_with_timeout(
    _distro: &Distro,
    _script: &str,
    _timeout: std::time::Duration,
) -> Result<String, String> {
    Err("unsupported_platform: Windows host required".into())
}

#[cfg(not(windows))]
pub fn launch_user_script(
    _distro: &Distro,
    _script: &str,
    _args: &[String],
    _settle: std::time::Duration,
) -> Result<(), String> {
    Err("unsupported_platform: Windows host required".into())
}

#[cfg(not(windows))]
pub fn wsl_command(
    _args: &[String],
    _input: Option<&[u8]>,
    _timeout: std::time::Duration,
) -> Result<String, String> {
    Err("unsupported_platform: Windows host required".into())
}

#[cfg(not(windows))]
pub fn acquire() -> Result<ControllerLock, LockError> {
    Err(LockError::Other(
        "unsupported_platform: Windows host required".into(),
    ))
}

#[cfg(not(windows))]
pub fn ipv6_scope_id(_: std::net::Ipv6Addr) -> Result<Option<u32>, String> {
    Ok(None)
}

#[cfg(any(windows, test))]
fn valid_distribution_id(id: &str) -> bool {
    let Some(id) = id.strip_prefix('{').and_then(|id| id.strip_suffix('}')) else {
        return false;
    };
    id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

/// WSL keeps a non-distribution metadata key beside the GUID-named
/// registrations. It has no `DistributionName`, `BasePath` or `Version` and
/// must not make the whole distribution list unreadable.
fn is_lxss_metadata_key(id: &str) -> bool {
    id.eq_ignore_ascii_case("InstallStatus")
}

#[cfg(windows)]
mod windows {
    use super::{ControllerLock, Distro, LockError, is_lxss_metadata_key, valid_distribution_id};
    use std::ffi::OsString;
    use std::fs::{self, File, OpenOptions};
    use std::io::{self, Read, Seek, Write};
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::os::windows::process::CommandExt;
    use std::path::PathBuf;
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
    };
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
    use winreg::RegKey;
    use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_WOW64_64KEY};

    const GUEST_DEADLINE: Duration = Duration::from_secs(30);
    const OUTPUT_LIMIT: usize = 1024 * 1024;

    pub fn distributions() -> Result<Vec<Distro>, String> {
        let root = match RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(
            r"Software\Microsoft\Windows\CurrentVersion\Lxss",
            KEY_READ | KEY_WOW64_64KEY,
        ) {
            Ok(key) => key,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(format!("registry_open_failed: {error}")),
        };
        let mut distros = Vec::new();
        for id in root.enum_keys() {
            let id = id.map_err(|error| format!("registry_enumeration_failed: {error}"))?;
            if is_lxss_metadata_key(&id) {
                continue;
            }
            if !valid_distribution_id(&id) {
                return Err(format!("registry_invalid_distribution_id: {id}"));
            }
            let key = root
                .open_subkey_with_flags(&id, KEY_READ | KEY_WOW64_64KEY)
                .map_err(|error| format!("registry_distribution_open_failed: {id}: {error}"))?;
            let name = registry_string(&key, "DistributionName", &id)?;
            let base_path = registry_string(&key, "BasePath", &id)?;
            let version = key
                .get_value("Version")
                .map_err(|error| format!("registry_version_read_failed: {id}: {error}"))?;
            if name.is_empty() || base_path.is_empty() {
                return Err(format!("registry_distribution_incomplete: {id}"));
            }
            distros.push(Distro {
                id,
                name,
                base_path,
                version,
            });
        }
        distros.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(distros)
    }

    fn registry_string(key: &RegKey, value: &str, id: &str) -> Result<String, String> {
        let value: OsString = key
            .get_value(value)
            .map_err(|error| format!("registry_value_read_failed: {id}: {value}: {error}"))?;
        value
            .into_string()
            .map_err(|_| format!("registry_invalid_unicode: {id}"))
    }

    pub fn wsl_executable() -> Result<PathBuf, String> {
        Ok(system_directory()?.join("wsl.exe"))
    }

    /// Reads the current process token's elevation flag. An unreadable token is
    /// reported as "not elevated": the check only uses this to warn that the
    /// update may ask Windows for administrator rights.
    pub fn elevated() -> bool {
        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
        use windows_sys::Win32::Security::{
            GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
        };
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

        struct Token(HANDLE);
        impl Drop for Token {
            fn drop(&mut self) {
                unsafe { CloseHandle(self.0) };
            }
        }

        let mut raw = std::ptr::null_mut();
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw) } == 0 {
            return false;
        }
        let token = Token(raw);
        let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut needed = 0u32;
        let read = unsafe {
            GetTokenInformation(
                token.0,
                TokenElevation,
                (&mut elevation as *mut TOKEN_ELEVATION).cast(),
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &mut needed,
            )
        };
        read != 0 && elevation.TokenIsElevated != 0
    }

    pub(crate) fn system_directory() -> Result<PathBuf, String> {
        let mut buffer = vec![0u16; 260];
        loop {
            // The initialized buffer is writable for the length passed to Windows.
            let length = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) };
            if length == 0 {
                return Err(format!(
                    "system_directory_failed: {}",
                    io::Error::last_os_error()
                ));
            }
            if (length as usize) < buffer.len() {
                return Ok(PathBuf::from(OsString::from_wide(
                    &buffer[..length as usize],
                )));
            }
            if length > 32768 {
                return Err("system_directory_invalid_length".into());
            }
            buffer.resize(length as usize + 1, 0);
        }
    }

    struct GuestChild(Child);

    impl Drop for GuestChild {
        fn drop(&mut self) {
            // Windows closes the process handles on drop; do not block past the deadline.
            let _ = self.0.kill();
        }
    }

    // File-backed standard handles avoid WSL interop pipe forwarding stalls. No guest path
    // or shell argument refers to these files. Even on a crash the OS removes them on close.
    fn scratch() -> io::Result<File> {
        scratch_at().map(|(file, _)| file)
    }

    /// 和 [`scratch`] 一样，另外给出路径：边跑边读输出时要按路径另开一个句柄，
    /// 不能动子进程那个句柄共享的文件位置。
    fn scratch_at() -> io::Result<(File, PathBuf)> {
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_TEMPORARY, FILE_FLAG_DELETE_ON_CLOSE,
        };
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = data_dir().map_err(io::Error::other)?;
        let path = dir.join(format!(
            "io-{}-{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .attributes(FILE_ATTRIBUTE_TEMPORARY)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&path)
            .map(|file| (file, path.clone()))
            // Runtime files live beside the EXE; name the folder so a read-only
            // install location is recognisable from the error alone.
            .map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("scratch_file_failed:{}:{error}", dir.display()),
                )
            })
    }

    fn capture(mut file: File) -> Result<String, String> {
        file.rewind().map_err(|e| e.to_string())?;
        let mut bytes = Vec::new();
        file.take((OUTPUT_LIMIT + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        if bytes.len() > OUTPUT_LIMIT {
            return Err("wsl_output_limit_exceeded".into());
        }
        String::from_utf8(bytes).map_err(|_| "wsl_output_invalid_utf8".into())
    }

    fn run_wsl_process(
        args: &[String],
        input_bytes: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<String, String> {
        run_wsl_process_observed(args, input_bytes, timeout, None)
    }

    /// `observe` 不为空时，大约每半秒把标准输出里新写完的整行交给它，进程结束时
    /// 再交一次剩下的。读用按路径另开的只读句柄；另开不了就只在最后返回全部输出。
    fn run_wsl_process_observed(
        args: &[String],
        input_bytes: Option<&[u8]>,
        timeout: Duration,
        mut observe: Option<&mut dyn FnMut(&str)>,
    ) -> Result<String, String> {
        if cfg!(target_pointer_width = "32") {
            return Err("unsupported_windows_architecture: 64-bit controller required".into());
        }
        let directory = system_directory()?;
        let mut input = input_bytes
            .map(|bytes| {
                let mut file = scratch().map_err(|e| e.to_string())?;
                file.write_all(bytes)
                    .and_then(|_| file.rewind())
                    .map_err(|e| e.to_string())?;
                Ok::<File, String>(file)
            })
            .transpose()?;
        let (stdout, stdout_path) = scratch_at().map_err(|e| e.to_string())?;
        let stderr = scratch().map_err(|e| e.to_string())?;
        let mut follower = observe
            .is_some()
            .then(|| OpenOptions::new().read(true).open(&stdout_path).ok())
            .flatten()
            .map(|file| (file, Vec::<u8>::new()));
        let mut last_read = Instant::now();
        let stdin = input
            .as_ref()
            .map(|file| file.try_clone().map(Stdio::from).map_err(|e| e.to_string()))
            .transpose()?
            .unwrap_or_else(Stdio::null);
        let mut child = GuestChild(
            Command::new(directory.join("wsl.exe"))
                .current_dir(&directory)
                .args(args)
                .env("WSL_UTF8", "1")
                .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
                .stdin(stdin)
                .stdout(stdout.try_clone().map_err(|e| e.to_string())?)
                .stderr(stderr.try_clone().map_err(|e| e.to_string())?)
                .spawn()
                .map_err(|error| format!("wsl_start_failed: {error}"))?,
        );
        // Keep the backing file alive until the child has consumed its stdin.
        let _input = input.take();
        let start = Instant::now();
        let status = loop {
            if let Some(status) = child
                .0
                .try_wait()
                .map_err(|error| format!("wsl_wait_failed: {error}"))?
            {
                break status;
            }
            if let (Some(observe), Some((file, pending))) = (observe.as_mut(), follower.as_mut())
                && last_read.elapsed() >= Duration::from_millis(500)
            {
                last_read = Instant::now();
                follow(file, pending, &mut **observe, false);
            }
            for f in [&stdout, &stderr] {
                if f.metadata().map_err(|e| e.to_string())?.len() > OUTPUT_LIMIT as u64 {
                    return Err("wsl_output_limit_exceeded".into());
                }
            }
            let remaining = timeout
                .checked_sub(start.elapsed())
                .ok_or("wsl_deadline_exceeded")?;
            thread::sleep(remaining.min(Duration::from_millis(20)));
        };
        if let (Some(observe), Some((file, pending))) = (observe.as_mut(), follower.as_mut()) {
            follow(file, pending, &mut **observe, true);
        }
        let stdout = capture(stdout)?;
        let stderr = capture(stderr)?;
        if !status.success() {
            let detail = if stderr.trim().is_empty() {
                &stdout
            } else {
                &stderr
            };
            return Err(format!("wsl_exit_failed: {status}: {}", detail.trim()));
        }
        Ok(stdout)
    }

    /// 读 `file` 里新写的字节，凑成整行交给 `observe`；`finish` 时没有换行的最后一段也交。
    fn follow(file: &mut File, pending: &mut Vec<u8>, observe: &mut dyn FnMut(&str), finish: bool) {
        let mut chunk = Vec::new();
        if file.read_to_end(&mut chunk).is_err() {
            return;
        }
        pending.extend_from_slice(&chunk);
        while let Some(end) = pending.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = pending.drain(..=end).collect();
            observe(String::from_utf8_lossy(&line).trim_end());
        }
        if finish && !pending.is_empty() {
            observe(String::from_utf8_lossy(pending).trim_end());
            pending.clear();
        }
    }

    pub fn wsl_command(
        args: &[String],
        input: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<String, String> {
        run_wsl_process(args, input, timeout)
    }

    pub fn guest_script(distro: &Distro, script: &str) -> Result<String, String> {
        guest_script_with_timeout(distro, script, GUEST_DEADLINE)
    }

    pub fn guest_script_with_timeout(
        distro: &Distro,
        script: &str,
        timeout: Duration,
    ) -> Result<String, String> {
        guest_script_inner(distro, script, timeout, None)
    }

    /// 以 root 运行脚本，边跑边把输出的每一行交给 `observe`（大约每半秒一批）。
    pub fn guest_script_observed(
        distro: &Distro,
        script: &str,
        timeout: Duration,
        observe: &mut dyn FnMut(&str),
    ) -> Result<String, String> {
        guest_script_inner(distro, script, timeout, Some(observe))
    }

    fn guest_script_inner(
        distro: &Distro,
        script: &str,
        timeout: Duration,
        observe: Option<&mut dyn FnMut(&str)>,
    ) -> Result<String, String> {
        if !valid_distribution_id(&distro.id) {
            return Err("invalid_distribution_id".into());
        }
        let args = vec![
            "--distribution-id".into(),
            distro.id.clone(),
            "--cd".into(),
            "/".into(),
            "--user".into(),
            "root".into(),
            "--exec".into(),
            "/bin/sh".into(),
            "-s".into(),
        ];
        run_wsl_process_observed(&args, Some(script.as_bytes()), timeout, observe)
    }

    /// `wsl.exe` arguments that run `/bin/sh -s` as the distribution's default
    /// user (no `--user`) in that user's home, with `extra` as `$1…`.
    fn user_shell_args(distro: &Distro, login: bool, extra: &[String]) -> Vec<String> {
        let mut args: Vec<String> = vec![
            "--distribution-id".into(),
            distro.id.clone(),
            "--cd".into(),
            "~".into(),
            "--exec".into(),
            "/bin/sh".into(),
        ];
        if login {
            args.push("-l".into());
        }
        args.push("-s".into());
        args.extend_from_slice(extra);
        args
    }

    /// Like `guest_script_with_timeout`, but as the default user, so `$HOME`
    /// and the user's own files are the ones that user sees.
    pub fn user_script_with_timeout(
        distro: &Distro,
        script: &str,
        timeout: Duration,
    ) -> Result<String, String> {
        if !valid_distribution_id(&distro.id) {
            return Err("invalid_distribution_id".into());
        }
        let args = user_shell_args(distro, false, &[]);
        run_wsl_process(&args, Some(script.as_bytes()), timeout)
    }

    /// Starts `script` in a login shell as the default user and does not wait
    /// for it: the program it starts (a GUI app) keeps `wsl.exe` alive for as
    /// long as it runs. Watches the process for `settle` only to report a run
    /// that fails at once; one still running then is left alone, never killed.
    pub fn launch_user_script(
        distro: &Distro,
        script: &str,
        extra: &[String],
        settle: Duration,
    ) -> Result<(), String> {
        if cfg!(target_pointer_width = "32") {
            return Err("unsupported_windows_architecture: 64-bit controller required".into());
        }
        if !valid_distribution_id(&distro.id) {
            return Err("invalid_distribution_id".into());
        }
        let directory = system_directory()?;
        let mut input = scratch().map_err(|e| e.to_string())?;
        input
            .write_all(script.as_bytes())
            .and_then(|_| input.rewind())
            .map_err(|e| e.to_string())?;
        // The child holds its own handle; the delete-on-close file goes away
        // when `wsl.exe` exits.
        let stdin = input.try_clone().map_err(|e| e.to_string())?;
        let mut child = Command::new(directory.join("wsl.exe"))
            .current_dir(&directory)
            .args(user_shell_args(distro, true, extra))
            .env("WSL_UTF8", "1")
            .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
            .stdin(Stdio::from(stdin))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| format!("wsl_start_failed: {error}"))?;
        drop(input);
        let start = Instant::now();
        while start.elapsed() < settle {
            if let Some(status) = child
                .try_wait()
                .map_err(|error| format!("wsl_wait_failed: {error}"))?
            {
                return match status.code() {
                    Some(0) => Ok(()),
                    Some(code) => Err(format!("guest_exit:{code}")),
                    None => Err(format!("wsl_exit_failed: {status}")),
                };
            }
            thread::sleep(Duration::from_millis(50));
        }
        // Dropping a `Child` closes its handles without ending the process.
        drop(child);
        Ok(())
    }

    pub fn state_dir() -> Result<PathBuf, String> {
        wsl_proxyctl::paths::state_dir()
    }

    pub fn data_dir() -> Result<PathBuf, String> {
        wsl_proxyctl::paths::data_dir()
    }

    pub fn ipv6_scope_id(address: std::net::Ipv6Addr) -> Result<Option<u32>, String> {
        use windows_sys::Win32::NetworkManagement::IpHelper::GetBestInterfaceEx;
        use windows_sys::Win32::Networking::WinSock::{
            AF_INET6, IN6_ADDR, IN6_ADDR_0, SOCKADDR_IN6,
        };

        let destination = SOCKADDR_IN6 {
            sin6_family: AF_INET6,
            sin6_addr: IN6_ADDR {
                u: IN6_ADDR_0 {
                    Byte: address.octets(),
                },
            },
            ..Default::default()
        };
        let mut index = 0;
        let result =
            unsafe { GetBestInterfaceEx((&destination as *const SOCKADDR_IN6).cast(), &mut index) };
        if result != 0 {
            return Err(format!("ipv6_scope_lookup_failed:{result}"));
        }
        Ok((index != 0).then_some(index))
    }

    pub fn acquire() -> Result<ControllerLock, LockError> {
        let directory = state_dir().map_err(LockError::Other)?;
        match fs::create_dir(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(LockError::Other(format!("lock_directory_failed: {error}")));
            }
        }
        let metadata = fs::symlink_metadata(&directory).map_err(|error| {
            LockError::Other(format!("lock_directory_metadata_failed: {error}"))
        })?;
        if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(LockError::Other("lock_directory_not_regular".into()));
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(directory.join("controller.lock"))
            .map_err(|error| {
                if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32) {
                    LockError::Busy
                } else {
                    LockError::Other(format!("lock_open_failed: {error}"))
                }
            })?;
        let metadata = file
            .metadata()
            .map_err(|error| LockError::Other(format!("lock_file_metadata_failed: {error}")))?;
        if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(LockError::Other("lock_file_not_regular".into()));
        }
        Ok(ControllerLock { _file: file })
    }
}

#[cfg(test)]
mod tests {
    use super::{is_lxss_metadata_key, valid_distribution_id};

    #[test]
    fn running_list_is_one_registered_name_per_line() {
        assert_eq!(
            super::parse_running("\u{feff}Target\r\n  Other Name \r\n\r\n"),
            vec!["Target".to_string(), "Other Name".to_string()]
        );
        assert!(super::parse_running("").is_empty());
    }

    #[test]
    fn failure_tail_keeps_the_last_line_within_bounds() {
        assert_eq!(
            super::failure_tail(
                "wsl_exit_failed: exit status: 1: Traceback (most recent call last):\n  \
                 File \"<stdin>\", line 9, in <module>\nTimeoutError: timed out\n\n"
            ),
            "TimeoutError: timed out"
        );
        assert_eq!(
            super::failure_tail("wsl_deadline_exceeded"),
            "wsl_deadline_exceeded"
        );
        assert_eq!(super::failure_tail(""), "");
        let long = "错".repeat(400);
        assert_eq!(super::failure_tail(&long).chars().count(), 300);
    }

    #[test]
    fn accepts_only_registry_guid_ids() {
        assert!(valid_distribution_id(
            "{01234567-89ab-CDEF-0123-456789abcdef}"
        ));
        for invalid in [
            "WSLProxyLab-Target",
            "01234567-89ab-cdef-0123-456789abcdef",
            "{01234567_89ab-cdef-0123-456789abcdef}",
            "{01234567-89ab-cdef-0123-456789abcdeg}",
            "{01234567-89ab-cdef-0123-456789abcdef} --exec anything",
        ] {
            assert!(!valid_distribution_id(invalid));
        }
    }

    #[test]
    fn ignores_wsl_install_status_metadata_key() {
        assert!(is_lxss_metadata_key("InstallStatus"));
        assert!(is_lxss_metadata_key("installstatus"));
        assert!(!is_lxss_metadata_key(
            "{01234567-89ab-cdef-0123-456789abcdef}"
        ));
        assert!(!is_lxss_metadata_key("UnexpectedMetadata"));
    }
}
