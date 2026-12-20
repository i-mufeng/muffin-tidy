//! Inventory grants no permanent access to a source. Every external read requires
//! a newly supplied matching root. Only verified managed stages survive a restart.
use crate::{Catalog, bump, id, receipt, safe_path, save_receipt};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    fs,
    path::{Path, PathBuf},
};
use tidy_core::{
    discovery::{self, Kind},
    paths::{independent, is_direct_path, path_key},
};

#[cfg(test)]
mod faults;
mod identity;
mod journal;
use identity::{directory_id, fingerprint, stamp_ms};
pub use journal::portable;

pub(crate) const SCHEMA: &str = r#"
CREATE TABLE imports(
 batch_id TEXT PRIMARY KEY, source_ref TEXT NOT NULL, source_identity TEXT NOT NULL,
 source_verify TEXT NOT NULL, enumeration_state TEXT NOT NULL, state TEXT NOT NULL,
 created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
);
CREATE TABLE import_items(
 item_id TEXT PRIMARY KEY, batch_id TEXT NOT NULL REFERENCES imports(batch_id),
 parent_relpath TEXT, source_relpath TEXT NOT NULL, kind TEXT NOT NULL, bytes INTEGER NOT NULL,
 mtime_ms INTEGER, source_fingerprint TEXT, source_verify TEXT NOT NULL, hidden INTEGER NOT NULL,
 outcome TEXT NOT NULL, error TEXT, file_id TEXT REFERENCES files(file_id),
 UNIQUE(batch_id,source_relpath)
);
CREATE INDEX intake_progress ON import_items(batch_id,outcome);
CREATE INDEX intake_files ON import_items(file_id);
CREATE TABLE copy_operations(
 item_id TEXT PRIMARY KEY REFERENCES import_items(item_id), batch_id TEXT NOT NULL REFERENCES imports(batch_id),
 operation_id TEXT NOT NULL, root_id TEXT NOT NULL, plan_rev INTEGER NOT NULL, phase TEXT NOT NULL,
 expected_bytes INTEGER NOT NULL, staged_path TEXT, stage_identity TEXT, source_sha256 TEXT,
 final_path TEXT, path_key TEXT, receipt TEXT
);
CREATE UNIQUE INDEX intake_reservations ON copy_operations(path_key) WHERE phase='verified';
CREATE INDEX intake_reconcile ON copy_operations(phase,batch_id);
CREATE TABLE jobs(
 job_id TEXT PRIMARY KEY, kind TEXT NOT NULL, batch_id TEXT NOT NULL REFERENCES imports(batch_id),
 instance_epoch TEXT NOT NULL, operation_id TEXT NOT NULL, state TEXT NOT NULL, fence INTEGER NOT NULL,
 attempt INTEGER NOT NULL, lease_until INTEGER, result TEXT
);
CREATE UNIQUE INDEX active_import_job ON jobs(batch_id,kind) WHERE state='running';
"#;

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct InventoryOptions {
    pub include_hidden: bool,
    pub include_unknown: bool,
    pub device_copy: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Inventory {
    pub batch_id: String,
    pub enumeration_complete: bool,
    pub candidates: u64,
    pub excluded: u64,
    pub unknown: u64,
    pub errors: u64,
    pub upper_bytes: u64,
    pub largest_bytes: u64,
    pub available_bytes: u64,
    pub space_ok: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ImportReport {
    pub batch_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    pub state: String,
    pub copied: u64,
    pub reused: u64,
    pub pending: u64,
    pub excluded: u64,
    pub errors: u64,
    pub enumeration_complete: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportItem {
    pub item_id: String,
    pub source_relpath: String,
    pub kind: String,
    pub source_verify: String,
    pub bytes: u64,
    pub file_id: Option<String>,
    pub outcome: String,
    pub error: Option<String>,
}

pub(crate) fn reset_after_restore(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "DELETE FROM jobs; DELETE FROM copy_operations; UPDATE imports SET state='restored';",
    )?;
    Ok(())
}

struct Source {
    path: PathBuf,
    identity: String,
}
impl Source {
    fn new(cat: &Catalog, source: &Path) -> Result<Self> {
        cat.check_roots()?;
        ensure!(source.is_absolute(), "请选择绝对来源目录");
        let (path, identity) =
            crate::directory_identity(source).context("无法访问来源目录，请重新选择")?;
        let direct = path_key(source) == path_key(&path);
        // macOS can return /var/folders or /tmp from temp_dir(). Allow the
        // exact system prefix expansion only, with no further redirection.
        #[cfg(target_os = "macos")]
        let direct = direct
            || source.strip_prefix("/").is_ok_and(|relative| {
                (relative.starts_with("var/folders") || relative.starts_with("tmp"))
                    && Path::new("/private").join(relative) == path
            });
        ensure!(direct, "来源不能是符号链接或重定向路径");
        cat.outside_repositories(&path)?;
        ensure!(
            independent(&path, &cat.root) && independent(&path, &cat.media),
            "来源与受管目录重叠"
        );
        Ok(Self { path, identity })
    }

    fn verify(&self) -> Result<()> {
        ensure!(
            is_direct_path(&self.path) && directory_id(&self.path)? == self.identity,
            "来源盘或目录已更换"
        );
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct Job {
    batch_id: String,
    job_id: String,
}

struct Claim<T> {
    job: Job,
    fence: i64,
    result: Option<T>,
}

impl Catalog {
    /// The action id and initial job reference commit together. Completed job
    /// results are immutable even if a later action retries the same batch.
    fn claim<T: DeserializeOwned>(
        &mut self,
        kind: &str,
        op: &str,
        source: &Source,
        request: &impl Serialize,
        batch: Option<&str>,
        verification: &str,
    ) -> Result<Claim<T>> {
        ensure!(!op.is_empty(), "缺少操作编号");
        let tx = self.conn.transaction()?;
        let old: Option<Job> = receipt(&tx, kind, op, request)?;
        // A synchronous operation can leave a running job behind only if it
        // failed to close its journal, e.g. on SQLITE_FULL. Reconcile before
        // accepting further writes under a different id.
        ensure!(
            !tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM jobs WHERE state='running' AND job_id IS NOT ?)",
                [old.as_ref().map(|job| &job.job_id)],
                |r| r.get::<_, bool>(0)
            )?,
            "有未完成的登记，请先重新打开图库以核对回执"
        );
        let job = if let Some(job) = old {
            let result: Option<String> = tx.query_row(
                "SELECT result FROM jobs WHERE job_id=? AND instance_epoch=?",
                params![job.job_id, self.epoch],
                |r| r.get(0),
            )?;
            if let Some(json) = result {
                return Ok(Claim {
                    job,
                    fence: 0,
                    result: Some(serde_json::from_str(&json)?),
                });
            }
            // A new writer holds the OS lease. Receipts from the previous
            // attempt cannot commit after the next fence has been acquired.
            job
        } else {
            let job = Job {
                batch_id: batch.map(str::to_owned).unwrap_or_else(id),
                job_id: id(),
            };
            if batch.is_none() {
                tx.execute("INSERT INTO imports(batch_id,source_ref,source_identity,source_verify,enumeration_state,state)
                    VALUES (?,?,?,?,'running','running')",
                    params![job.batch_id,source.path.to_str(),source.identity,verification])?;
            } else {
                let (path,identity,state,enumeration):(String,String,String,String)=tx.query_row(
                    "SELECT source_ref,source_identity,state,enumeration_state FROM imports WHERE batch_id=?",[&job.batch_id],
                    |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?;
                ensure!(
                    path == source.path.to_string_lossy() && identity == source.identity,
                    "来源与盘点不符，请重新选择"
                );
                ensure!(
                    state != "restored" && matches!(enumeration.as_str(), "complete" | "partial"),
                    "请重新盘点来源目录"
                );
            }
            tx.execute("INSERT INTO jobs(job_id,kind,batch_id,instance_epoch,operation_id,state,fence,attempt)
                VALUES (?,?,?,?,?,'queued',0,0)",params![job.job_id,kind,job.batch_id,self.epoch,op])?;
            save_receipt(&tx, kind, op, request, &job)?;
            job
        };
        if batch.is_none() {
            // No copy is allowed before the inventory result is committed.
            tx.execute("DELETE FROM import_items WHERE batch_id=?", [&job.batch_id])?;
        }
        tx.execute(
            "UPDATE jobs SET state='blocked',lease_until=NULL WHERE batch_id=? AND state='running'",
            [&job.batch_id],
        )?;
        tx.execute(
            "UPDATE imports SET state='running' WHERE batch_id=?",
            [&job.batch_id],
        )?;
        // One transaction starts the new phone job and retires every old
        // content match. Otherwise a crash between two matched files would
        // let startup recovery fill in a success for an unfinished recheck.
        if kind == "import" && batch.is_some() {
            tx.execute(
                "UPDATE portable_items SET callback='checking',detail=NULL WHERE item_id IN (
                SELECT item_id FROM import_items WHERE batch_id=? AND file_id IS NOT NULL
            )",
                [&job.batch_id],
            )?;
        }
        let fence = tx.query_row(
            "UPDATE jobs SET state='running',fence=fence+1,attempt=attempt+1,
            lease_until=unixepoch()+300 WHERE job_id=? RETURNING fence",
            [&job.job_id],
            |r| r.get(0),
        )?;
        bump(&tx)?;
        tx.commit()?;
        Ok(Claim {
            job,
            fence,
            result: None,
        })
    }

    fn finish<T: Serialize>(
        &mut self,
        claim: &Claim<T>,
        state: &str,
        enumeration: Option<&str>,
        result: &T,
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        ensure!(tx.execute("UPDATE jobs SET state=?1,result=?2,lease_until=NULL WHERE job_id=?3 AND fence=?4 AND instance_epoch=?5 AND state='running'",
            params![state,serde_json::to_string(result)?,claim.job.job_id,claim.fence,self.epoch])?==1,"任务已过期");
        tx.execute("UPDATE imports SET state=?,enumeration_state=coalesce(?,enumeration_state) WHERE batch_id=?",
            params![state,enumeration,claim.job.batch_id])?;
        bump(&tx)?;
        tx.commit()?;
        Ok(())
    }

    pub fn inventory_source(
        &mut self,
        op: &str,
        source: &Path,
        opts: &InventoryOptions,
    ) -> Result<Inventory> {
        self.inventory_source_with(op, source, opts, |_| true)
    }
    pub fn inventory_source_with(
        &mut self,
        op: &str,
        source: &Path,
        opts: &InventoryOptions,
        mut progress: impl FnMut(u64) -> bool,
    ) -> Result<Inventory> {
        let source = Source::new(self, source)?;
        let verification = if opts.device_copy {
            "device_unverified"
        } else {
            "local"
        };
        let claim = self.claim(
            "inventory",
            op,
            &source,
            &(&source.path, &source.identity, opts),
            None,
            verification,
        )?;
        if let Some(result) = claim.result {
            return Ok(result);
        }
        let batch = &claim.job.batch_id;
        let mut rows = Vec::with_capacity(128);
        let mut count = 0;
        let mut complete = true;
        let finished = discovery::discover(&source.path, |entry| {
            if !progress(count) {
                return Ok(false);
            }
            count += 1;
            let row = Observed::new(entry, &source.path, opts)?;
            if row.gap {
                complete = false;
            }
            rows.push(row);
            if rows.len() == 128 {
                self.save_rows(&claim, verification, &mut rows)?;
            }
            Ok(true)
        })?;
        self.save_rows(&claim, verification, &mut rows)?;
        source.verify()?;
        let mut result = inventory(&self.conn, batch)?;
        result.enumeration_complete = complete && finished;
        result.available_bytes = fs2::available_space(&self.media)?;
        // The staged file becomes the final file on the same volume. Count it
        // once. Reserve space for the database journal even on a shared disk.
        result.space_ok = enough_space(
            result.upper_bytes,
            count,
            result.available_bytes,
            fs2::available_space(&self.root)?,
        );
        let (state, enumeration) = if !finished {
            ("cancelled", "cancelled")
        } else {
            (
                if result.space_ok { "ready" } else { "blocked" },
                if complete { "complete" } else { "partial" },
            )
        };
        self.finish(&claim, state, Some(enumeration), &result)?;
        Ok(result)
    }

    fn save_rows(
        &mut self,
        claim: &Claim<Inventory>,
        verification: &str,
        rows: &mut Vec<Observed>,
    ) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        renew(&tx, &claim.job.job_id, claim.fence, &self.epoch)?;
        {
            let mut sql=tx.prepare("INSERT INTO import_items(item_id,batch_id,parent_relpath,source_relpath,kind,bytes,
                mtime_ms,source_fingerprint,source_verify,hidden,outcome,error) VALUES (?,?,?,?,?,?,?,?,?,?,?,?)")?;
            for row in rows.drain(..) {
                let parent = row.rel.rsplit_once('/').map(|(p, _)| p);
                sql.execute(params![
                    id(),
                    claim.job.batch_id,
                    parent,
                    row.rel,
                    row.kind.as_str(),
                    row.bytes,
                    row.mtime_ms,
                    row.fingerprint,
                    verification,
                    row.hidden,
                    row.outcome,
                    row.error
                ])?;
            }
        }
        bump(&tx)?;
        tx.commit()?;
        Ok(())
    }

    pub fn items(&self, batch_id: &str, offset: u64, limit: u64) -> Result<Vec<ImportItem>> {
        ensure!((1..=256).contains(&limit), "每页 1–256 项");
        let mut sql = self.conn.prepare(
            "SELECT item_id,source_relpath,kind,source_verify,bytes,file_id,outcome,error
            FROM import_items WHERE batch_id=? ORDER BY source_relpath LIMIT ? OFFSET ?",
        )?;
        Ok(sql
            .query_map(params![batch_id, limit, offset], |r| {
                Ok(ImportItem {
                    item_id: r.get(0)?,
                    source_relpath: r.get(1)?,
                    kind: r.get(2)?,
                    source_verify: r.get(3)?,
                    bytes: r.get(4)?,
                    file_id: r.get(5)?,
                    outcome: r.get(6)?,
                    error: r.get(7)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }
    pub fn import_report(&self, batch_id: &str) -> Result<ImportReport> {
        self.conn.query_row("SELECT i.state,i.enumeration_state,
            COUNT(*) FILTER(WHERE t.outcome='copied'),COUNT(*) FILTER(WHERE t.outcome='reused'),
            COUNT(*) FILTER(WHERE t.outcome='candidate'),COUNT(*) FILTER(WHERE t.outcome='excluded'),
            COUNT(*) FILTER(WHERE t.outcome='error'),
            CASE WHEN EXISTS(SELECT 1 FROM inbox_batches x WHERE x.batch_id=i.batch_id) THEN 'inbox'
                 WHEN EXISTS(SELECT 1 FROM portable_batches x WHERE x.batch_id=i.batch_id) THEN 'portable' END
            FROM imports i LEFT JOIN import_items t USING(batch_id)
            WHERE i.batch_id=? GROUP BY i.batch_id",[batch_id],|r|Ok(ImportReport{
                batch_id:batch_id.to_owned(),state:r.get(0)?,enumeration_complete:r.get::<_,String>(1)?=="complete",
                copied:r.get(2)?,reused:r.get(3)?,pending:r.get(4)?,excluded:r.get(5)?,errors:r.get(6)?,origin:r.get(7)?
            })).context("找不到接收批次")
    }
    pub fn batches(&self) -> Result<Vec<ImportReport>> {
        let mut sql = self
            .conn
            .prepare("SELECT batch_id FROM imports ORDER BY rowid DESC")?;
        sql.query_map([], |r| r.get::<_, String>(0))?
            .map(|id| self.import_report(&id?))
            .collect()
    }
}

/// Read the same handle metadata as the copy journal, including on resume.
pub(crate) fn inbox_file(path: &Path, bytes: u64) -> Result<(fs::File, String, Option<i64>)> {
    let file = identity::open_source(path)?;
    let key = fingerprint(&file, bytes)?;
    let modified = file.metadata()?.modified().ok().and_then(stamp_ms);
    Ok((file, key, modified))
}

pub(crate) fn enough_space(bytes: u64, count: u64, media_free: u64, index_free: u64) -> bool {
    let reserve = 1_048_576u64.saturating_add(count.saturating_mul(4096));
    bytes.saturating_add(reserve) <= media_free && index_free >= reserve
}

fn inventory(conn: &Connection, batch: &str) -> Result<Inventory> {
    Ok(conn.query_row("SELECT COUNT(*) FILTER(WHERE outcome='candidate'),COUNT(*) FILTER(WHERE outcome='excluded'),
            COUNT(*) FILTER(WHERE kind='unknown'), COUNT(*) FILTER(WHERE outcome='error'),
            coalesce(sum(bytes) FILTER(WHERE source_fingerprint IS NOT NULL),0),
            coalesce(max(bytes) FILTER(WHERE source_fingerprint IS NOT NULL),0)
        FROM import_items WHERE batch_id=?",[batch],|r| Ok(Inventory{
        batch_id:batch.into(),enumeration_complete:false,candidates:r.get(0)?,excluded:r.get(1)?,unknown:r.get(2)?,
        errors:r.get(3)?,upper_bytes:r.get(4)?,largest_bytes:r.get(5)?,available_bytes:0,space_ok:false,
    }))?)
}

fn renew(conn: &Connection, job: &str, fence: i64, epoch: &str) -> Result<()> {
    ensure!(conn.execute("UPDATE jobs SET lease_until=unixepoch()+300
        WHERE job_id=? AND fence=? AND instance_epoch=? AND state='running' AND lease_until>=unixepoch()",
        params![job,fence,epoch])?==1,"任务已过期，请重新核验");
    Ok(())
}

struct Observed {
    rel: String,
    kind: Kind,
    bytes: u64,
    mtime_ms: Option<i64>,
    fingerprint: Option<String>,
    hidden: bool,
    gap: bool,
    outcome: &'static str,
    error: Option<String>,
}

impl Observed {
    fn new(entry: discovery::Entry, root: &Path, opts: &InventoryOptions) -> Result<Self> {
        let relative = entry.path.strip_prefix(root)?;
        let name = relative.to_str().map(str::to_owned);
        #[cfg(not(windows))]
        let name = name.filter(|s| !s.contains('\\'));
        let mut row = Self {
            rel: name.as_deref().unwrap_or_default().replace('\\', "/"),
            kind: entry.kind,
            hidden: entry.hidden,
            gap: entry.gap,
            bytes: 0,
            mtime_ms: None,
            fingerprint: None,
            outcome: "error",
            error: entry.error,
        };
        if row.rel.is_empty() || name.is_none() || (row.gap && entry.kind == Kind::Directory) {
            // A synthetic key can only appear on a non-actionable error row.
            let original = relative.to_string_lossy().replace('\\', "/");
            row.rel = format!(".gap-{}", id());
            row.gap = true;
            row.error = Some(format!(
                "{original} ({})",
                row.error.as_deref().unwrap_or("路径无法安全表示")
            ));
        }
        if row.error.is_some() {
            return Ok(row);
        }
        let metadata = entry.metadata.context("缺少来源属性")?;
        row.bytes = if metadata.is_file() {
            metadata.len()
        } else {
            0
        };
        row.mtime_ms = metadata.modified().ok().and_then(stamp_ms);
        row.outcome = match row.kind {
            Kind::Directory => "directory",
            Kind::Other => "excluded",
            _ if row.hidden && !opts.include_hidden => "excluded",
            Kind::Unknown if !opts.include_unknown => "excluded",
            Kind::Photo | Kind::Video | Kind::Raw if row.bytes == 0 => {
                row.error = Some("空媒体文件".into());
                "error"
            }
            _ => {
                let result = (|| {
                    safe_path(root, &row.rel)?;
                    let file = identity::attributes(&entry.path)?;
                    let stamp = fingerprint(&file, row.bytes)?;
                    row.mtime_ms = file.metadata()?.modified().ok().and_then(stamp_ms);
                    ensure!(
                        fingerprint(&file, row.bytes)? == stamp,
                        "获取属性期间来源已变化"
                    );
                    row.fingerprint = Some(stamp);
                    identity::open_source(&entry.path)?;
                    Ok::<_, anyhow::Error>(())
                })();
                if let Err(error) = result {
                    row.error = Some(format!("{error:#}"));
                    "error"
                } else {
                    "candidate"
                }
            }
        };
        Ok(row)
    }
}
