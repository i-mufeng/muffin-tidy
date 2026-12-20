//! Identities are handle-derived. The source fingerprint includes change time,
//! while a stage identity must survive a same-volume hard-link operation.
use anyhow::{Result, ensure};
use std::{
    fs::{self, File},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};
use tidy_core::{discovery::is_link, paths::is_direct_path};

fn nanos(stamp: SystemTime) -> i128 {
    stamp
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as i128)
        .unwrap_or_else(|e| -(e.duration().as_nanos() as i128))
}
pub(super) fn stamp_ms(stamp: SystemTime) -> Option<i64> {
    i64::try_from(nanos(stamp).div_euclid(1_000_000)).ok()
}

pub(super) fn directory_id(path: &Path) -> Result<String> {
    ensure!(is_direct_path(path) && path.is_dir(), "来源目录已变化");
    crate::identity(path)
}

fn check_regular(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.is_file() && !is_link(&meta) && is_direct_path(path),
        "文件类型或路径已变化"
    );
    Ok(())
}

pub(super) fn open_source(path: &Path) -> Result<File> {
    check_regular(path)?;
    let mut options = File::options();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    ensure!(
        file.metadata()?.is_file() && !is_link(&file.metadata()?),
        "文件类型已变化"
    );
    Ok(file)
}

#[cfg(windows)]
pub(super) fn attributes(path: &Path) -> Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    };
    check_regular(path)?;
    Ok(File::options()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?)
}

#[cfg(not(windows))]
pub(super) fn attributes(path: &Path) -> Result<File> {
    open_source(path)
}

#[cfg(unix)]
fn info(file: &File) -> Result<(String, String)> {
    use std::os::unix::fs::MetadataExt;
    let m = file.metadata()?;
    Ok((
        format!("{}:{}", m.dev(), m.ino()),
        format!("{}:{}", m.ctime(), m.ctime_nsec()),
    ))
}

#[cfg(windows)]
fn info(file: &File) -> Result<(String, String)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_BASIC_INFO, FileBasicInfo, GetFileInformationByHandle, GetFileInformationByHandleEx,
    };
    let mut info = std::mem::MaybeUninit::uninit();
    let mut basic = FILE_BASIC_INFO::default();
    // SAFETY: the handle remains alive for both calls. The buffers point to
    // the requested Windows structures and are read only on success.
    let info = unsafe {
        if GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        if GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileBasicInfo,
            (&mut basic as *mut FILE_BASIC_INFO).cast(),
            std::mem::size_of_val(&basic) as u32,
        ) == 0
        {
            basic.ChangeTime = 0;
        }
        info.assume_init()
    };
    Ok((
        format!(
            "{}:{}:{}",
            info.dwVolumeSerialNumber, info.nFileIndexHigh, info.nFileIndexLow
        ),
        basic.ChangeTime.to_string(),
    ))
}

pub(super) fn stage_id(file: &File) -> Result<String> {
    let meta = file.metadata()?;
    ensure!(meta.is_file() && !is_link(&meta), "暂存身份不可用");
    Ok(format!(
        "{}:{}",
        info(file)?.0,
        meta.created().map(nanos).unwrap_or_default()
    ))
}
pub(super) fn fingerprint(file: &File, expected: u64) -> Result<String> {
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && !is_link(&meta) && meta.len() == expected,
        "来源长度或类型已变化"
    );
    let (key, change) = info(file)?;
    Ok(format!(
        "{key}:{change}:{}:{}:{expected}",
        meta.created().map(nanos).unwrap_or_default(),
        meta.modified().map(nanos).unwrap_or_default()
    ))
}
