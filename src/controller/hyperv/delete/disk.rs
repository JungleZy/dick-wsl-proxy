//! Offline VHDX operations. Never mount a guest filesystem on the host.
use super::host::{
    Error::{Disk, Identity, InUse},
    Result,
};
use std::{
    ffi::OsString,
    mem::{align_of, offset_of, size_of, size_of_val},
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    ptr,
};
use uuid::Uuid;
use windows_sys::Win32::Storage::Vhd::*;

const FIXED: u32 = 2;
const DYNAMIC: u32 = 3;
const DIFFERENCING: u32 = 4;

struct VirtualDisk(OwnedHandle);

impl VirtualDisk {
    fn open(path: &Path) -> Result<Self> {
        Self::access(path, true)
    }

    fn access(path: &Path, read_only: bool) -> Result<Self> {
        let path: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
        let storage = VIRTUAL_STORAGE_TYPE {
            DeviceId: VIRTUAL_STORAGE_TYPE_DEVICE_UNKNOWN,
            VendorId: VIRTUAL_STORAGE_TYPE_VENDOR_MICROSOFT,
        };
        let params = OPEN_VIRTUAL_DISK_PARAMETERS {
            Version: OPEN_VIRTUAL_DISK_VERSION_2,
            Anonymous: OPEN_VIRTUAL_DISK_PARAMETERS_0 {
                Version2: OPEN_VIRTUAL_DISK_PARAMETERS_0_1 {
                    GetInfoOnly: read_only.into(),
                    ReadOnly: read_only.into(),
                    ..Default::default()
                },
            },
        };
        let mut handle = ptr::null_mut();
        // SAFETY: path is terminated, inputs live through the call, and on
        // success the returned handle is ours to close with CloseHandle.
        unsafe {
            if OpenVirtualDisk(
                &storage,
                path.as_ptr(),
                VIRTUAL_DISK_ACCESS_NONE,
                OPEN_VIRTUAL_DISK_FLAG_NONE,
                &params,
                &mut handle,
            ) != 0
            {
                return Err(Disk);
            }
            Ok(Self(OwnedHandle::from_raw_handle(handle)))
        }
    }

    fn query(&self, version: GET_VIRTUAL_DISK_INFO_VERSION, buf: &mut [u64]) -> Result<()> {
        const {
            assert!(align_of::<u64>() >= align_of::<GET_VIRTUAL_DISK_INFO>());
        }
        assert!(size_of_val(buf) >= size_of::<GET_VIRTUAL_DISK_INFO>());
        let mut len = size_of_val(buf) as u32;
        let info = buf.as_mut_ptr().cast::<GET_VIRTUAL_DISK_INFO>();
        // SAFETY: capacity and alignment checked above. The initialized
        // buffer also backs the flexible WCHAR array for parent locations.
        let error = unsafe {
            (*info).Version = version;
            GetVirtualDiskInformation(self.0.as_raw_handle(), &mut len, info, ptr::null_mut())
        };
        if error != 0 {
            return Err(Disk);
        }
        Ok(())
    }

    fn info(&self, version: GET_VIRTUAL_DISK_INFO_VERSION) -> Result<GET_VIRTUAL_DISK_INFO_0> {
        let mut buf = [0_u64; size_of::<GET_VIRTUAL_DISK_INFO>().div_ceil(8)];
        self.query(version, &mut buf)?;
        // SAFETY: query filled the selected variant in this aligned buffer.
        Ok(unsafe { (*buf.as_ptr().cast::<GET_VIRTUAL_DISK_INFO>()).Anonymous })
    }

    fn subtype(&self) -> Result<u32> {
        // SAFETY: read only the field selected by the successful query.
        Ok(unsafe {
            self.info(GET_VIRTUAL_DISK_INFO_PROVIDER_SUBTYPE)?
                .ProviderSubtype
        })
    }
}

pub(in super::super) fn private_id(path: &Path) -> Result<Uuid> {
    let disk = VirtualDisk::open(path)?;
    private(&disk)
}

fn private(disk: &VirtualDisk) -> Result<Uuid> {
    // SAFETY: each union field is selected by the corresponding info version.
    let id = unsafe {
        if disk
            .info(GET_VIRTUAL_DISK_INFO_VIRTUAL_STORAGE_TYPE)?
            .VirtualStorageType
            .DeviceId
            != VIRTUAL_STORAGE_TYPE_DEVICE_VHDX
            || disk.subtype()? != DYNAMIC
        {
            return Err(Identity);
        }
        if disk.info(GET_VIRTUAL_DISK_INFO_IS_LOADED)?.IsLoaded != 0 {
            return Err(InUse);
        }
        // This is Get-VHD's DiskIdentifier, not the changing file identifier.
        disk.info(GET_VIRTUAL_DISK_INFO_VIRTUAL_DISK_ID)?
            .VirtualDiskId
    };
    Ok(Uuid::from_fields(id.data1, id.data2, id.data3, &id.data4))
}

fn capacity(disk: &VirtualDisk) -> Result<u64> {
    // SAFETY: the matching query initializes the Size variant.
    Ok(unsafe { disk.info(GET_VIRTUAL_DISK_INFO_SIZE)?.Size.VirtualSize })
}

pub(in super::super) fn size(path: &Path) -> Result<u64> {
    capacity(&VirtualDisk::open(path)?)
}

pub(in super::super) fn expand(path: &Path, id: Uuid, from: u64, to: u64) -> Result<()> {
    let disk = VirtualDisk::access(path, false)?;
    if private(&disk)? != id || capacity(&disk)? != from || to <= from {
        return Err(Identity);
    }
    let args = RESIZE_VIRTUAL_DISK_PARAMETERS {
        Version: RESIZE_VIRTUAL_DISK_VERSION_1,
        Anonymous: RESIZE_VIRTUAL_DISK_PARAMETERS_0 {
            Version1: RESIZE_VIRTUAL_DISK_PARAMETERS_0_0 { NewSize: to },
        },
    };
    // SAFETY: synchronous expansion of the validated open disk. No shrink flags.
    if unsafe {
        ResizeVirtualDisk(
            disk.0.as_raw_handle(),
            RESIZE_VIRTUAL_DISK_FLAG_NONE,
            &args,
            ptr::null(),
        )
    } != 0
        || capacity(&disk)? != to
        || private(&disk)? != id
    {
        return Err(Disk);
    }
    Ok(())
}

pub(in super::super) fn fresh_id(path: &Path) -> Result<Uuid> {
    let disk = VirtualDisk::access(path, false)?;
    let old = private(&disk)?;
    let id = Uuid::new_v4();
    let args = SET_VIRTUAL_DISK_INFO {
        Version: SET_VIRTUAL_DISK_INFO_VIRTUAL_DISK_ID,
        Anonymous: SET_VIRTUAL_DISK_INFO_0 {
            VirtualDiskId: windows_sys::core::GUID::from_u128(id.as_u128()),
        },
    };
    // SAFETY: only called on the new, unpublished destination of a copy.
    if unsafe { SetVirtualDiskInformation(disk.0.as_raw_handle(), &args) } != 0
        || private(&disk)? != id
        || id == old
    {
        return Err(Disk);
    }
    Ok(id)
}

pub(super) fn parent(path: &Path) -> Result<Option<PathBuf>> {
    let disk = VirtualDisk::open(path)?;
    match disk.subtype()? {
        FIXED | DYNAMIC => return Ok(None),
        DIFFERENCING => {}
        _ => return Err(Disk),
    }
    // The final WCHAR[1] in the SDK is the beginning of a variable-size field.
    const OFFSET: usize = offset_of!(
        GET_VIRTUAL_DISK_INFO,
        Anonymous.ParentLocation.ParentLocationBuffer
    );
    const UNITS: usize = 32768;
    let mut buf = vec![0_u64; (OFFSET + 2 * UNITS).div_ceil(8)];
    disk.query(GET_VIRTUAL_DISK_INFO_PARENT_LOCATION, &mut buf)?;
    // SAFETY: this query populated ParentLocation. The whole allocation
    // starting at the aligned first WCHAR has room for at least UNITS.
    let chars = unsafe {
        if (*buf.as_ptr().cast::<GET_VIRTUAL_DISK_INFO>())
            .Anonymous
            .ParentLocation
            .ParentResolved
            == 0
        {
            return Err(Disk);
        }
        std::slice::from_raw_parts(buf.as_ptr().byte_add(OFFSET).cast::<u16>(), UNITS)
    };
    let end = chars.iter().position(|&c| c == 0).ok_or(Disk)?;
    let parent = PathBuf::from(OsString::from_wide(&chars[..end]));
    if !parent.is_absolute() {
        return Err(Disk);
    }
    Ok(Some(parent))
}
