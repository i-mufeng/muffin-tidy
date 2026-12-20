use crate::media::{MediaFile, MediaType, format::detect_media_type};
use crate::{dedup, logger, paths};
use anyhow::{Context, Result, ensure};
use indicatif::{ProgressBar, ProgressStyle};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tidy_core::{
    CopyOutcome, Policy,
    copy::{execute_copy, unchanged_copy},
    plan::{Member, Naming, Options, Planner},
};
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

struct Exporter<'a> {
    target: &'a Path,
    dry_run: bool,
    dedup: bool,
    compare: bool,
    seen: HashMap<Vec<[u8; 32]>, Vec<PathBuf>>,
    planner: Planner,
    stats: ExportStats,
}

impl Exporter<'_> {
    fn export(&mut self, group: &[&MediaFile], done: &mut u64) -> Result<()> {
        self.export_checked(group, done, || Ok(()))
    }

    fn export_checked(
        &mut self,
        group: &[&MediaFile],
        done: &mut u64,
        mut checkpoint: impl FnMut() -> Result<()>,
    ) -> Result<()> {
        let members = group
            .iter()
            .map(|f| {
                f.check_version()?;
                Ok(Member {
                    src: &f.source_path,
                    hash: f.file_hash.context("源文件未通过哈希校验")?,
                    bytes: f.file_size,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let key: Vec<_> = members.iter().map(|m| m.hash).collect();
        let verify_source = |i: usize| -> Result<()> {
            ensure!(
                dedup::hash_source(group[i])? == key[i],
                "跳过前源文件已变化 {}",
                members[i].src.display()
            );
            Ok(())
        };
        if let Some(previous) = self.seen.get(&key) {
            for (i, dst) in previous.iter().enumerate() {
                if !self.dry_run {
                    paths::check_dir(dst.parent().context("缺少目标目录")?)?;
                    unchanged_copy(dst, &key[i])?;
                }
                verify_source(i)?;
            }
            info!(src=%group[0].source_path.display(),files=group.len(),"跳过批内重复");
            self.stats.skipped_dedup += group.len() as u64;
            return Ok(());
        }

        let main = group[0];
        let dir = self
            .target
            .join(main.capture_time.format("%Y").to_string())
            .join(main.capture_time.format("%m").to_string());
        paths::check_dir(&dir)?;
        let plan = self.planner.plan_copy(
            &dir,
            &members,
            Options {
                policy: Policy::Cli017,
                naming: Naming::Archive(&main.media_type, &main.capture_time),
                compare: self.compare,
            },
        )?;
        if !self.dry_run && plan.iter().any(|p| !p.existing) {
            fs::create_dir_all(&dir)?;
            paths::check_dir(&dir)?;
        }
        let result = execute_copy(
            &members,
            &plan,
            main.media_type == MediaType::Lpo,
            self.dry_run,
            || {
                checkpoint()?;
                paths::check_dir(&dir)?;
                group.iter().try_for_each(|m| m.check_version())
            },
            |i, outcome| {
                let member = group[i];
                let dst = &plan[i].dst;
                if outcome == CopyOutcome::Existing {
                    self.stats.skipped_conflict += 1;
                    info!(dst=%dst.display(),"目标已存在相同文件");
                } else {
                    info!(src=%member.source_path.display(),dst=%dst.display(),time_source=?member.time_source,"{}",if self.dry_run {"预演导出"} else {"导出文件"});
                    match member.media_type {
                        MediaType::Img => self.stats.exported_img += 1,
                        MediaType::Vdo => self.stats.exported_vdo += 1,
                        MediaType::Lpo => self.stats.exported_lpo += 1,
                    }
                }
                *done += 1;
            },
        );
        if result.is_err() && !self.dry_run {
            self.planner.invalidate(&dir);
        }
        result?;
        self.planner.record(&members, &plan)?;
        if self.dedup {
            self.seen
                .insert(key, plan.into_iter().map(|p| p.dst).collect());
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
    #[cfg(windows)]
    use std::fs::File;
    use tidy_core::staging::StagedFile;

    #[test]
    fn only_the_owned_stage_is_cleaned_and_a_committed_file_survives() {
        use std::io::Write;
        let temp = tempfile::tempdir().unwrap();
        let foreign = temp.path().join(".mtidy-someone-else.partial");
        fs::write(&foreign, b"foreign").unwrap();
        let mut staged = StagedFile::new(temp.path()).unwrap();
        let name = staged.path().file_name().unwrap().to_string_lossy();
        assert!(name.starts_with(".mtidy-") && name.ends_with(".partial"));
        staged.as_file_mut().write_all(b"saved").unwrap();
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
            first.as_file_mut().write_all(b"image").unwrap();
            second.as_file_mut().write_all(&[5; 65536]).unwrap();
            first.as_file_mut().sync_all().unwrap();
            second.as_file_mut().sync_all().unwrap();
            // Signal the parent only after both stages exist and are still held open.
            let fallback_count =
                u8::from(!first.is_delete_pending()) + u8::from(!second.is_delete_pending());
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
            let time = &group[0].capture_time;
            let dir = dst
                .join(time.format("%Y").to_string())
                .join(time.format("%m").to_string());
            let occupied = dir.join(format!("Lpo-{}-01.{ext}", time.format("%Y%m%d%H%M%S")));
            let mut done = 0;
            let mut checks = 0;
            assert!(
                exporter
                    .export_checked(&group, &mut done, || {
                        checks += 1;
                        if checks == 2 {
                            // Both verified stages exist. A peer wins before publication.
                            assert_eq!(fs::read_dir(&dir)?.count(), 2);
                            fs::write(&occupied, b"third-party")?;
                        }
                        Ok(())
                    })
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
    fn reused_still_changed_during_companion_staging_rejects_the_group() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let src = root.join("src");
        let dst = root.join("dst");
        tidy_fixtures::populate("G04", &src);
        let (mut files, _) = scanner::scan(
            &src,
            true,
            0,
            false,
            &FiltersConfig::default(),
            &LivePhotoConfig::default(),
        )
        .unwrap();
        scanner::pair_live_photos(&mut files, &LivePhotoConfig::default());
        dedup::compute_hashes_parallel(&mut files, 1, false).unwrap();
        let still = files
            .iter()
            .find(|f| f.source_path.ends_with("live.jpg"))
            .unwrap();
        let clip = files
            .iter()
            .find(|f| f.source_path.ends_with("live.mov"))
            .unwrap();
        assert_eq!(still.live_pair.as_ref(), Some(&clip.source_path));
        tidy_fixtures::seed(
            "G04",
            &src,
            &dst,
            &still.capture_time.format("%Y%m%d%H%M%S").to_string(),
        );
        let before = tidy_fixtures::snapshot(&dst);
        let mut exporter = Exporter {
            target: &dst,
            dry_run: false,
            dedup: true,
            compare: true,
            seen: HashMap::new(),
            planner: Planner::default(),
            stats: ExportStats::default(),
        };
        let (mut checks, mut done) = (0, 0);
        let result = exporter.export_checked(&[still, clip], &mut done, || {
            checks += 1;
            if checks == 2 {
                fs::write(&still.source_path, vec![42; still.file_size as usize])?;
                filetime::set_file_mtime(
                    &still.source_path,
                    filetime::FileTime::from_system_time(still.modified),
                )?;
                still.check_version()?;
            }
            Ok(())
        });
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("跳过前源文件已变化")
        );
        assert_eq!(done, 0);
        assert!(exporter.seen.is_empty());
        assert_eq!(before, tidy_fixtures::snapshot(&dst));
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
