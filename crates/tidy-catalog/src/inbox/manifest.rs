//! The sender writes files first and atomically renames complete.json last.
//! Read under bounded quotas. The manifest grants no access outside files/.
use super::*;
use crate::intake::inbox_file;
use sha2::{Digest, Sha256};
use std::{collections::HashSet, io::Read};
use tidy_core::discovery::{self, Kind};

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Entry {
    pub path: String,
    pub bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Manifest {
    schema_version: u8,
    device_id: String,
    batch_id: String,
    pub files: Vec<Entry>,
}

pub(super) struct Submission {
    pub key: BatchKey,
    pub files: Vec<Entry>,
    pub total: u64,
    pub root: PathBuf,
}
pub(super) struct Observation {
    pub fingerprint: String,
    pub modified: Option<i64>,
}
const LIMIT: u64 = 4 * 1024 * 1024;

pub(super) fn valid_id(s: &str) -> bool {
    (1..=80).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

pub(super) fn folder(root: &Path, device: &str, batch: &str) -> Result<PathBuf> {
    ensure!(valid_id(device) && valid_id(batch), "设备或批次标识无效");
    let path = safe_path(root, &format!("{device}/{batch}"))?;
    ensure!(path.is_dir(), "接收批次目录不可用");
    Ok(path)
}

pub(super) fn load(root: &Path, device: &str, batch: &str) -> Result<Submission> {
    let dir = folder(root, device, batch)?;
    let path = safe_path(&dir, "complete.json")?;
    let size = fs::symlink_metadata(&path).context("尚无完成清单")?.len();
    ensure!((1..=LIMIT).contains(&size), "完成清单为空或超过 4 MiB");
    let (reader, before, _) = inbox_file(&path, size)?;
    let mut bytes = Vec::new();
    reader.take(size + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 == size && inbox_file(&path, size)?.1 == before,
        "读取期间完成清单变化"
    );
    let mut manifest: Manifest = serde_json::from_slice(&bytes).context("完成清单格式无效")?;
    ensure!(manifest.schema_version == 1, "不支持的完成清单版本");
    ensure!(
        manifest.device_id == device && manifest.batch_id == batch,
        "设备或批次与目录不符"
    );
    ensure!(
        (1..=20_000).contains(&manifest.files.len()),
        "每批需要 1 到 20000 个文件"
    );
    let mut names = HashSet::new();
    let mut total = 0u64;
    for file in &manifest.files {
        ensure!(
            file.path.len() <= 1024 && file.path.split('/').count() <= 32,
            "文件路径过长"
        );
        for part in file.path.split('/') {
            crate::component(part)?;
            ensure!(!part.starts_with('.'), "清单不能包含隐藏或临时文件");
        }
        ensure!(names.insert(file.path.to_lowercase()), "清单路径重复");
        ensure!(
            matches!(
                Kind::classify(Path::new(&file.path)),
                Kind::Photo | Kind::Raw | Kind::Sidecar | Kind::Video
            ),
            "清单包含不支持的媒体类型"
        );
        ensure!(
            file.bytes != 0
                && file.sha256.len() == 64
                && file
                    .sha256
                    .bytes()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "文件长度或 SHA-256 格式无效"
        );
        total = total.checked_add(file.bytes).context("批次长度超限")?;
    }
    ensure!(total <= i64::MAX as u64, "批次长度超限");
    manifest.files.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    let manifest_digest = crate::digest(&serde_json::to_vec(&manifest)?);
    Ok(Submission {
        key: BatchKey {
            device_id: manifest.device_id,
            batch_id: manifest.batch_id,
            manifest_digest,
        },
        files: manifest.files,
        root: safe_path(&dir, "files")?,
        total,
    })
}

impl Submission {
    fn members(&self, progress: &mut impl FnMut(u64) -> bool) -> Result<()> {
        // Refuse extras (including .partial and link entries). A file not
        // listed in the sender's manifest can never be admitted by the scan.
        let mut paths: HashSet<_> = self.files.iter().map(|e| e.path.as_str()).collect();
        let mut visited = 0;
        discovery::discover(&self.root, |entry| {
            ensure!(progress(0), "已暂停收件");
            visited += 1;
            ensure!(visited <= 100_000, "批次目录条目过多");
            ensure!(
                !entry.gap && !entry.hidden && entry.error.is_none() && entry.kind != Kind::Other,
                "批次包含不可读、隐藏或链接条目"
            );
            let rel = entry.path.strip_prefix(&self.root)?;
            ensure!(rel.components().count() <= 32, "目录过深");
            if entry.kind != Kind::Directory {
                let name = rel.to_str().context("文件名无法读取")?;
                #[cfg(not(windows))]
                ensure!(!name.contains('\\'), "不支持反斜线文件名");
                ensure!(
                    paths.remove(name.replace('\\', "/").as_str()),
                    "存在完成清单之外的文件，请等待同步完成"
                );
            }
            Ok(true)
        })?;
        ensure!(paths.is_empty(), "清单中的文件尚未到齐");
        Ok(())
    }
    pub fn stable(
        &self,
        rows: &[Observation],
        progress: &mut impl FnMut(u64) -> bool,
    ) -> Result<()> {
        self.members(progress)?;
        for (entry, observed) in self.files.iter().zip(rows) {
            ensure!(progress(0), "已暂停收件");
            let path = safe_path(&self.root, &entry.path)?;
            ensure!(
                inbox_file(&path, entry.bytes)?.1 == observed.fingerprint,
                "回执前来源文件发生变化，请等待同步完成"
            );
        }
        Ok(())
    }
    pub fn verify(&self, progress: &mut impl FnMut(u64) -> bool) -> Result<Vec<Observation>> {
        self.members(progress)?;
        let mut buffer = vec![0u8; 256 * 1024];
        let mut rows = Vec::with_capacity(self.files.len());
        for (i, e) in self.files.iter().enumerate() {
            let path = safe_path(&self.root, &e.path)?;
            let (mut file, fingerprint, modified) = inbox_file(&path, e.bytes)?;
            let mut hash = Sha256::new();
            let mut count = 0u64;
            loop {
                ensure!(progress(i as u64), "已暂停收件");
                let n = file.read(&mut buffer)?;
                if n == 0 {
                    break;
                }
                count += n as u64;
                ensure!(count <= e.bytes, "文件仍在增长");
                hash.update(&buffer[..n]);
            }
            ensure!(
                count == e.bytes && hex::encode(hash.finalize()) == e.sha256,
                "文件摘要或长度与完成清单不符"
            );
            ensure!(
                inbox_file(&path, e.bytes)?.1 == fingerprint,
                "核验期间文件发生变化"
            );
            rows.push(Observation {
                fingerprint,
                modified,
            });
        }
        ensure!(progress(self.files.len() as u64), "已暂停收件");
        Ok(rows)
    }
}
