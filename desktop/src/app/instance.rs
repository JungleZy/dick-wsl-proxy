//! One tray and one desktop per interactive Windows session, including older
//! consoles which used separate names for each deployment mode.

use std::io;
use std::ptr::null;
use std::time::Duration;

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
use windows_sys::Win32::System::Threading::CreateMutexW;

// All builds take the ordinary desktop name first. Keep the other handles
// alive too, so older executables started directly cannot open a second UI.
const NAMES: [&str; 3] = [
    r"Local\WSLProxyLabDesktop",
    r"Local\WSLProxyLabAttachedDesktop",
    r"Local\WSLProxyLabFleetDesktop",
];

pub(crate) struct Guard(HANDLE);

impl Drop for Guard {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

fn reserve(names: &[&str]) -> io::Result<Option<Vec<Guard>>> {
    let mut guards = Vec::with_capacity(names.len());
    for name in names {
        let wide: Vec<_> = name.encode_utf16().chain([0]).collect();
        // SAFETY: NUL-terminated string, no security descriptor or initial owner.
        let handle = unsafe { CreateMutexW(null(), 0, wide.as_ptr()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let already_open = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        let guard = Guard(handle);
        if already_open {
            // Drop *all* handles before waiting for activation, including any
            // compatibility names reserved before the collision.
            return Ok(None);
        }
        guards.push(guard);
    }
    Ok(Some(guards))
}

pub(crate) fn acquire(to_tray: bool) -> Option<Vec<Guard>> {
    match reserve(&NAMES) {
        Ok(Some(guards)) => Some(guards),
        Ok(None) => {
            if !to_tray {
                // A shortcut can race a login launch while GPUI is opening.
                for _ in 0..100 {
                    if super::tray::activate_running_instance() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            None
        }
        Err(error) => {
            super::integrity::alert(
                "WSL Proxy 无法启动",
                &format!("无法检查桌面程序是否已运行。\n{error}"),
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_legacy_name_blocks_both_ways_and_partial_reservations_are_released() {
        // Exercise the kernel objects without touching an installed console.
        let labels = NAMES.map(|name| format!("{name}-test-{}", std::process::id()));
        let names = labels.each_ref().map(String::as_str);
        for name in names {
            let prior = reserve(&[name]).unwrap().unwrap();
            assert!(reserve(&names).unwrap().is_none());
            drop(prior);
            let unified = reserve(&names).unwrap().unwrap();
            assert!(reserve(&[name]).unwrap().is_none());
            assert!(reserve(&names).unwrap().is_none());
            drop(unified);
        }
    }
}
