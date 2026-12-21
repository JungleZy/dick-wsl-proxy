//! Host counters and admission checks use the volume containing this VM.
use std::{os::windows::ffi::OsStrExt, path::Path};
use windows_sys::Win32::{
    Foundation::FILETIME,
    Storage::FileSystem::GetDiskFreeSpaceExW,
    System::{
        SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX},
        Threading::GetSystemTimes,
    },
};

pub const GIB: u64 = 1 << 30;

#[derive(Default, Clone, Copy)]
pub struct Cpu {
    pub total: u64,
    pub idle: u64,
}
impl Cpu {
    pub fn percent(self, previous: Self) -> Option<u64> {
        let ticks = self.total.checked_sub(previous.total)?;
        let idle = self.idle.checked_sub(previous.idle)?;
        let busy = ticks.checked_sub(idle)?;
        busy.checked_mul(100)?.checked_div(ticks)
    }
}

fn ticks() -> Option<Cpu> {
    let mut idle = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: all three output pointers refer to distinct FILETIMEs.
    if unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } == 0 {
        return None;
    }
    let n = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    Some(Cpu {
        total: n(kernel) + n(user),
        idle: n(idle),
    })
}

pub fn volume(path: &Path) -> Option<(u64, u64)> {
    let dir = path.ancestors().find(|p| p.is_dir())?;
    let name: Vec<_> = dir.as_os_str().encode_wide().chain([0]).collect();
    let (mut free, mut total) = (0, 0);
    // SAFETY: name is terminated and the two outputs are writable for the call.
    (unsafe { GetDiskFreeSpaceExW(name.as_ptr(), &mut free, &mut total, std::ptr::null_mut()) }
        != 0)
        .then_some((free, total))
}

#[derive(Default, Clone, Copy)]
pub struct Host {
    pub cpu: Option<u64>,
    pub memory: Option<(u64, u64)>,
    last: Option<Cpu>,
}
impl Host {
    pub fn sample(self) -> Self {
        let mut status = MEMORYSTATUSEX {
            dwLength: size_of::<MEMORYSTATUSEX>() as _,
            ..Default::default()
        };
        // SAFETY: the output buffer includes the required structure size.
        let memory = (unsafe { GlobalMemoryStatusEx(&mut status) } != 0)
            .then_some((status.ullAvailPhys, status.ullTotalPhys));
        let last = ticks();
        Self {
            memory,
            last,
            cpu: last.zip(self.last).and_then(|(new, old)| new.percent(old)),
        }
    }
}

// Allow room for the host and for growth of the dynamic disk. Do this again
// for each queued boot, after the previous VM has actually started.
pub fn preflight(root: &Path, memory_gb: u8) -> Result<(), String> {
    let free = Host::default().sample().memory.map(|m| m.0);
    admit(free, volume(root).map(|v| v.0), memory_gb)
}
pub fn boot_memory(memory_gb: u8) -> u64 {
    (u64::from(memory_gb) + 1) * GIB
}
fn admit(free: Option<u64>, disk: Option<u64>, memory_gb: u8) -> Result<(), String> {
    if free.ok_or("vm_resource_unavailable")? < boot_memory(memory_gb) {
        return Err("vm_memory_low".into());
    }
    if disk.ok_or("vm_resource_unavailable")? < GIB {
        return Err("vm_disk_low".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn admission_is_per_boot_and_missing_values_are_not_success() {
        assert!(admit(Some(5 * GIB), Some(GIB), 4).is_ok());
        assert_eq!(
            admit(Some(5 * GIB - 1), Some(GIB), 4).unwrap_err(),
            "vm_memory_low"
        );
        assert_eq!(
            admit(Some(8 * GIB), Some(GIB - 1), 4).unwrap_err(),
            "vm_disk_low"
        );
        assert!(admit(Some(8 * GIB), None, 4).is_err());
        assert!(admit(None, Some(8 * GIB), 4).is_err());
    }
    #[test]
    fn counters_require_two_compatible_samples() {
        let old = Cpu {
            total: 100,
            idle: 50,
        };
        let new = Cpu {
            total: 200,
            idle: 70,
        };
        assert_eq!(new.percent(old), Some(80));
        assert_eq!(old.percent(new), None);
        assert_eq!(old.percent(old), None);
        assert!(Host::default().sample().memory.is_some());
        assert!(volume(&std::env::current_dir().unwrap()).is_some());
    }
}
