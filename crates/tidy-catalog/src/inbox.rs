//! A read-only, opt-in handoff from a private phone sync directory.
//! Completion requires a whole-batch manifest and locally verified copies.
use crate::{
    Catalog, bump, directory_identity, id, intake::enough_space, receipt, safe_path, save_receipt,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
};
use tidy_core::paths::independent;

mod manifest;
mod receive;

pub(crate) const SCHEMA: &str = r#"
CREATE TABLE inbox_batches(
 device_id TEXT NOT NULL,
 submission_id TEXT NOT NULL,
 manifest_digest TEXT NOT NULL,
 batch_id TEXT NOT NULL UNIQUE REFERENCES imports(batch_id),
 receipt TEXT,
 change_seq INTEGER NOT NULL,
 PRIMARY KEY(device_id,submission_id)
);
CREATE TABLE inbox_entries(
 item_id TEXT PRIMARY KEY NOT NULL REFERENCES import_items(item_id),
 sha256 TEXT NOT NULL
);
"#;

// Validate the actual bytes copied by the ordinary intake journal. This also
// applies if a suspended batch is retried through the general intake screen.
pub(crate) fn check_manifest(conn: &Connection, item: &str, sha: &str) -> Result<()> {
    let expected: Option<String> = conn
        .prepare_cached("SELECT sha256 FROM inbox_entries WHERE item_id=?")?
        .query_row([item], |r| r.get(0))
        .optional()?;
    ensure!(
        expected.is_none_or(|s| s == sha),
        "与无线收件清单的摘要不符"
    );
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchKey {
    pub device_id: String,
    pub batch_id: String,
    pub manifest_digest: String,
}

/// A durable receipt for local verified contents only. It neither certifies
/// the original phone collection nor grants permission to delete any source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxReceipt {
    pub receipt_id: String,
    pub library_id: String,
    pub submission: BatchKey,
    pub import_id: String,
    pub files: u64,
    pub bytes: u64,
    pub accepted_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InboxRow {
    pub submission: BatchKey,
    pub files: u64,
    pub bytes: u64,
    pub remaining_bytes: u64,
    pub state: String,
    pub reason: Option<String>,
    pub receipt: Option<InboxReceipt>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Inbox {
    pub rows: Vec<InboxRow>,
    pub skipped: u64,
    pub inbox_free: u64,
    pub media_free: u64,
    pub index_free: u64,
    pub pending_bytes: u64,
    pub capacity_warning: bool,
}

struct Existing {
    import_id: String,
    receipt: Option<InboxReceipt>,
}

impl Catalog {
    fn inbox_source(&self, source: &Path) -> Result<(PathBuf, String)> {
        self.check_roots()?;
        ensure!(source.is_absolute(), "请选择独立的收件箱目录");
        let (root, stamp) = directory_identity(source)?;
        self.outside_repositories(&root)?;
        ensure!(
            independent(&root, &self.root) && independent(&root, &self.media),
            "收件箱不能与索引或原片目录重叠"
        );
        Ok((root, stamp))
    }
    fn registered(&self, key: &BatchKey) -> Result<Option<Existing>> {
        let row:Option<(String,String,Option<String>)>=self.conn.query_row(
            "SELECT batch_id,manifest_digest,receipt FROM inbox_batches WHERE device_id=? AND submission_id=?",
            params![key.device_id,key.batch_id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
        let Some((import_id, manifest_digest, json)) = row else {
            return Ok(None);
        };
        ensure!(
            manifest_digest == key.manifest_digest,
            "该设备的批次编号已用于另一份清单，请使用新编号"
        );
        Ok(Some(Existing {
            import_id,
            receipt: json.map(|v| serde_json::from_str(&v)).transpose()?,
        }))
    }

    fn inspect(
        &self,
        root: &Path,
        device: &str,
        batch: &str,
        overview: &Inbox,
    ) -> Result<InboxRow> {
        let manifest = manifest::load(root, device, batch)?;
        let existing = self.registered(&manifest.key)?;
        let total = manifest.total;
        let files = manifest.files.len() as u64;
        let (remaining, pending) = if let Some(entry) = &existing {
            self.conn.query_row("SELECT coalesce(sum(bytes),0),count(*) FROM import_items WHERE batch_id=? AND file_id IS NULL",
                [&entry.import_id],|r|Ok((r.get::<_,u64>(0)?,r.get::<_,u64>(1)?)))?
        } else {
            (total, files)
        };
        let mut row = InboxRow {
            submission: manifest.key,
            files,
            bytes: total,
            remaining_bytes: remaining,
            state: if existing.is_some() {
                "paused"
            } else {
                "ready"
            }
            .to_owned(),
            reason: None,
            receipt: existing.and_then(|e| e.receipt),
        };
        if row.receipt.is_some() {
            row.state = "received".to_owned()
        } else if !manifest.root.is_dir() {
            row.state = "waiting".to_owned();
            row.reason = Some("等待同步 files 目录".into());
        } else if pending > 0
            && !enough_space(remaining, pending, overview.media_free, overview.index_free)
        {
            row.state = "blocked".to_owned();
            row.reason = Some("原片或索引目录可用空间不足".into());
        }
        Ok(row)
    }

    /// Read small manifests only. Never starts an import or a network server.
    pub fn inbox(&self, source: &Path) -> Result<Inbox> {
        let (root, stamp) = self.inbox_source(source)?;
        let mut overview = Inbox {
            rows: vec![],
            skipped: 0,
            inbox_free: fs2::available_space(&root)?,
            media_free: fs2::available_space(&self.media)?,
            index_free: fs2::available_space(&self.root)?,
            pending_bytes: 0,
            capacity_warning: false,
        };
        let mut visited = 0;
        let mut pending = 0;
        for entry in fs::read_dir(&root)? {
            let entry = entry?;
            visited += 1;
            ensure!(visited <= 8192, "设备或批次数量过多，请分目录接收");
            let device = entry.file_name().to_string_lossy().into_owned();
            if !entry.file_type()?.is_dir() || !manifest::valid_id(&device) {
                overview.skipped += 1;
                continue;
            }
            let path = safe_path(&root, &device)?;
            for folder in fs::read_dir(&path)? {
                visited += 1;
                ensure!(visited <= 8192, "设备或批次数量过多，请分目录接收");
                let folder = folder?;
                let batch = folder.file_name().to_string_lossy().into_owned();
                if !folder.file_type()?.is_dir() || !manifest::valid_id(&batch) {
                    overview.skipped += 1;
                    continue;
                }
                let row = match self.inspect(&root, &device, &batch, &overview) {
                    Ok(row) => row,
                    Err(e) => {
                        let waiting = folder
                            .path()
                            .join("complete.json")
                            .try_exists()
                            .is_ok_and(|exists| !exists);
                        InboxRow {
                            submission: BatchKey {
                                device_id: device.clone(),
                                batch_id: batch,
                                manifest_digest: String::new(),
                            },
                            files: 0,
                            bytes: 0,
                            remaining_bytes: 0,
                            receipt: None,
                            state: if waiting { "waiting" } else { "blocked" }.into(),
                            reason: Some(e.to_string()),
                        }
                    }
                };
                if row.receipt.is_none() {
                    pending += row.files;
                    overview.pending_bytes =
                        overview.pending_bytes.saturating_add(row.remaining_bytes);
                }
                overview.rows.push(row);
            }
        }
        let margin = (2 * 1024u64 * 1024 * 1024).max(overview.pending_bytes);
        overview.capacity_warning = overview.inbox_free < margin
            || !enough_space(
                overview.pending_bytes,
                pending,
                overview.media_free,
                overview.index_free,
            );
        overview.rows.sort_by(|a, b| {
            (&a.submission.device_id, &a.submission.batch_id)
                .cmp(&(&b.submission.device_id, &b.submission.batch_id))
        });
        ensure!(directory_identity(&root)?.1 == stamp, "收件箱目录已变化");
        Ok(overview)
    }
}
