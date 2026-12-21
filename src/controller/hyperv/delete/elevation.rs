//! Elevate this exact controller for the Hyper-V operations. The child can
//! only act on an enrolled VM while the initiating process holds both locks.
use super::{
    Entry, IDENTITY, INCOMPLETE, REG, Registration, Target, catalog, check_path,
    check_registration, desktop,
    host::{self, Error, Result as HostResult},
    provider::Provider,
};
use std::{
    ffi::OsString,
    fs::{self, File},
    io,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
};
use windows_sys::Win32::{
    Foundation::{ERROR_CANCELLED, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::{
        Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
        Threading::{
            GetExitCodeProcess, INFINITE, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
            PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW, WaitForSingleObject,
        },
    },
    UI::{
        Shell::{
            SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
            ShellExecuteExW,
        },
        WindowsAndMessaging::SW_HIDE,
    },
};

const FAILED: &str = "vm_delete_failed";

fn parameters(entry: &Entry, run: Option<&str>, owner: u32) -> Result<String, String> {
    let root = entry.target.root.to_str().ok_or(IDENTITY)?;
    // ShellExecuteExW receives a single Windows argument string. The only
    // quoted argument is a local directory, never a shell command.
    if root.contains(['"', '\0'])
        || root.ends_with(['\\', '/'])
        || run.is_some_and(|s| !desktop::run_id(s))
        || (entry.slot == 0 && entry.spec.name != desktop::NAME)
        || (entry.slot != 0 && entry.spec.validate().is_err())
    {
        return Err(IDENTITY.into());
    }
    let id = host::guid(&entry.target.vm_id).map_err(|_| IDENTITY)?;
    let session = run
        .map(|s| format!(" --expected-run {s}"))
        .unwrap_or_default();
    Ok(format!(
        "hyperv --root \"{root}\" --expected-vm {id}{session} delete-host {owner} {} {}",
        entry.slot, entry.spec.name
    ))
}

pub(in super::super) fn spawn(args: &str) -> Result<OwnedHandle, String> {
    let exe = std::env::current_exe().map_err(|_| FAILED)?;
    let exe = wsl_proxyctl::paths::program_dir()?.join(exe.file_name().ok_or(FAILED)?);
    let exe: Vec<_> = exe.as_os_str().encode_wide().chain([0]).collect();
    let cwd: Vec<_> = crate::host::system_directory()?
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect();
    let args: Vec<_> = args.encode_utf16().chain([0]).collect();
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        lpVerb: windows_sys::w!("runas"),
        lpFile: exe.as_ptr(),
        lpDirectory: cwd.as_ptr(),
        lpParameters: args.as_ptr(),
        nShow: SW_HIDE,
        ..Default::default()
    };
    // SAFETY: the UTF-16 buffers live through ShellExecuteExW. Balance each
    // successful COM initialization and own the requested process handle.
    unsafe {
        if CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32) < 0 {
            return Err(FAILED.into());
        }
        let started = ShellExecuteExW(&mut info);
        let error = io::Error::last_os_error();
        CoUninitialize();
        if started == 0 {
            return Err(if error.raw_os_error() == Some(ERROR_CANCELLED as i32) {
                "uac_cancelled"
            } else {
                FAILED
            }
            .into());
        }
        if info.hProcess.is_null() {
            return Err(FAILED.into());
        }
        Ok(OwnedHandle::from_raw_handle(info.hProcess))
    }
}

pub(in super::super) fn exit_code(
    process: &OwnedHandle,
    timeout: u32,
) -> Result<Option<u32>, String> {
    // SAFETY: process holds a live handle for both calls.
    unsafe {
        let mut code = 0;
        match WaitForSingleObject(process.as_raw_handle(), timeout) {
            WAIT_TIMEOUT => Ok(None),
            WAIT_OBJECT_0 if GetExitCodeProcess(process.as_raw_handle(), &mut code) != 0 => {
                Ok(Some(code))
            }
            _ => Err(FAILED.into()),
        }
    }
}
pub(in super::super) fn launch(args: &str) -> Result<u32, String> {
    exit_code(&spawn(args)?, INFINITE)?.ok_or_else(|| FAILED.into())
}

pub(super) fn unregister(entry: &Entry, run: Option<&str>) -> Result<(), String> {
    let code = launch(&parameters(entry, run, std::process::id())?)?;
    if code == 0 {
        return Ok(());
    }
    let reason = [
        (Error::InUse, "vm_delete_in_use"),
        (Error::Identity, IDENTITY),
        (Error::Incomplete, INCOMPLETE),
        (Error::Provider, "vm_delete_provider"),
        (Error::Disk, "vm_delete_disk"),
        (Error::RemoveVm, "vm_delete_machine"),
        (Error::RemoveSwitch, "vm_delete_switch"),
        (Error::Timeout, "vm_delete_timeout"),
    ]
    .into_iter()
    .find(|(err, _)| *err as u32 == code);
    Err(reason.map_or(FAILED, |(_, reason)| reason).into())
}

pub(in super::super) fn initiator(pid: u32) -> Result<OwnedHandle, ()> {
    identify(pid).map_err(|_| ())
}
fn identify(pid: u32) -> HostResult<OwnedHandle> {
    if pid == std::process::id() {
        return Err(Error::Identity);
    }
    let mut path = vec![0; 32768];
    let mut len = path.len() as u32;
    // SAFETY: hold the process object across all checks, even if its PID is
    // later reused. The buffer length is in WCHARs.
    let process = unsafe {
        let handle = OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        );
        if handle.is_null() {
            return Err(Error::Identity);
        }
        let process = OwnedHandle::from_raw_handle(handle);
        if QueryFullProcessImageNameW(handle, 0, path.as_mut_ptr(), &mut len) == 0 {
            return Err(Error::Identity);
        }
        process
    };
    let owner = PathBuf::from(OsString::from_wide(&path[..len as usize]));
    let current = std::env::current_exe().map_err(|_| Error::Identity)?;
    if fs::canonicalize(owner).map_err(|_| Error::Identity)?
        != fs::canonicalize(current).map_err(|_| Error::Identity)?
    {
        return Err(Error::Identity);
    }
    Ok(process)
}

pub(in super::super) fn locked(path: &Path) -> bool {
    let Ok(file) = File::open(path) else {
        return false;
    };
    matches!(file.try_lock_shared(), Err(fs::TryLockError::WouldBlock))
}

fn run_elevated(
    target: Target,
    run: Option<&str>,
    pid: u32,
    slot: u8,
    name: &str,
) -> HostResult<()> {
    if !crate::host::elevated() {
        return Err(Error::Provider);
    }
    let owner = identify(pid)?;
    let pool_lock = catalog::pool()
        .map_err(|_| Error::Identity)?
        .join("create.lock");
    check_path(&pool_lock).map_err(|_| Error::Identity)?;
    let entry = catalog::catalog()
        .map_err(|_| Error::Identity)?
        .into_iter()
        .find(|e| e.target == target && e.slot == slot && e.spec.name == name)
        .ok_or(Error::Identity)?;
    let guard = || {
        // SAFETY: owner remains open until the elevated operation finishes.
        if unsafe { WaitForSingleObject(owner.as_raw_handle(), 0) } != WAIT_TIMEOUT
            || !locked(&pool_lock)
            || !locked(&target.root.join("hyperv.lock"))
        {
            return Err(Error::Incomplete);
        }
        catalog::check_location(&target.root).map_err(|_| Error::Identity)?;
        let current = target.registered().map_err(|_| Error::Identity)?;
        if current.spec != entry.spec || current.slot != slot {
            return Err(Error::Identity);
        }
        let path = target.root.join(REG);
        check_path(&path).map_err(|_| Error::Identity)?;
        let reg: Registration =
            serde_json::from_slice(&fs::read(path).map_err(|_| Error::Identity)?)
                .map_err(|_| Error::Identity)?;
        check_registration(&entry, &reg, run).map_err(|_| Error::Identity)
    };
    guard()?;
    host::remove(&mut Provider::connect()?, &entry, run, guard)
}

pub(in super::super) fn elevated(
    target: Target,
    run: Option<&str>,
    owner: u32,
    slot: u8,
    name: &str,
) -> u8 {
    run_elevated(target, run, owner, slot, name).map_or_else(|err| err as u8, |()| 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cli, Command, controller::hyperv::Action};
    use clap::Parser;
    use uuid::Uuid;

    #[test]
    fn elevation_passes_one_local_path_and_pins_the_requested_session() {
        let id = Uuid::new_v4();
        let mut entry = Entry::legacy(Target {
            root: PathBuf::from(r"D:\本机 ' lab & more\test"),
            vm_id: id.to_string(),
        });
        for run in [None, Some("abcd12345678")] {
            let args = parameters(&entry, run, 500).unwrap();
            let quoted = format!(r#""{}""#, entry.target.root.display());
            let (prefix, suffix) = args.split_once(&quoted).unwrap();
            let command = Cli::try_parse_from(
                ["wsl-proxyctl"]
                    .into_iter()
                    .chain(prefix.split_whitespace())
                    .chain([entry.target.root.to_str().unwrap()])
                    .chain(suffix.split_whitespace()),
            )
            .unwrap()
            .command;
            let Command::Hyperv(request) = command else {
                panic!("not a Hyper-V request")
            };
            assert_eq!(request.root, entry.target.root);
            assert_eq!(request.expected_vm, Some(id));
            assert_eq!(request.expected_run.as_deref(), run);
            assert!(
                matches!(request.action, Action::DeleteHost { owner: 500, slot: 0, name } if name == desktop::NAME)
            );
        }
        assert!(parameters(&entry, Some("bad run"), 500).is_err());
        entry.target.root = PathBuf::from("D:\\lab\" --other");
        assert!(parameters(&entry, None, 500).is_err());
    }

    #[test]
    fn guard_requires_an_exclusive_lock_held_by_another_handle() {
        let path = std::env::temp_dir().join(format!("delete-{}.lock", Uuid::new_v4()));
        let lock = File::create_new(&path).unwrap();
        assert!(!locked(&path));
        lock.try_lock().unwrap();
        assert!(locked(&path));
        drop(lock);
        assert!(!locked(&path));
        fs::remove_file(path).unwrap();
        assert!(initiator(std::process::id()).is_err());
    }
}
