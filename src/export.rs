use crate::media::{MediaFile, MediaType, format::detect_media_type};
use crate::{dedup, logger, paths};
use anyhow::{Context, Result, ensure};
use indicatif::{ProgressBar, ProgressStyle};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Seek};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tempfile::NamedTempFile;
use tracing::{error, info};

#[derive(Default)]
pub struct ExportStats {
    pub exported_img: u64,
    pub exported_vdo: u64,
    pub exported_lpo: u64,
    pub skipped_dedup: u64,
    pub skipped_conflict: u64,
    pub skipped_error: u64,
    pub incomplete_pairs: u64,
}

impl ExportStats {
    pub fn total_exported(&self) -> u64 {
        self.exported_img + self.exported_vdo + self.exported_lpo
    }
    pub fn total_skipped(&self) -> u64 {
        self.skipped_dedup + self.skipped_conflict + self.skipped_error
    }
}

struct Placement {
    path: PathBuf,
    exists: bool,
}

type Slots = BTreeMap<u32, Vec<PathBuf>>;

// Keep generated names in the same index as on-disk names. This allows dry runs
// to reserve names and lets a later import fill in missing Live Photo members.
#[derive(Default)]
struct Planner {
    scanned: HashSet<PathBuf>,
    slots: HashMap<PathBuf, Slots>,
    hashes: HashMap<PathBuf, String>,
}

impl Planner {
    fn index(&mut self, dir: &Path) -> Result<()> {
        if self.scanned.contains(dir) {
            return Ok(());
        }
        if dir.try_exists()? {
            let mut found = HashMap::<PathBuf, Slots>::new();
            for entry in fs::read_dir(dir)? {
                let p = entry?.path();
                let Some((key, seq)) = p
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .and_then(|s| s.rsplit_once('-'))
                else {
                    continue;
                };
                let Ok(seq) = seq.parse::<u32>() else {
                    continue;
                };
                found
                    .entry(dir.join(key.to_ascii_lowercase()))
                    .or_default()
                    .entry(seq)
                    .or_default()
                    .push(p);
            }
            self.slots.extend(found);
        }
        self.scanned.insert(dir.to_owned());
        Ok(())
    }

    fn plan(
        &mut self,
        group: &[&MediaFile],
        target: &Path,
        compare: bool,
    ) -> Result<Vec<Placement>> {
        let main = group[0];
        let dir = target
            .join(main.capture_time.format("%Y").to_string())
            .join(main.capture_time.format("%m").to_string());
        paths::check_dir(&dir)?;
        self.index(&dir)?;
        let prefix = format!(
            "{}-{}",
            main.media_type.prefix(),
            main.capture_time.format("%Y%m%d%H%M%S")
        );
        let slots = self
            .slots
            .entry(dir.join(prefix.to_ascii_lowercase()))
            .or_default();
        let paths = |seq: u32| {
            group
                .iter()
                .map(|f| {
                    let ext = f
                        .source_path
                        .extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or_default()
                        .to_ascii_lowercase();
                    Placement {
                        path: dir.join(format!("{prefix}-{seq:02}.{ext}")),
                        exists: false,
                    }
                })
                .collect::<Vec<_>>()
        };
        let mut partial = None;
        if compare {
            'slot: for (&seq, existing) in slots.iter() {
                let mut plan = paths(seq);
                for p in existing {
                    // Sidecars reserve an otherwise empty sequence but do not invalidate
                    // matching media or prevent repair of its missing companion.
                    if detect_media_type(p).is_none() {
                        continue;
                    }
                    let Some(i) = plan.iter().position(|it| {
                        it.path == *p
                            || (cfg!(windows)
                                && it
                                    .path
                                    .file_name()
                                    .zip(p.file_name())
                                    .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b)))
                    }) else {
                        continue 'slot;
                    };
                    if !self.hashes.contains_key(p) {
                        let meta = fs::symlink_metadata(p)?;
                        if !meta.is_file() || meta.len() != group[i].file_size {
                            continue 'slot;
                        }
                        self.hashes.insert(p.clone(), dedup::compute_hash(p)?);
                    }
                    if self.hashes.get(p) != group[i].file_hash.as_ref() {
                        continue 'slot;
                    }
                    plan[i].path.clone_from(p);
                    plan[i].exists = true;
                }
                if plan.iter().all(|it| it.exists) {
                    return Ok(plan);
                }
                if plan.iter().any(|it| it.exists) {
                    partial.get_or_insert(plan);
                }
            }
        }
        if let Some(plan) = partial {
            return Ok(plan);
        }
        let seq = (1..=9999)
            .find(|n| !slots.contains_key(n))
            .context("同一时间戳序号已用尽")?;
        Ok(paths(seq))
    }

    fn record(&mut self, path: &Path, hash: &str) {
        let (key, seq) = path
            .file_stem()
            .unwrap()
            .to_str()
            .unwrap()
            .rsplit_once('-')
            .unwrap();
        self.slots
            .entry(path.with_file_name(key.to_ascii_lowercase()))
            .or_default()
            .entry(seq.parse().unwrap())
            .or_default()
            .push(path.to_owned());
        self.hashes.insert(path.to_owned(), hash.to_owned());
    }
}

// 暂存文件只由创建它的进程管理。支持删除挂起标记的 Windows 文件系统
// 可在进程被强制结束后回收未提交的副本，不用扫描或删除目标里的其他临时文件。
struct StagedFile {
    file: NamedTempFile,
    #[cfg(windows)]
    delete_pending: bool,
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
    fn new(dir: &Path) -> std::io::Result<Self> {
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
                file,
                delete_pending,
            })
        }
        #[cfg(not(windows))]
        {
            Ok(Self {
                file: builder.tempfile_in(dir)?,
            })
        }
    }

    fn persist_noclobber(self, dst: &Path) -> std::io::Result<fs::File> {
        #[cfg(windows)]
        if self.delete_pending {
            set_delete_pending(self.file.as_file(), false)?;
        }
        self.file.persist_noclobber(dst).map_err(|e| e.error)
    }
}

fn stage(file: &MediaFile, dir: &Path) -> Result<StagedFile> {
    let src = &file.source_path;
    ensure!(
        fs::symlink_metadata(src)?.is_file(),
        "源文件已失效 {}",
        src.display()
    );
    let mut input = File::open(src)?;
    let meta = input.metadata()?;
    ensure!(
        meta.len() == file.file_size,
        "源文件大小已变化 {}",
        src.display()
    );
    let mut staged = StagedFile::new(dir)?;
    let tmp = &mut staged.file;
    let copied = io::copy(&mut input, tmp.as_file_mut())?;
    ensure!(copied == file.file_size, "复制长度不匹配 {}", src.display());
    tmp.as_file().sync_all()?;
    tmp.as_file_mut().rewind()?;
    let digest = dedup::hash_reader(tmp.as_file_mut())?;
    ensure!(
        Some(&digest) == file.file_hash.as_ref(),
        "目标校验失败或源已改变 {}",
        src.display()
    );
    filetime::set_file_handle_times(
        tmp.as_file(),
        Some(filetime::FileTime::from_last_access_time(&meta)),
        Some(filetime::FileTime::from_last_modification_time(&meta)),
    )?;
    Ok(staged)
}

fn require_vacant(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("无法确认目标状态 {}", path.display())),
        Ok(_) => anyhow::bail!("目标已被占用 {}", path.display()),
    }
}

// Recheck all destinations *after* staging. A busy peer must not leave us
// publishing the image alongside a MOV that belongs to somebody else.
fn check_destinations(plan: &[Placement], live: bool) -> Result<()> {
    for dst in plan.iter().filter(|p| !p.exists) {
        require_vacant(&dst.path)?;
    }
    if !live {
        return Ok(());
    }
    const EXTS: &[&str] = &["jpg", "jpeg", "jpe", "heif", "heic", "mov", "mp4"];
    let first = &plan[0].path;
    #[cfg(windows)]
    for ext in EXTS {
        // Normal Windows volumes resolve an existing file regardless of case.
        if !plan.iter().any(|dst| {
            dst.path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case(ext))
        }) {
            require_vacant(&first.with_extension(ext))?;
        }
    }
    #[cfg(not(windows))]
    {
        // Match mixed-case companion names even on case-sensitive filesystems.
        let stem = first.file_stem().context("实况文件缺少主名")?;
        for entry in fs::read_dir(first.parent().context("缺少输出目录")?)? {
            let path = entry?.path();
            if path
                .file_stem()
                .is_some_and(|s| s.eq_ignore_ascii_case(stem))
                && path
                    .extension()
                    .is_some_and(|e| EXTS.iter().any(|ext| e.eq_ignore_ascii_case(ext)))
                && !plan.iter().any(|dst| dst.path == path)
            {
                anyhow::bail!("实况目标已被占用 {}", path.display());
            }
        }
    }
    Ok(())
}

struct Exporter<'a> {
    target: &'a Path,
    dry_run: bool,
    dedup: bool,
    compare: bool,
    seen: HashMap<Vec<&'a str>, Vec<PathBuf>>,
    planner: Planner,
    stats: ExportStats,
}

impl<'a> Exporter<'a> {
    fn verify_skip(&self, member: &MediaFile, dst: &Path, expected: &str) -> Result<()> {
        // A dry-run destination can exist only in the in-memory plan.
        if !self.dry_run {
            ensure!(
                fs::symlink_metadata(dst)?.is_file() && dedup::compute_hash(dst)? == expected,
                "已有目标内容已变化 {}",
                dst.display()
            );
        }
        ensure!(
            dedup::hash_source(member)? == expected,
            "跳过前源文件已变化 {}",
            member.source_path.display()
        );
        Ok(())
    }

    fn export(&mut self, group: &[&'a MediaFile], done: &mut u64) -> Result<()> {
        let key = group
            .iter()
            .map(|file| {
                file.check_version()?;
                file.file_hash.as_deref().context("源文件未通过哈希校验")
            })
            .collect::<Result<Vec<_>>>()?;
        if let Some(previous) = self.seen.get(&key) {
            for ((member, expected), dst) in group.iter().zip(&key).zip(previous) {
                self.verify_skip(member, dst, expected)?;
            }
            info!(src=%group[0].source_path.display(),files=group.len(),"跳过批内重复");
            self.stats.skipped_dedup += group.len() as u64;
            return Ok(());
        }
        let plan = self.planner.plan(group, self.target, self.compare)?;
        let dir = plan[0].path.parent().context("缺少输出目录")?;
        let mut staged = Vec::new();
        if !self.dry_run && plan.iter().any(|it| !it.exists) {
            fs::create_dir_all(dir)?;
            paths::check_dir(dir)?;
            for (member, dst) in group.iter().zip(&plan) {
                if !dst.exists {
                    staged.push(stage(member, dir)?);
                }
            }
        }

        // Recheck the entire group after staging and before any skip or commit.
        for ((member, dst), expected) in group.iter().zip(&plan).zip(&key) {
            if dst.exists {
                self.verify_skip(member, &dst.path, expected)?;
            } else {
                member.check_version()?;
            }
        }
        self.publish(group, plan, staged, key, done)
    }

    fn publish(
        &mut self,
        group: &[&'a MediaFile],
        plan: Vec<Placement>,
        staged: Vec<StagedFile>,
        key: Vec<&'a str>,
        done: &mut u64,
    ) -> Result<()> {
        let dir = plan[0].path.parent().context("缺少输出目录")?;
        if !self.dry_run && !staged.is_empty() {
            paths::check_dir(dir)?;
            check_destinations(&plan, group[0].media_type == MediaType::Lpo)?;
        }
        let mut staged = staged.into_iter();
        for ((member, dst), digest) in group.iter().zip(&plan).zip(&key) {
            if dst.exists {
                self.stats.skipped_conflict += 1;
                info!(dst=%dst.path.display(),"目标已存在相同文件");
            } else {
                if !self.dry_run {
                    paths::check_dir(dir)?;
                    let file = staged.next().context("缺少暂存文件")?;
                    file.persist_noclobber(&dst.path)
                        .with_context(|| format!("无法无覆盖写入 {}", dst.path.display()))?;
                }
                self.planner.record(&dst.path, digest);
                info!(src=%member.source_path.display(),dst=%dst.path.display(),time_source=?member.time_source,"{}",if self.dry_run {"预演导出"} else {"导出文件"});
                match member.media_type {
                    MediaType::Img => self.stats.exported_img += 1,
                    MediaType::Vdo => self.stats.exported_vdo += 1,
                    MediaType::Lpo => self.stats.exported_lpo += 1,
                }
            }
            *done += 1;
        }
        if self.dedup {
            self.seen
                .insert(key, plan.into_iter().map(|it| it.path).collect());
        }
        Ok(())
    }
}

pub fn run(
    files: &[MediaFile],
    target: &Path,
    dry_run: bool,
    no_dedup: bool,
    no_conflict_check: bool,
    show_progress: bool,
) -> Result<ExportStats> {
    let mut exporter = Exporter {
        target,
        dry_run,
        dedup: !no_dedup,
        compare: !no_conflict_check,
        seen: HashMap::new(),
        planner: Planner::default(),
        stats: ExportStats::default(),
    };
    let pb = show_progress.then(|| {
        let bar=Arc::new(ProgressBar::new(files.len() as u64));
        let template="  {spinner:.cyan} [{elapsed_precise}] [{bar:38.cyan/blue}] {pos}/{len} ({percent}%) {msg}";
        bar.set_style(ProgressStyle::with_template(template)
            .unwrap_or_else(|_|ProgressStyle::default_bar()).progress_chars("=>-"));
        bar.enable_steady_tick(Duration::from_millis(80));
        logger::set_progress_bar(bar.clone());
        bar
    });
    let by_path = files
        .iter()
        .map(|file| (&file.source_path, file))
        .collect::<HashMap<_, _>>();
    for file in files {
        let mut group = vec![file];
        if let Some(pair) = &file.live_pair {
            // A pair is always exported once, anchored to the image capture date.
            if detect_media_type(&file.source_path) == Some(MediaType::Vdo) {
                continue;
            }
            group.push(*by_path.get(pair).context("实况成员未找到")?);
        }
        if let Some(bar) = &pb {
            bar.set_message(
                file.source_path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        let mut done = 0;
        if let Err(e) = exporter.export(&group, &mut done) {
            error!(src=%file.source_path.display(),error=%format!("{e:#}"),"导出未完成");
            exporter.stats.skipped_error += group.len() as u64 - done;
            if group.len() > 1 {
                exporter.stats.incomplete_pairs += 1;
            }
        }
        if let Some(bar) = &pb {
            bar.inc(group.len() as u64);
        }
    }
    if let Some(bar) = pb {
        bar.finish_and_clear();
        logger::clear_progress_bar();
    }
    Ok(exporter.stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::{FiltersConfig, LivePhotoConfig},
        scanner,
    };

    #[test]
    fn only_the_owned_stage_is_cleaned_and_a_committed_file_survives() {
        use std::io::Write;
        let temp = tempfile::tempdir().unwrap();
        let foreign = temp.path().join(".mtidy-someone-else.partial");
        fs::write(&foreign, b"foreign").unwrap();
        let mut staged = StagedFile::new(temp.path()).unwrap();
        let name = staged.file.path().file_name().unwrap().to_string_lossy();
        assert!(name.starts_with(".mtidy-") && name.ends_with(".partial"));
        staged.file.write_all(b"saved").unwrap();
        let published = temp.path().join("published.jpg");
        drop(staged.persist_noclobber(&published).unwrap());
        let loser = StagedFile::new(temp.path()).unwrap();
        assert!(loser.persist_noclobber(&published).is_err());
        assert_eq!(fs::read(published).unwrap(), b"saved");
        assert_eq!(fs::read(foreign).unwrap(), b"foreign");
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 2);
    }

    #[cfg(windows)]
    #[test]
    fn forced_stop_reclaims_only_the_new_stages() {
        use std::io::Write;
        use std::process::Command;
        const CHILD_DIR: &str = "MTIDY_TEST_FORCE_STOP_SANDBOX";
        if let Some(dir) = std::env::var_os(CHILD_DIR) {
            let dir = Path::new(&dir);
            let mut first = StagedFile::new(dir).unwrap();
            let mut second = StagedFile::new(dir).unwrap();
            first.file.write_all(b"image").unwrap();
            second.file.write_all(&[5; 65536]).unwrap();
            first.file.as_file().sync_all().unwrap();
            second.file.as_file().sync_all().unwrap();
            // Signal the parent only after both stages exist and are still held open.
            let fallback_count = u8::from(!first.delete_pending) + u8::from(!second.delete_pending);
            File::create_new(dir.join(format!("ready-{fallback_count}"))).unwrap();
            std::thread::sleep(Duration::from_secs(30));
            panic!("parent did not terminate the child");
        }
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let foreign = dir.join(".mtidy-foreign.partial");
        fs::write(&foreign, b"leave intact").unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "export::tests::forced_stop_reclaims_only_the_new_stages",
            ])
            .env(CHILD_DIR, dir)
            .spawn()
            .unwrap();
        let start = std::time::Instant::now();
        let fallback_count = loop {
            if let Some(n) = (0..=2).find(|n| dir.join(format!("ready-{n}")).exists()) {
                break n;
            }
            if let Some(status) = child.try_wait().unwrap() {
                panic!("staging child exited early {status}");
            }
            if start.elapsed() > Duration::from_secs(15) {
                let _ = child.kill();
                let _ = child.wait();
                panic!("child staging timed out");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        // Kill our own child so no Rust destructor can reclaim either open file.
        child.kill().unwrap();
        assert!(!child.wait().unwrap().success());
        assert_eq!(fs::read(&foreign).unwrap(), b"leave intact");
        let stages = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|p| *p != foreign && p.extension().is_some_and(|ext| ext == "partial"))
            .collect::<Vec<_>>();
        assert_eq!(stages.len(), fallback_count);
        assert!(stages.iter().all(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(".mtidy-")
        }));
        eprintln!(
            "forced stop: {} pending, {fallback_count} fallback files",
            2 - fallback_count
        );
    }

    #[test]
    fn an_intervening_writer_blocks_the_entire_staged_group() {
        let root = tempfile::tempdir().unwrap();
        let src = root.path().canonicalize().unwrap().join("input");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("live.jpg"), b"photo").unwrap();
        fs::write(src.join("live.mov"), b"video").unwrap();
        let (mut files, errors) = scanner::scan(
            &src,
            true,
            0,
            false,
            &FiltersConfig::default(),
            &LivePhotoConfig::default(),
        )
        .unwrap();
        assert_eq!(errors, 0);
        dedup::compute_hashes_parallel(&mut files, 1, false).unwrap();
        // Force a planned pair here. Container parsing is covered by scanner fixtures.
        for file in &mut files {
            file.media_type = MediaType::Lpo;
        }
        let group = [&files[0], &files[1]];
        assert!(group.iter().all(|f| f.media_type == MediaType::Lpo));
        for ext in ["mov", "jpg", "JPEG", "jpe", "HEIC", "heiF", "MP4"] {
            let dst = root.path().canonicalize().unwrap().join(ext);
            let mut exporter = Exporter {
                target: &dst,
                dry_run: false,
                dedup: true,
                compare: true,
                seen: HashMap::new(),
                planner: Planner::default(),
                stats: ExportStats::default(),
            };
            let plan = exporter.planner.plan(&group, &dst, true).unwrap();
            let dir = plan[0].path.parent().unwrap().to_owned();
            fs::create_dir_all(&dir).unwrap();
            let staged = group
                .iter()
                .map(|file| stage(file, &dir).unwrap())
                .collect();
            let key = group
                .iter()
                .map(|file| file.file_hash.as_deref().unwrap())
                .collect();
            // Simulate another program winning the race after both copies are verified.
            let occupied = plan[0].path.with_extension(ext);
            fs::write(&occupied, b"third-party").unwrap();
            let mut done = 0;
            assert!(
                exporter
                    .publish(&group, plan, staged, key, &mut done)
                    .is_err()
            );
            assert_eq!(done, 0);
            assert_eq!(exporter.stats.total_exported(), 0);
            assert!(exporter.seen.is_empty());
            assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
            assert_eq!(fs::read(&occupied).unwrap(), b"third-party");
        }
    }

    #[test]
    fn changed_source_cannot_be_skipped_as_duplicate_or_existing() {
        for duplicate in [false, true] {
            for same_stamp in [false, true] {
                let tmp = tempfile::tempdir().unwrap();
                let src = tmp.path().canonicalize().unwrap().join("input");
                let dst = tmp.path().canonicalize().unwrap().join("output");
                fs::create_dir(&src).unwrap();
                if duplicate {
                    fs::write(src.join("a.jpg"), b"hello").unwrap();
                }
                let changed = src.join("b.jpg");
                fs::write(&changed, b"hello").unwrap();
                let (mut files, errors) = scanner::scan(
                    &src,
                    true,
                    0,
                    false,
                    &FiltersConfig::default(),
                    &LivePhotoConfig::default(),
                )
                .unwrap();
                assert_eq!(errors, 0);
                dedup::compute_hashes_parallel(&mut files, 1, false).unwrap();
                if !duplicate {
                    assert_eq!(
                        run(&files, &dst, false, false, false, false)
                            .unwrap()
                            .total_exported(),
                        1
                    );
                }
                if same_stamp {
                    let mtime = files.last().unwrap().modified;
                    fs::write(&changed, b"world").unwrap();
                    filetime::set_file_mtime(&changed, filetime::FileTime::from_system_time(mtime))
                        .unwrap();
                } else {
                    fs::write(&changed, b"world!").unwrap();
                }
                let stats = run(&files, &dst, false, false, false, false).unwrap();
                assert_eq!(
                    (
                        stats.skipped_error,
                        stats.skipped_dedup,
                        stats.skipped_conflict
                    ),
                    (1, 0, 0)
                );
            }
        }
    }
}
