//! A directory name or a volume serial is not a physical disk identity.
//! Multi-extent, virtual or unresolved stacks are deliberately left uncredited.
use std::path::Path;

pub(super) fn independent(media: &Path, repo: &Path) -> bool {
    matches!((physical(media),physical(repo)), (Some(a),Some(b)) if a!=b)
}

// Separate partitions on one disk have distinct free-space budgets, while
// sharing a single failure domain. Combine budgets only on the same volume
// or where the volume identity is unavailable.
pub(super) fn shares_space(a: &Path, b: &Path) -> bool {
    !matches!((mounted(a),mounted(b)), (Some(x),Some(y)) if x!=y)
}

#[cfg(unix)]
fn mounted(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    Some(std::fs::metadata(path).ok()?.dev())
}

#[cfg(not(any(windows, unix)))]
fn mounted(_path: &Path) -> Option<u64> {
    None
}

#[cfg(windows)]
fn mounted(path: &Path) -> Option<std::ffi::OsString> {
    use std::{
        ffi::OsString,
        os::windows::ffi::{OsStrExt, OsStringExt},
    };
    use windows_sys::Win32::Storage::FileSystem::{
        GetVolumeNameForVolumeMountPointW, GetVolumePathNameW,
    };
    let wide: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut mount = vec![0u16; 32768];
    let mut volume = [0u16; 64];
    // SAFETY: Both buffers are writable for the lengths supplied. The file
    // name is NUL-terminated, and we only use successful API results.
    unsafe {
        if GetVolumePathNameW(wide.as_ptr(), mount.as_mut_ptr(), mount.len() as u32) == 0
            || GetVolumeNameForVolumeMountPointW(
                mount.as_ptr(),
                volume.as_mut_ptr(),
                volume.len() as u32,
            ) == 0
        {
            return None;
        }
    }
    let n = volume.iter().position(|v| *v == 0)?;
    let volume = OsString::from_wide(volume[..n].strip_suffix(&[b'\\' as u16])?);
    Some(volume)
}

#[cfg(windows)]
fn physical(path: &Path) -> Option<u32> {
    use std::{
        fs::OpenOptions,
        mem::size_of,
        os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
        ptr::{null, null_mut},
    };
    use windows_sys::Win32::{
        Storage::FileSystem::IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,
        System::{IO::DeviceIoControl, Ioctl::VOLUME_DISK_EXTENTS},
    };
    let handle = OpenOptions::new()
        .access_mode(0)
        .open(mounted(path)?)
        .ok()?;
    let mut extents = VOLUME_DISK_EXTENTS::default();
    let mut bytes = 0;
    let len = size_of::<VOLUME_DISK_EXTENTS>() as u32;
    // SAFETY: Synchronous IOCTL on an open volume. A short or multi-extent
    // response is not evidence of an independent physical drive.
    let ok = unsafe {
        DeviceIoControl(
            handle.as_raw_handle(),
            IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,
            null(),
            0,
            (&raw mut extents).cast(),
            len,
            &mut bytes,
            null_mut(),
        )
    };
    (ok != 0 && bytes >= len && extents.NumberOfDiskExtents == 1)
        .then_some(extents.Extents[0].DiskNumber)
}

#[cfg(target_os = "linux")]
fn physical(path: &Path) -> Option<std::path::PathBuf> {
    use std::{fs, os::unix::fs::MetadataExt};
    let dev = fs::metadata(path).ok()?.dev();
    let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & 0xfffff000);
    let minor = (dev & 0xff) | ((dev >> 12) & 0xffffff00);
    let mut device = fs::canonicalize(format!("/sys/dev/block/{major}:{minor}")).ok()?;
    if device.starts_with("/sys/devices/virtual") {
        return None;
    }
    if device.join("partition").is_file() {
        device.pop();
    }
    device.join("device").exists().then_some(device)
}

#[cfg(not(any(windows, target_os = "linux")))]
fn physical(_path: &Path) -> Option<u32> {
    None
}
