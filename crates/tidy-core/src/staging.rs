//! Shared hashing and read-back verification for one staged member.
//! The caller validates roots and rechecks group reservations before commit.
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Read, Seek},
    path::Path,
};
use tempfile::NamedTempFile;

pub const LIBRARY_MARKER: &str = ".muffin-root";
pub const SNAPSHOT_INDEX: &str = "bootstrap.json";

/// Reject external writes into managed roots and snapshots, including empty
/// descendants. Callers resolve the absolute path and guard against redirects.
/// Internal staging within a library is intentionally a separate operation.
pub fn outside_libraries(dir: &Path) -> Result<()> {
    ensure!(dir.is_absolute(), "目标目录必须为绝对路径");
    for ancestor in dir.ancestors() {
        for marker in [LIBRARY_MARKER, SNAPSHOT_INDEX] {
            match fs::symlink_metadata(ancestor.join(marker)) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
                Ok(_) => anyhow::bail!("不可写入图库或快照"),
            }
        }
    }
    Ok(())
}

pub fn hash_reader(reader: &mut impl Read) -> Result<[u8; 32]> {
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => return Ok(hash.finalize().into()),
            Ok(n) => hash.update(&buffer[..n]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }
    }
}

fn open_regular(path: &Path) -> Result<fs::File> {
    ensure!(
        fs::symlink_metadata(path)?.is_file(),
        "非普通文件 {}",
        path.display()
    );
    let file = fs::File::open(path)?;
    ensure!(file.metadata()?.is_file(), "文件已失效 {}", path.display());
    Ok(file)
}

pub fn hash_path(path: &Path) -> Result<[u8; 32]> {
    hash_reader(&mut open_regular(path)?)
}

// 暂存文件只由创建它的进程管理。支持删除挂起标记的 Windows 文件系统
// 可在进程被强制结束后回收未提交的副本，不用扫描或删除目标里的其他临时文件。
pub struct StagedFile {
    // Taken only by the consuming persist call. On a failed rename we must
    // take ownership back before allowing NamedTempFile's path-based cleanup.
    file: Option<NamedTempFile>,
    #[cfg(windows)]
    delete_pending: bool,
}

#[cfg(windows)]
fn handle_id(file: &fs::File) -> io::Result<(u32, u32, u32)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::GetFileInformationByHandle;
    let mut info = std::mem::MaybeUninit::uninit();
    // SAFETY: the borrowed file stays live and the API initializes info on success.
    let info = unsafe {
        if GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) == 0 {
            return Err(io::Error::last_os_error());
        }
        info.assume_init()
    };
    Ok((
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    ))
}

fn verify_name(file: &NamedTempFile) -> io::Result<()> {
    let meta = fs::symlink_metadata(file.path())?;
    if !meta.is_file() || crate::discovery::is_link(&meta) {
        return Err(io::Error::other("暂存路径已变化"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let expected = file.as_file().metadata()?;
        if (meta.dev(), meta.ino()) != (expected.dev(), expected.ino()) {
            return Err(io::Error::other("暂存文件已被替换"));
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        };
        let by_name = fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(file.path())?;
        if handle_id(&by_name)? != handle_id(file.as_file())? {
            return Err(io::Error::other("暂存文件已被替换"));
        }
    }
    Ok(())
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        let pending = self.is_delete_pending();
        if let Some(file) = &mut self.file {
            // A pending Windows handle already owns deletion. Never unlink
            // a replacement by name if ownership is no longer provable.
            if pending || verify_name(file).is_err() {
                file.disable_cleanup(true);
            }
        }
    }
}

#[cfg(windows)]
fn set_delete_pending(file: &fs::File, delete: bool) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_DISPOSITION_INFO, FileDispositionInfo, SetFileInformationByHandle,
    };
    let info = FILE_DISPOSITION_INFO { DeleteFile: delete };
    // SAFETY: the file owns the live handle and the buffer spans exactly one FILE_DISPOSITION_INFO.
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfo,
            (&info as *const FILE_DISPOSITION_INFO).cast(),
            std::mem::size_of_val(&info) as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

impl StagedFile {
    pub fn new(dir: &Path) -> std::io::Result<Self> {
        let mut builder = tempfile::Builder::new();
        builder.prefix(".mtidy-").suffix(".partial").rand_bytes(12);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::{
                DELETE, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
            };
            let file = builder
                .make_in(dir, |path| {
                    fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .create_new(true)
                        .access_mode(DELETE | FILE_GENERIC_READ | FILE_GENERIC_WRITE)
                        .open(path)
                })
                .or_else(|e| {
                    if matches!(
                        e.kind(),
                        io::ErrorKind::PermissionDenied | io::ErrorKind::Unsupported
                    ) {
                        builder.tempfile_in(dir)
                    } else {
                        Err(e)
                    }
                })?;
            let delete_pending = set_delete_pending(file.as_file(), true).is_ok();
            Ok(Self {
                file: Some(file),
                delete_pending,
            })
        }
        #[cfg(not(windows))]
        {
            Ok(Self {
                file: Some(builder.tempfile_in(dir)?),
            })
        }
    }

    /// For tests that identify the owned stage before a forced process exit.
    pub fn path(&self) -> &Path {
        self.file.as_ref().expect("stage not consumed").path()
    }

    /// Handle access for staging and forced-exit tests. Production callers
    /// should use `stage` to complete the copy and verify the bytes.
    pub fn as_file_mut(&mut self) -> &mut fs::File {
        self.file
            .as_mut()
            .expect("stage not consumed")
            .as_file_mut()
    }

    /// A filesystem without delete-pending support relies on normal drop.
    pub fn is_delete_pending(&self) -> bool {
        #[cfg(windows)]
        {
            self.delete_pending
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    /// Disarm automatic deletion only at the no-clobber commit boundary.
    pub fn persist_noclobber(mut self, dst: &Path) -> std::io::Result<fs::File> {
        let file = self.file.as_ref().expect("stage not consumed");
        #[cfg(windows)]
        if self.delete_pending {
            set_delete_pending(file.as_file(), false)?;
            self.delete_pending = false;
        }
        verify_name(file)?;
        self.file
            .take()
            .expect("stage not consumed")
            .persist_noclobber(dst)
            .map_err(|e| {
                self.file = Some(e.file);
                e.error
            })
    }
}

/// Copy into a new file in the destination directory and verify the actual
/// staged bytes. Errors before publication clean up this stage only.
pub fn stage(src: &Path, dir: &Path, bytes: u64, hash: &[u8; 32]) -> Result<StagedFile> {
    ensure!(bytes != 0, "空文件 {}", src.display());
    let input = open_regular(src)?;
    let meta = input.metadata()?;
    ensure!(meta.len() == bytes, "源文件大小已变化 {}", src.display());
    let mut staged = StagedFile::new(dir)?;
    let temp = staged.as_file_mut();
    // Bound the read even if a camera or another process is still appending.
    let copied = io::copy(&mut input.take(bytes.saturating_add(1)), temp)?;
    ensure!(copied == bytes, "复制长度不匹配 {}", src.display());
    temp.sync_all()?;
    temp.rewind()?;
    ensure!(
        &hash_reader(temp)? == hash,
        "目标校验失败或源已改变 {}",
        src.display()
    );
    filetime::set_file_handle_times(
        temp,
        Some(filetime::FileTime::from_last_access_time(&meta)),
        Some(filetime::FileTime::from_last_modification_time(&meta)),
    )
    .context("无法保留文件时间")?;
    Ok(staged)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_reads_and_interrupts_are_not_end_of_file() {
        struct Chunks(u8);
        impl Read for Chunks {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.0 += 1;
                match self.0 {
                    1 => {
                        buf[0] = b'a';
                        Ok(1)
                    }
                    2 => Err(io::ErrorKind::Interrupted.into()),
                    3 => {
                        buf[..2].copy_from_slice(b"bc");
                        Ok(2)
                    }
                    4 => Ok(0),
                    _ => Err(io::ErrorKind::PermissionDenied.into()),
                }
            }
        }
        // SHA-256("abc") as bytes. No dependency-specific digest types cross
        // the shared boundary.
        assert_eq!(
            hash_reader(&mut Chunks(0)).unwrap(),
            [
                0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae,
                0x22, 0x23, 0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61,
                0xf2, 0x00, 0x15, 0xad,
            ]
        );
        assert!(hash_reader(&mut Chunks(4)).is_err());
    }

    #[test]
    fn stage_rejects_missing_empty_non_regular_truncated_and_replaced_sources() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let src = dir.join("input.jpg");
        let hash = hash_reader(&mut &b"photo"[..]).unwrap();
        assert!(stage(&src, dir, 5, &hash).is_err());
        assert!(stage(dir, dir, 5, &hash).is_err());
        assert!(hash_path(dir).is_err());
        for contents in [&b""[..], b"pho", b"photo!", b"other"] {
            fs::write(&src, contents).unwrap();
            assert!(stage(&src, dir, 5, &hash).is_err());
            assert_eq!(fs::read(&src).unwrap(), contents);
            assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
        }
        fs::write(&src, []).unwrap();
        assert!(stage(&src, dir, 0, &hash_path(&src).unwrap()).is_err());
        assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
    }

    #[test]
    fn verified_stage_preserves_original_bytes_time_and_unrelated_files() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let foreign = dir.join(".mtidy-other.partial");
        let src = dir.join("input.mov");
        let dest = dir.join("export.mov");
        let mut contents = vec![0x21; 2 * 65536 + 1];
        contents[65536] = 0xff;
        fs::write(&src, &contents).unwrap();
        fs::write(&foreign, b"leave alone").unwrap();
        filetime::set_file_mtime(&src, filetime::FileTime::from_unix_time(1_700_000_000, 0))
            .unwrap();
        let expected = fs::metadata(&src).unwrap().modified().unwrap();
        let hash = hash_path(&src).unwrap();
        assert_eq!(hash, hash_reader(&mut contents.as_slice()).unwrap());
        let staged = stage(&src, dir, contents.len() as u64, &hash).unwrap();
        assert!(!dest.exists());
        drop(staged.persist_noclobber(&dest).unwrap());
        assert_eq!(fs::metadata(&dest).unwrap().modified().unwrap(), expected);
        assert_eq!(fs::read(&dest).unwrap(), contents);
        assert_eq!(hash_path(&src).unwrap(), hash);
        assert_eq!(fs::read(&foreign).unwrap(), b"leave alone");
        assert_eq!(fs::read_dir(dir).unwrap().count(), 3);
    }

    #[test]
    fn replaced_stage_is_neither_published_nor_cleaned_by_name() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let src = dir.join("input.jpg");
        let dest = dir.join("output.jpg");
        fs::write(&src, b"source").unwrap();
        let hash = hash_path(&src).unwrap();
        for commit in [false, true] {
            let staged = stage(&src, dir, 6, &hash).unwrap();
            // Exercise the fallback used on volumes without delete-pending.
            #[cfg(windows)]
            let staged = {
                let mut staged = staged;
                if staged.delete_pending {
                    set_delete_pending(staged.as_file_mut(), false).unwrap();
                    staged.delete_pending = false;
                }
                staged
            };
            let name = staged.path().to_owned();
            let moved = dir.join(format!("moved-{commit}"));
            fs::rename(&name, &moved).unwrap();
            fs::write(&name, b"writer").unwrap();
            if commit {
                assert!(staged.persist_noclobber(&dest).is_err());
            } else {
                drop(staged);
            }
            assert!(!dest.exists());
            assert_eq!(fs::read(&name).unwrap(), b"writer");
            assert_eq!(fs::read(&moved).unwrap(), b"source");
        }
    }

    #[test]
    fn intervening_destination_wins_and_only_the_owned_stage_is_reclaimed() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let src = dir.join("input.jpg");
        let dest = dir.join("output.jpg");
        fs::write(&src, b"source").unwrap();
        let hash = hash_path(&src).unwrap();
        let make_stage = || stage(&src, dir, 6, &hash).unwrap();
        drop(make_stage());
        assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
        let staged = make_stage();
        fs::write(&dest, b"first writer").unwrap();
        assert!(staged.persist_noclobber(&dest).is_err());
        assert_eq!(fs::read(&dest).unwrap(), b"first writer");
        assert_eq!(fs::read(&src).unwrap(), b"source");
        assert_eq!(fs::read_dir(dir).unwrap().count(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn input_and_destination_links_are_never_followed() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let src = dir.join("input.jpg");
        let alias = dir.join("link.jpg");
        fs::write(&src, b"source").unwrap();
        std::os::unix::fs::symlink(&src, &alias).unwrap();
        let hash = hash_path(&src).unwrap();
        assert!(hash_path(&alias).is_err());
        assert!(stage(&alias, dir, 6, &hash).is_err());
        assert!(
            stage(&src, dir, 6, &hash)
                .unwrap()
                .persist_noclobber(&alias)
                .is_err()
        );
        assert!(alias.is_symlink());
        assert_eq!(fs::read(&src).unwrap(), b"source");
        assert_eq!(fs::read_dir(dir).unwrap().count(), 2);
    }

    #[cfg(windows)]
    #[test]
    fn locked_source_cannot_be_staged_or_hashed() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let src = dir.join("input.jpg");
        fs::write(&src, b"source").unwrap();
        let hash = hash_path(&src).unwrap();
        let guard = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&src)
            .unwrap();
        assert!(hash_path(&src).is_err());
        assert!(stage(&src, dir, 6, &hash).is_err());
        drop(guard);
        assert_eq!(hash_path(&src).unwrap(), hash);
        assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
    }
}
