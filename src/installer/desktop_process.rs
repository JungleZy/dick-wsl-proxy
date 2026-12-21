//! Windows retains terminated process objects until their last handle closes.
//! Wait on the original desktop object, then independently check for a new GUI.
use super::same_path;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::time::Duration;
use windows_sys::Win32::Foundation::{
    ERROR_INVALID_PARAMETER, ERROR_NO_MORE_FILES, FILETIME, HANDLE, INVALID_HANDLE_VALUE,
    WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW, WaitForSingleObject,
};

const DESKTOP: &str = "wsl-proxy-desktop.exe";

/// The desktop passes the raw creation FILETIME to both installer processes.
/// A PID alone can be recycled between the hand-off and the worker opening it.
pub fn current_process_creation_time() -> Result<u64, String> {
    // SAFETY: the current process pseudo-handle is valid and not owned.
    creation_time(unsafe { GetCurrentProcess() }).map_err(|e| format!("读取桌面启动时间失败：{e}"))
}

fn creation_time(process: HANDLE) -> io::Result<u64> {
    let mut created = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: four independent writable FILETIME values live for this call.
    if unsafe { GetProcessTimes(process, &mut created, &mut exit, &mut kernel, &mut user) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}

fn open_process(pid: u32) -> Result<Option<OwnedHandle>, String> {
    if pid == 0 {
        return Err("桌面进程 PID 无效".into());
    }
    // SAFETY: request a non-inheritable handle, with no right to end the process.
    let raw = unsafe {
        OpenProcess(
            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
            0,
            pid,
        )
    };
    if raw.is_null() {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
            return Ok(None);
        }
        return Err(format!("无法打开桌面进程（PID {pid}），未安装：{error}"));
    }
    // SAFETY: OpenProcess returned a new handle owned by this function.
    Ok(Some(unsafe { OwnedHandle::from_raw_handle(raw) }))
}

fn exited(process: &OwnedHandle, timeout: Duration) -> Result<bool, String> {
    let millis = timeout.as_millis().min(u128::from(u32::MAX - 1)) as u32;
    // SAFETY: the borrowed handle has SYNCHRONIZE access and outlives the wait.
    match unsafe { WaitForSingleObject(process.as_raw_handle(), millis) } {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        WAIT_FAILED => Err(format!("等待进程退出失败：{}", io::Error::last_os_error())),
        other => Err(format!("等待进程退出返回未知状态 {other}")),
    }
}

fn image_path(process: &OwnedHandle) -> io::Result<PathBuf> {
    let mut buffer = vec![0u16; 32_768];
    let mut length = buffer.len() as u32;
    // SAFETY: pass the actual number of UTF-16 units and request a Win32 path.
    if unsafe {
        QueryFullProcessImageNameW(process.as_raw_handle(), 0, buffer.as_mut_ptr(), &mut length)
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(PathBuf::from(String::from_utf16_lossy(
        &buffer[..length as usize],
    )))
}

fn running_desktop(
    target: &Path,
    pid: u32,
    created: Option<u64>,
) -> Result<Option<OwnedHandle>, String> {
    let Some(process) = open_process(pid)? else {
        return Ok(None);
    };
    if exited(&process, Duration::ZERO)? {
        return Ok(None);
    }
    let matches = (|| -> io::Result<bool> {
        if let Some(stamp) = created
            && creation_time(process.as_raw_handle())? != stamp
        {
            return Ok(false);
        }
        let image = image_path(&process)?;
        Ok(same_path(&image, &target.join(DESKTOP))
            || super::components::desktop_slot(target, &image))
    })();
    match matches {
        Ok(true) => Ok(Some(process)),
        Ok(false) => Ok(None),
        // The process can terminate between the zero-time wait and the query.
        Err(_) if exited(&process, Duration::ZERO)? => Ok(None),
        Err(error) => Err(format!("无法核对桌面进程（PID {pid}），未安装：{error}")),
    }
}

pub(super) fn wait_for_exit(
    target: &Path,
    pid: u32,
    created: Option<u64>,
    timeout: Duration,
) -> Result<(), String> {
    if let Some(process) = running_desktop(target, pid, created)?
        && !exited(&process, timeout)?
    {
        return Err(format!(
            "桌面进程（PID {pid}）在 {} 秒内未退出，未安装。请从托盘退出后重试。",
            timeout.as_secs()
        ));
    }
    Ok(())
}

pub(super) fn assert_gui_closed(target: &Path) -> Result<(), String> {
    // SAFETY: no pointers are passed. Snapshot ownership transfers on success.
    let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if raw == INVALID_HANDLE_VALUE || raw.is_null() {
        return Err(format!("读取进程列表失败：{}", io::Error::last_os_error()));
    }
    let snapshot = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    // SAFETY: the buffer has the advertised size and the snapshot stays open.
    let mut has_entry = unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) };
    while has_entry != 0 {
        let end = entry
            .szExeFile
            .iter()
            .position(|c| *c == 0)
            .unwrap_or(entry.szExeFile.len());
        let pid = entry.th32ProcessID;
        if String::from_utf16_lossy(&entry.szExeFile[..end]).eq_ignore_ascii_case(DESKTOP)
            && running_desktop(target, pid, None)?.is_some()
        {
            return Err(format!(
                "请先显式关闭安装目录中的桌面窗口（PID {pid}），安装器不会杀进程"
            ));
        }
        has_entry = unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) };
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() != Some(ERROR_NO_MORE_FILES as i32) {
        return Err(format!("枚举桌面进程失败：{error}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    #[test]
    fn a_live_desktop_times_out_without_being_killed_and_a_signaled_one_is_done() {
        const CHILD: &str = "WSL_PROXY_TEST_WAIT_FOR_STDIN";
        if std::env::var_os(CHILD).is_some() {
            let mut line = String::new();
            io::stdin().read_line(&mut line).unwrap();
            return;
        }
        let target = std::env::temp_dir().join(format!("desktop-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&target).unwrap();
        let exe = target.join(DESKTOP);
        std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
        let mut child = Command::new(&exe)
            .arg("a_live_desktop_times_out_without_being_killed_and_a_signaled_one_is_done")
            .env(CHILD, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let handle = open_process(pid).unwrap().unwrap();
        let created = creation_time(handle.as_raw_handle()).unwrap();
        let wait = |dir: &Path, stamp: Option<u64>| {
            wait_for_exit(dir, pid, stamp, Duration::from_millis(50))
        };
        assert!(
            wait(&target, Some(created))
                .unwrap_err()
                .contains(&pid.to_string())
        );
        assert!(wait(&target, None).is_err());
        wait(&target, Some(created + 1)).unwrap();
        wait(&target.join("other"), Some(created)).unwrap();
        assert!(assert_gui_closed(&target).is_err());
        assert!(child.try_wait().unwrap().is_none());

        // Child::wait closes the input pipe. Keep our handle open past exit.
        assert!(child.wait().unwrap().success());
        assert!(exited(&handle, Duration::ZERO).unwrap());
        assert!(open_process(pid).unwrap().is_some());
        wait(&target, Some(created)).unwrap();
        wait(&target, None).unwrap();
        assert_gui_closed(&target).unwrap();
        drop(handle);
        drop(child);
        std::fs::remove_file(exe).unwrap();
        std::fs::remove_dir(target).unwrap();
    }
}
