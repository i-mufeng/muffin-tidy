//! Conservative estimates before taking a cut. The media stage is released
//! before full readback, so its peak is one copy, plus manifests and margin.
use super::*;
use std::fs;
const MIB: u64 = 1024 * 1024;

#[derive(Clone, Copy)]
pub(super) struct Budget {
    pub media: u64,
    index: u64,
    repository: u64,
}
impl Budget {
    fn estimate(bytes: u64, files: u64, database: u64, delta: u64, verify: bool) -> Self {
        // Allow for directory entries, SQLite/WAL growth, escaped JSONL,
        // bootstraps, and packs that cannot compress further.
        let metadata = database
            .saturating_mul(6)
            .saturating_add(files.saturating_mul(8192));
        Self {
            media: bytes.saturating_add(metadata).saturating_add(128 * MIB),
            index: (32 * MIB).saturating_add(files.saturating_mul(1024)),
            repository: if verify {
                0
            } else {
                delta.saturating_add(delta / 32).saturating_add(64 * MIB)
            },
        }
    }

    pub fn new(c: &Catalog, t: &TargetStatus, verify: Option<&str>) -> Result<Self> {
        let (bytes, files): (u64, u64) = if let Some(g) = verify {
            c.conn.query_row("SELECT coalesce(sum(bytes),0),count(*) FROM protection_contents WHERE target_id=? AND generation_id=?",
                params![t.target_id,g],|r|Ok((r.get(0)?,r.get(1)?)))?
        } else {
            c.conn.query_row(
                "SELECT coalesce(sum(bytes),0),count(*) FROM files",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?
        };
        let delta = if verify.is_some() || matches!(t.destination, Destination::Rest(_)) {
            0
        } else {
            // Deduplication makes a decision-only generation possible even
            // when the destination cannot store a second entire library.
            c.conn.query_row(
                &format!("SELECT coalesce(sum(f.bytes),0) {GAPS}"),
                params![true, t.target_id],
                |r| r.get::<_, u64>(0),
            )?
        };
        let database = c.conn.query_row(
            "SELECT page_count*page_size FROM pragma_page_count,pragma_page_size",
            [],
            |r| r.get(0),
        )?;
        Ok(Self::estimate(
            bytes,
            files,
            database,
            delta,
            verify.is_some(),
        ))
    }

    pub fn enough(&self, c: &Catalog, t: &TargetStatus) -> Result<bool> {
        let disk = match &t.destination {
            Destination::Disk(d) => Some(d.as_path()),
            _ => None,
        };
        let mut stores = vec![
            (&c.media as &Path, self.media),
            (&c.root as &Path, self.index),
        ];
        if let Some(disk) = disk {
            stores.push((disk, self.repository));
        }
        for &(path, _) in &stores {
            let needed = stores
                .iter()
                .filter(|(other, _)| *other == path || volume::shares_space(other, path))
                .fold(0u64, |sum, (_, n)| sum.saturating_add(*n));
            if fs2::available_space(path)? < needed {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub fn check_stage(&self, path: &Path) -> Result<()> {
        ensure!(
            fs2::available_space(path)? >= self.media,
            "暂存和回读空间不足"
        );
        Ok(())
    }
}

// Only this writer's active_job can name a scratch directory for recovery.
// Never scan the staging area for arbitrary directories matching a prefix.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Ownership {
    nonce: String,
    leaf: String,
    stamp: String,
}
impl Scratch {
    pub(super) fn token(&self) -> Result<String> {
        let root = self.checked()?;
        let nonce = id();
        let marker = safe_path(root, ".owner")?;
        use std::io::Write;
        let mut f = fs::File::create_new(marker)?;
        f.write_all(nonce.as_bytes())?;
        f.sync_all()?;
        Ok(serde_json::to_string(&Ownership {
            nonce,
            leaf: root
                .file_name()
                .and_then(|s| s.to_str())
                .context("暂存目录名无效")?
                .to_owned(),
            stamp: self.stamp.clone(),
        })?)
    }
    pub(super) fn child(&self) -> Result<Self> {
        Self::under(self.checked()?, "part-")
    }
    pub(super) fn recover(media: &Path, token: &str) -> Result<()> {
        let own: Ownership = serde_json::from_str(token)?;
        ensure!(
            own.leaf.starts_with("protect-") && own.nonce.len() == 36,
            "不是保护暂存区"
        );
        let parent = safe_path(media, ".staging")?;
        let path = safe_path(&parent, &own.leaf)?;
        ensure!(
            path.parent() == Some(parent.as_path()) && identity(&path)? == own.stamp,
            "暂存区身份已变化"
        );
        let owner = safe_path(&path, ".owner")?;
        ensure!(
            owner.is_file()
                && fs::metadata(&owner)?.len() == 36
                && fs::read_to_string(owner)? == own.nonce,
            "暂存区标记已变化"
        );
        for child in fs::read_dir(&path)? {
            let child = child?;
            if child.file_name() == ".owner" {
                continue;
            }
            let meta = fs::symlink_metadata(child.path())?;
            ensure!(
                child.file_name().to_string_lossy().starts_with("part-")
                    && meta.is_dir()
                    && !crate::link(&meta),
                "暂存区包含其他内容"
            );
        }
        ensure!(
            identity(&path)? == own.stamp && is_direct_path(&path),
            "暂存区已变化"
        );
        fs::remove_dir_all(path)?;
        Ok(())
    }
}

#[test]
fn budget_uses_one_copy_and_counts_only_new_bytes_on_an_incremental_disk() {
    let initial = Budget::estimate(500 * MIB, 100, MIB, 500 * MIB, false);
    let delta = Budget::estimate(500 * MIB, 100, MIB, 0, false);
    assert!(initial.media > 500 * MIB && initial.media < 1000 * MIB);
    assert_eq!(initial.media, delta.media);
    assert!(initial.repository > 500 * MIB && delta.repository < 100 * MIB);
    assert_eq!(
        Budget::estimate(u64::MAX, 100, MIB, 0, false).media,
        u64::MAX
    );
}

#[test]
fn shared_space_is_measured_by_filesystem_without_assuming_a_physical_drive() -> Result<()> {
    let first = tempfile::tempdir()?;
    let second = tempfile::tempdir_in(first.path())?;
    assert!(volume::shares_space(first.path(), second.path()));
    assert!(!volume::independent(first.path(), second.path()));
    Ok(())
}
