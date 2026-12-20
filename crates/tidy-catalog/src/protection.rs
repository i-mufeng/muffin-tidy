//! Independent Restic repositories. A scheduled run holds the writer only for
//! the SQLite cut and the fenced result transaction, never for network I/O.
use crate::{
    Catalog, DATABASE, db_backup, id, identity, recovery::finish_generation, review, safe_path,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    time::Instant,
};
use tidy_core::paths::{independent, is_direct_path};
mod capacity;
use capacity::Budget;
mod restic;
#[cfg(test)]
mod tests;
mod volume;
pub use restic::{RESTIC_VERSION, Restic};

pub(crate) const SCHEMA: &str = r#"
CREATE TABLE protection_targets(
 target_id TEXT PRIMARY KEY, instance_epoch TEXT NOT NULL, repo_id TEXT UNIQUE NOT NULL,
 destination TEXT NOT NULL UNIQUE, stamp TEXT NOT NULL, settings TEXT NOT NULL,
 tool_version TEXT NOT NULL, next_due INTEGER NOT NULL, last_attempt INTEGER,
 attempts INTEGER NOT NULL DEFAULT 0, state TEXT NOT NULL, failure TEXT,
 active_job TEXT
);
CREATE TABLE protection_generations(
 target_id TEXT NOT NULL REFERENCES protection_targets, generation_id TEXT NOT NULL,
 through_seq INTEGER NOT NULL, phase TEXT NOT NULL,
 snapshot_id TEXT, manifest_sha256 TEXT, file_count INTEGER, card TEXT,
 verified_at INTEGER, checked_at INTEGER, elapsed_ms INTEGER,
 PRIMARY KEY(target_id,generation_id)
);
CREATE TABLE protection_contents(
 target_id TEXT NOT NULL, generation_id TEXT NOT NULL, file_id TEXT NOT NULL REFERENCES files,
 sha256 TEXT NOT NULL, bytes INTEGER NOT NULL,
 PRIMARY KEY(target_id,generation_id,file_id),
 FOREIGN KEY(target_id,generation_id) REFERENCES protection_generations
);
CREATE INDEX protection_objects ON protection_contents(target_id,file_id);
"#;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum Destination {
    Disk(PathBuf),
    Rest(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub key_ref: String,
    pub interval_hours: u32,
    pub upload_kib: u32,
    pub download_kib: u32,
}
impl Settings {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.interval_hours <= 8760
                && self.upload_kib <= 1_000_000
                && self.download_kib <= 1_000_000,
            "调度参数不合法"
        );
        ensure!(
            !self.key_ref.trim().is_empty()
                && self.key_ref.len() <= 256
                && !self.key_ref.chars().any(char::is_control),
            "需要有效的密钥引用"
        );
        Ok(())
    }
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RecoveryCard {
    pub schema_version: u32,
    pub library_id: String,
    pub instance_epoch: String,
    pub generation_id: String,
    pub through_seq: i64,
    // Absent in card v1; omitting them keeps the authenticated v1 bytes identical.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exposure_seq: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charge_seq: Option<i64>,
    pub files: u64,
    pub repo_id: String,
    pub snapshot_id: String,
    pub index_id: String,
    pub digest: String,
    pub index_digest: String,
    pub key_ref: String,
    pub tool_version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GenerationStatus {
    pub generation_id: String,
    pub through_seq: i64,
    pub phase: String,
    pub snapshot_id: Option<String>,
    pub verified_at: Option<i64>,
    /// First confirmed export to a separate directory. A historical receipt
    /// cannot certify the storage medium or ongoing availability of that copy.
    pub detached_at: Option<i64>,
    pub checked_at: Option<i64>,
    pub elapsed_ms: Option<u64>,
    pub card: Option<RecoveryCard>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TargetStatus {
    pub target_id: String,
    pub destination: Destination,
    pub settings: Settings,
    pub repo_id: String,
    pub state: String,
    pub failure: Option<String>,
    pub next_due: i64,
    pub last_attempt: Option<i64>,
    pub attempts: u32,
    pub tool_version: String,
    pub independent: bool,
    pub pending_files: u64,
    pub pending_decisions: u64,
    pub pending_changes: bool,
    pub last_verified: Option<i64>,
    pub latest: Option<RecoveryCard>,
    pub history: Vec<GenerationStatus>,
}

#[derive(Debug, Serialize)]
pub struct ProtectionGap {
    pub file_id: String,
    pub sha256: String,
    pub bytes: u64,
    pub asset_ids: Vec<String>,
}

const GAPS:&str="FROM files f WHERE ?1=0 OR NOT EXISTS (
    SELECT 1 FROM protection_contents c JOIN protection_generations g USING(target_id,generation_id)
    WHERE c.target_id=?2 AND c.file_id=f.file_id AND c.sha256=f.sha256 AND c.bytes=f.bytes AND g.phase='verified')";
fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn stamp(conn: &Connection, target_id: &str) -> Result<String> {
    Ok(conn.query_row(
        "SELECT stamp FROM protection_targets WHERE target_id=?",
        [target_id],
        |r| r.get(0),
    )?)
}

impl Catalog {
    pub(crate) fn recover_protection(&mut self) -> Result<()> {
        self.check_roots()?;
        let pending=self.conn.prepare("SELECT target_id,active_job,attempts FROM protection_targets WHERE instance_epoch=? AND active_job IS NOT NULL")?
            .query_map([&self.epoch],|r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,u32>(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (target, token, attempts) in pending {
            // A changed marker must never authorize deletion. Missing scratch
            // is normal if the process exited between transfer and receipt.
            let _ = Scratch::recover(&self.media, &token);
            let tx = self.conn.transaction()?;
            let attempts = attempts.saturating_add(1);
            tx.execute("DELETE FROM protection_contents WHERE target_id=?1 AND generation_id IN
                (SELECT generation_id FROM protection_generations WHERE target_id=?1 AND card IS NULL AND phase='planned')",[&target])?;
            tx.execute("UPDATE protection_targets SET state='retry',failure='interrupted',attempts=?,next_due=?,active_job=NULL WHERE target_id=? AND active_job=?",
                params![attempts,now()+retry_delay(attempts),target,token])?;
            tx.commit()?;
        }
        Ok(())
    }
    pub fn bind_protection(
        &mut self,
        tool: &Restic,
        destination: Destination,
        settings: Settings,
        initialize: bool,
    ) -> Result<TargetStatus> {
        self.check_roots()?;
        settings.validate()?;
        let (destination, stamp) = match destination {
            Destination::Disk(p) => {
                let p = self.destination(&p)?;
                let mut stmt = self
                    .conn
                    .prepare("SELECT destination FROM protection_targets")?;
                let names = stmt.query_map([], |r| r.get::<_, String>(0))?;
                for name in names {
                    if let Destination::Disk(other) = serde_json::from_str(&name?)? {
                        ensure!(independent(&p, &other), "不能与其他仓库重叠");
                    }
                }
                (Destination::Disk(p.clone()), identity(&p)?)
            }
            other => (other, String::new()),
        };
        let this = serde_json::to_string(&destination)?;
        ensure!(
            !self
                .conn
                .prepare("SELECT 1 FROM protection_targets WHERE destination=?")?
                .exists([&this])?,
            "仓库已绑定"
        );
        let repo_id = tool.repository(&destination, &settings)?.id(initialize)?;
        self.check_roots()?;
        let target_id = id();
        self.conn.execute("INSERT INTO protection_targets(target_id,instance_epoch,repo_id,destination,stamp,settings,tool_version,next_due,state)
            VALUES(?,?,?,?,?,?,?,0,'ready')",params![target_id,self.epoch,repo_id,this,stamp,serde_json::to_string(&settings)?,RESTIC_VERSION])
            .context("绑定失败，已绑定的仓库和复制库不可重复计数")?;
        self.protection_target(&target_id)
    }

    /// A missing or rotated local credential never changes the repository
    /// identity or restores credit to an unverified generation.
    pub fn rebind_protection(
        &mut self,
        tool: &Restic,
        target_id: &str,
        key_ref: String,
    ) -> Result<TargetStatus> {
        self.check_roots()?;
        let target = self.protection_target(target_id)?;
        ensure!(target.state != "running", "请先等待当前任务结束");
        let settings = Settings {
            key_ref,
            ..target.settings
        };
        settings.validate()?;
        if let Destination::Disk(path) = &target.destination {
            ensure!(
                is_direct_path(path) && identity(path)? == stamp(&self.conn, target_id)?,
                "备份盘离线或身份已变化"
            );
        }
        tool.repository(&target.destination, &settings)?
            .matches(&target.repo_id)?;
        self.check_roots()?;
        ensure!(self.conn.execute("UPDATE protection_targets SET settings=?,next_due=0 WHERE target_id=? AND instance_epoch=? AND active_job IS NULL",
            params![serde_json::to_string(&settings)?,target_id,self.epoch])?==1,"请先等待当前任务结束");
        self.protection_target(target_id)
    }

    /// Record failed access to the local credential provider or sidecar,
    /// before a job can be claimed. Fence a concurrent rotation or pause.
    pub fn mark_protection_unavailable(
        &mut self,
        target_id: &str,
        expected_key_ref: &str,
        force: bool,
    ) -> Result<TargetStatus> {
        self.defer_protection(target_id, expected_key_ref, force, "access")
    }
    pub fn mark_protection_offline(
        &mut self,
        target_id: &str,
        expected_key_ref: &str,
        force: bool,
    ) -> Result<TargetStatus> {
        self.defer_protection(target_id, expected_key_ref, force, "unavailable")
    }
    fn defer_protection(
        &self,
        target_id: &str,
        expected_key_ref: &str,
        force: bool,
        reason: &str,
    ) -> Result<TargetStatus> {
        self.check_roots()?;
        let target = self.protection_target(target_id)?;
        let time = now();
        if target.settings.key_ref != expected_key_ref
            || target.state == "running"
            || (!force && !due(&target, time))
        {
            return Ok(target);
        }
        let attempts = target.attempts.saturating_add(1);
        let state = if reason == "unavailable" {
            "offline"
        } else {
            "retry"
        };
        ensure!(self.conn.execute("UPDATE protection_targets SET state=?,failure=?,attempts=?,last_attempt=?,next_due=?
            WHERE target_id=? AND instance_epoch=? AND active_job IS NULL",
            params![state,reason,attempts,time,time+retry_delay(attempts),target_id,self.epoch])?==1,"目标已失效");
        self.protection_target(target_id)
    }

    pub fn configure_protection(
        &mut self,
        target_id: &str,
        settings: Settings,
    ) -> Result<TargetStatus> {
        self.check_roots()?;
        settings.validate()?;
        let old = self.protection_target(target_id)?;
        ensure!(
            old.settings.key_ref == settings.key_ref,
            "密钥引用需要重新核对后绑定"
        );
        ensure!(self.conn.execute("UPDATE protection_targets SET settings=?,next_due=0 WHERE target_id=? AND instance_epoch=? AND active_job IS NULL",
            params![serde_json::to_string(&settings)?,target_id,self.epoch])?==1,"请先等待当前任务结束");
        self.protection_target(target_id)
    }

    pub fn protection_status(&self) -> Result<Vec<TargetStatus>> {
        self.check_roots()?;
        let mut stmt = self.conn.prepare(
            "SELECT target_id FROM protection_targets WHERE instance_epoch=? ORDER BY rowid",
        )?;
        stmt.query_map([&self.epoch], |r| r.get::<_, String>(0))?
            .map(|target| self.protection_target(&target?))
            .collect()
    }

    fn protection_target(&self, target_id: &str) -> Result<TargetStatus> {
        let (repo_id,destination,stamp,settings,tool_version,next_due,last_attempt,attempts,state,failure)=self.conn.query_row(
            "SELECT repo_id,destination,stamp,settings,tool_version,next_due,last_attempt,attempts,state,failure FROM protection_targets
             WHERE target_id=? AND instance_epoch=?",params![target_id,self.epoch],|r|Ok((r.get(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,
             r.get::<_,String>(3)?,r.get(4)?,r.get(5)?,r.get(6)?,r.get(7)?,r.get(8)?,r.get(9)?)))?;
        let settings = serde_json::from_str(&settings)?;
        let destination = serde_json::from_str(&destination)?;
        let independent = match &destination {
            Destination::Disk(path) => {
                is_direct_path(path)
                    && identity(path).is_ok_and(|n| n == stamp)
                    && volume::independent(&self.media, path)
            }
            Destination::Rest(_) => true,
        };
        let mut stmt=self.conn.prepare("SELECT generation_id,through_seq,phase,snapshot_id,verified_at,checked_at,elapsed_ms,card,
                (SELECT CAST(result AS INTEGER) FROM operation_receipts
                WHERE instance_epoch=?2 AND kind='protection_index' AND operation_id=g.generation_id)
            FROM protection_generations g WHERE target_id=?1 ORDER BY through_seq DESC,rowid DESC")?;
        let mut rows = stmt.query(params![target_id, self.epoch])?;
        let mut history = Vec::new();
        while let Some(row) = rows.next()? {
            history.push(GenerationStatus {
                generation_id: row.get(0)?,
                through_seq: row.get(1)?,
                phase: row.get(2)?,
                snapshot_id: row.get(3)?,
                verified_at: row.get(4)?,
                detached_at: row.get(8)?,
                checked_at: row.get(5)?,
                elapsed_ms: row.get(6)?,
                card: row
                    .get::<_, Option<String>>(7)?
                    .map(|s| serde_json::from_str(&s))
                    .transpose()?,
            });
        }
        let latest = history
            .iter()
            .filter(|g| g.phase == "verified")
            .find_map(|g| g.card.clone());
        let last_verified = history.iter().filter_map(|g| g.verified_at).max();
        let through = latest
            .as_ref()
            .filter(|_| independent)
            .map(|s| s.through_seq)
            .unwrap_or(-1);
        let pending_decisions = self.conn.query_row(
            "SELECT count(*) FROM decisions WHERE decision_rev>0 AND change_seq>?",
            [through],
            |r| r.get(0),
        )?;
        let pending_files = self.conn.query_row(
            &format!("SELECT count(*) {GAPS}"),
            params![independent, target_id],
            |r| r.get(0),
        )?;
        let (exposure_seq, charge_seq) = review::watermarks(&self.conn)?;
        let pending_changes = through != self.change_seq()?
            || latest.as_ref().is_none_or(|s| {
                s.exposure_seq != Some(exposure_seq) || s.charge_seq != Some(charge_seq)
            });
        Ok(TargetStatus {
            target_id: target_id.into(),
            destination,
            settings,
            repo_id,
            state,
            failure,
            next_due,
            last_attempt,
            attempts,
            tool_version,
            independent,
            pending_files,
            pending_decisions,
            pending_changes,
            last_verified,
            latest,
            history,
        })
    }

    /// Called only after export_index restored the independently encrypted
    /// index. Recheck the grant and the returned packet after reacquiring the
    /// writer. Never persist the output path or the separate trusted digest.
    pub fn record_protection_index(
        &self,
        target_id: &str,
        generation_id: &str,
        output: &Path,
        digest: &str,
    ) -> Result<()> {
        let path = self.destination(output)?;
        let stamp = identity(&path)?;
        let card = Restic::read_card(&path, digest)?;
        let target = self.protection_target(target_id)?;
        ensure!(
            target
                .history
                .iter()
                .any(|g| g.generation_id == generation_id
                    && g.phase == "verified"
                    && g.card.as_ref() == Some(&card)),
            "导出的独立索引不属于已核验的目标代次"
        );
        ensure!(
            safe_path(&path, "restic-index/config")?.is_file() && identity(&path)? == stamp,
            "索引目录不可用或已被替换"
        );
        let reference = (target_id, &card);
        if crate::receipt::<i64>(&self.conn, "protection_index", generation_id, &reference)?
            .is_none()
        {
            crate::save_receipt(
                &self.conn,
                "protection_index",
                generation_id,
                &reference,
                &now(),
            )?;
        }
        Ok(())
    }

    /// Orphans intentionally have no asset IDs; they are still required files.
    pub fn protection_missing(
        &self,
        target_id: &str,
        offset: u64,
        limit: u64,
    ) -> Result<Vec<ProtectionGap>> {
        ensure!((1..=256).contains(&limit), "分页长度无效");
        let target = self.protection_target(target_id)?;
        let mut query = self.conn.prepare(&format!(
            "SELECT f.file_id,f.sha256,f.bytes {GAPS} ORDER BY f.file_id LIMIT ?3 OFFSET ?4"
        ))?;
        let mut assets = self.conn.prepare(
            "SELECT DISTINCT asset_id FROM asset_members WHERE file_id=? ORDER BY asset_id",
        )?;
        let mut rows = query.query(params![target.independent, target_id, limit, offset])?;
        let mut gaps = Vec::new();
        while let Some(r) = rows.next()? {
            let file_id: String = r.get(0)?;
            let asset_ids = assets
                .query_map([&file_id], |a| a.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            gaps.push(ProtectionGap {
                file_id,
                asset_ids,
                sha256: r.get(1)?,
                bytes: r.get(2)?,
            });
        }
        Ok(gaps)
    }
}

// No active SQLite handles are sent to the worker. Only the immutable cut
// and append-only original paths are needed outside the writer.
struct Scratch {
    dir: Option<tempfile::TempDir>,
    path: PathBuf,
    stamp: String,
}
impl Scratch {
    fn new(media: &Path) -> Result<Self> {
        let parent = safe_path(media, ".staging")?;
        Self::under(&parent, "protect-")
    }
    fn under(parent: &Path, prefix: &str) -> Result<Self> {
        let dir = tempfile::Builder::new().prefix(prefix).tempdir_in(parent)?;
        let path = crate::checked_root(dir.path())?;
        let stamp = identity(&path)?;
        Ok(Self {
            dir: Some(dir),
            path,
            stamp,
        })
    }
    fn checked(&self) -> Result<&Path> {
        ensure!(
            is_direct_path(&self.path) && identity(&self.path)? == self.stamp,
            "暂存目录已变化"
        );
        Ok(&self.path)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        if self.checked().is_err() {
            if let Some(dir) = self.dir.take() {
                let _ = dir.keep();
            }
        }
    }
}
pub struct ProtectionJob {
    token: String,
    target: TargetStatus,
    stamp: String,
    library_id: String,
    epoch: String,
    media: PathBuf,
    media_stamp: String,
    generation_id: String,
    seq: i64,
    watermarks: (i64, i64),
    cut: Option<Scratch>,
    workspace: Scratch,
    budget: Budget,
    verify: Option<RecoveryCard>,
}
#[derive(Clone, Copy)]
enum PackRisk {
    None,
    Originals,
    Index,
}

pub struct ProtectionReceipt {
    token: String,
    target_id: String,
    epoch: String,
    generation_id: String,
    checked_at: i64,
    elapsed_ms: u64,
    phase: &'static str,
    snapshot_id: Option<String>,
    card: Option<RecoveryCard>,
    failure: Option<&'static str>,
    shared_fault: PackRisk,
    verification: bool,
}

impl ProtectionJob {
    fn validate(&self) -> Result<()> {
        ensure!(
            is_direct_path(&self.media) && identity(&self.media)? == self.media_stamp,
            "原片盘已变化"
        );
        if let Destination::Disk(path) = &self.target.destination {
            ensure!(
                is_direct_path(path)
                    && identity(path)? == self.stamp
                    && independent(path, &self.media),
                "备份盘离线或身份已变化"
            );
        }
        Ok(())
    }
    fn receipt(&self) -> ProtectionReceipt {
        ProtectionReceipt {
            token: self.token.clone(),
            target_id: self.target.target_id.clone(),
            epoch: self.epoch.clone(),
            generation_id: self.generation_id.clone(),
            checked_at: now(),
            elapsed_ms: 0,
            phase: "planned",
            snapshot_id: None,
            card: self.verify.clone(),
            failure: Some("unavailable"),
            shared_fault: PackRisk::None,
            verification: self.verify.is_some(),
        }
    }
    pub fn execute(mut self, tool: &Restic) -> ProtectionReceipt {
        let start = Instant::now();
        let mut result = self.receipt();
        if self.transfer(tool, &mut result).is_ok() {
            result.failure = None;
            result.phase = "verified";
        }
        result.elapsed_ms = start.elapsed().as_millis() as u64;
        result.checked_at = now();
        result
    }
    fn transfer(&mut self, tool: &Restic, out: &mut ProtectionReceipt) -> Result<()> {
        self.validate()?;
        ensure!(
            self.target.tool_version == RESTIC_VERSION,
            "Restic 版本已变化"
        );
        let repo = tool.repository(&self.target.destination, &self.target.settings)?;
        repo.matches(&self.target.repo_id)?;
        let card = if let Some(card) = &self.verify {
            card.validate()?;
            ensure!(
                card.repo_id == self.target.repo_id
                    && card.library_id == self.library_id
                    && card.instance_epoch == self.epoch
                    && card.generation_id == self.generation_id
                    && card.through_seq == self.seq,
                "代次身份错误"
            );
            out.snapshot_id = Some(card.snapshot_id.clone());
            out.failure = Some("listing");
            out.phase = "written";
            if let Err(e) = repo.inspect(&card.snapshot_id, false, None) {
                if !repo.confirmed_absent(&card.snapshot_id) {
                    out.shared_fault = PackRisk::Originals;
                }
                return Err(e);
            }
            card.clone()
        } else {
            out.failure = Some("space");
            self.budget.check_stage(&self.media)?;
            out.failure = Some("seal");
            let cut = self.cut.take().context("缺少一致副本")?;
            let snapshot =
                finish_generation(cut.checked()?, &self.media, self.generation_id.clone())?;
            ensure!(
                snapshot.through_seq == self.seq
                    && (snapshot.exposure_seq, snapshot.charge_seq) == self.watermarks,
                "快照修订或账本水位已变化"
            );
            self.validate()?;
            out.failure = Some("write");
            repo.matches(&self.target.repo_id)?;
            let snapshot_id = repo.snapshot(
                cut.checked()?,
                &format!("mtidy-{}", self.generation_id),
                false,
            )?;
            out.snapshot_id = Some(snapshot_id.clone());
            out.phase = "written";
            out.failure = Some("listing");
            repo.inspect(&snapshot_id, false, Some(cut.checked()?))?;
            let mut card = RecoveryCard {
                schema_version: 2,
                library_id: self.library_id.clone(),
                instance_epoch: self.epoch.clone(),
                generation_id: self.generation_id.clone(),
                through_seq: self.seq,
                exposure_seq: Some(snapshot.exposure_seq),
                charge_seq: Some(snapshot.charge_seq),
                files: snapshot.files as u64,
                repo_id: self.target.repo_id.clone(),
                snapshot_id,
                index_id: String::new(),
                digest: snapshot.digest,
                index_digest: String::new(),
                key_ref: self.target.settings.key_ref.clone(),
                tool_version: RESTIC_VERSION.into(),
            };
            out.failure = Some("index");
            card.write_index(cut.checked()?)?;
            card.index_id = repo.snapshot(
                cut.checked()?,
                &format!("index-{}", self.generation_id),
                true,
            )?;
            out.card = Some(card.clone());
            card
        };
        out.phase = "listed";
        self.validate()?;
        out.failure = Some("index");
        {
            let index = self.workspace.child()?;
            if let Err(e) = repo.read_index(&card.index_id, &card, index.checked()?) {
                if !repo.confirmed_absent(&card.index_id) {
                    out.shared_fault = PackRisk::Index;
                }
                return Err(e);
            }
        }
        out.failure = Some("space");
        self.budget.check_stage(&self.media)?;
        out.failure = Some("readback");
        let restore = self.workspace.child()?;
        out.shared_fault = PackRisk::Originals;
        repo.restore(&card.snapshot_id, restore.checked()?)?;
        card.readback(restore.checked()?)?;
        out.shared_fault = PackRisk::None;
        out.failure = Some("unavailable");
        self.validate()?;
        repo.matches(&self.target.repo_id)?;
        Ok(())
    }
}

fn due(target: &TargetStatus, time: i64) -> bool {
    target.settings.interval_hours > 0
        && target.next_due <= time
        && target.state != "running"
        && (target.pending_changes || target.latest.is_none() || target.state != "verified")
}
fn retry_delay(attempts: u32) -> i64 {
    (60_i64 << attempts.saturating_sub(1).min(11)).min(86400)
}

impl Catalog {
    pub fn begin_protection(
        &mut self,
        target_id: &str,
        force: bool,
    ) -> Result<Option<ProtectionJob>> {
        self.check_roots()?;
        let target = self.protection_target(target_id)?;
        if !force && !due(&target, now()) {
            return Ok(None);
        }
        ensure!(target.state != "running", "该目标正在备份");
        let Some(budget) = self.preflight(&target, None)? else {
            return Ok(None);
        };
        let mut job = self.claim_protection(target, id(), self.change_seq()?, budget, None)?;
        let cut = (|| -> Result<Scratch> {
            let stage = job.workspace.child()?;
            db_backup(&self.conn, &safe_path(stage.checked()?, DATABASE)?)?;
            Ok(stage)
        })();
        match cut {
            Ok(stage) => job.cut = Some(stage),
            Err(e) => {
                let mut failed = job.receipt();
                failed.failure = Some("seal");
                self.finish_protection(failed)?;
                return Err(e);
            }
        }
        Ok(Some(job))
    }

    fn preflight(&self, t: &TargetStatus, verify: Option<&str>) -> Result<Option<Budget>> {
        ensure!(
            !self
                .conn
                .prepare("SELECT 1 FROM protection_targets WHERE active_job IS NOT NULL")?
                .exists([])?,
            "已有保护任务占用暂存区，请等待完成"
        );
        if let Destination::Disk(p) = &t.destination {
            let expected = stamp(&self.conn, &t.target_id)?;
            if !is_direct_path(p) || !identity(p).is_ok_and(|n| n == expected) {
                self.defer_protection(&t.target_id, &t.settings.key_ref, true, "unavailable")?;
                return Ok(None);
            }
        }
        let budget = Budget::new(self, t, verify)?;
        if !budget.enough(self, t).unwrap_or(false) {
            self.defer_protection(&t.target_id, &t.settings.key_ref, true, "space")?;
            return Ok(None);
        }
        Ok(Some(budget))
    }

    pub fn begin_verification(
        &mut self,
        target_id: &str,
        generation_id: &str,
    ) -> Result<ProtectionJob> {
        self.check_roots()?;
        let target = self.protection_target(target_id)?;
        let card = target
            .history
            .iter()
            .find(|r| r.generation_id == generation_id)
            .and_then(|g| g.card.clone())
            .context("该代缺少目标索引，不能直接核验")?;
        let budget = self
            .preflight(&target, Some(generation_id))?
            .context("请检查磁盘连接和可用空间")?;
        self.claim_protection(
            target,
            generation_id.into(),
            card.through_seq,
            budget,
            Some(card),
        )
    }

    fn claim_protection(
        &mut self,
        mut target: TargetStatus,
        generation_id: String,
        seq: i64,
        budget: Budget,
        verify: Option<RecoveryCard>,
    ) -> Result<ProtectionJob> {
        let workspace = Scratch::new(&self.media)?;
        let token = workspace.token()?;
        let stamp = stamp(&self.conn, &target.target_id)?;
        let media_stamp = identity(&self.media)?;
        let watermarks = review::watermarks(&self.conn)?;
        target.history.clear();
        let tx = self.conn.transaction()?;
        ensure!(tx.execute("UPDATE protection_targets SET active_job=?,last_attempt=?,state='running',failure=NULL
         WHERE instance_epoch=? AND target_id=? AND active_job IS NULL",params![token,now(),self.epoch,target.target_id])?==1,"该目标已有任务");
        if verify.is_none() {
            tx.execute("INSERT INTO protection_generations(target_id,generation_id,through_seq,phase) VALUES(?,?,?,'planned')",
                params![target.target_id,generation_id,seq])?;
            tx.execute(
                "INSERT INTO protection_contents(target_id,generation_id,file_id,sha256,bytes)
                SELECT ?,?,file_id,sha256,bytes FROM files",
                params![target.target_id, generation_id],
            )?;
        }
        tx.commit()?;
        Ok(ProtectionJob {
            token,
            target,
            stamp,
            library_id: self.library_id.clone(),
            epoch: self.epoch.clone(),
            media: self.media.clone(),
            media_stamp,
            generation_id,
            seq,
            watermarks,
            cut: None,
            workspace,
            budget,
            verify,
        })
    }

    pub fn finish_protection(&mut self, receipt: ProtectionReceipt) -> Result<TargetStatus> {
        self.check_roots()?;
        let r = receipt;
        ensure!(r.epoch == self.epoch, "旧实例回执已失效");
        let t = self.protection_target(&r.target_id)?;
        let attempts = if r.failure.is_none() {
            0
        } else {
            t.attempts.saturating_add(1)
        };
        let schedule = if attempts == 0 {
            i64::from(t.settings.interval_hours) * 3600
        } else {
            retry_delay(attempts)
        };
        let next = if r.verification {
            t.next_due
        } else {
            r.checked_at + schedule
        };
        let state = if r.failure.is_none() {
            "verified"
        } else if r.failure == Some("unavailable") {
            "offline"
        } else {
            "retry"
        };
        let tx = self.conn.transaction()?;
        ensure!(tx.execute("UPDATE protection_targets SET state=?,active_job=NULL,next_due=?,attempts=?,failure=?
           WHERE target_id=? AND instance_epoch=? AND active_job=?",params![state,next,attempts,r.failure,r.target_id,self.epoch,r.token])?==1,"迟到或已回收的任务");
        let failure = r.failure.is_some();
        if !failure {
            let card = r.card.as_ref().context("未提供恢复引导")?;
            let count: u64 = tx.query_row(
                "SELECT count(*) FROM protection_contents WHERE target_id=? AND generation_id=?",
                params![r.target_id, r.generation_id],
                |row| row.get(0),
            )?;
            ensure!(card.files == count, "恢复件数与冻结范围不符");
        }
        // Content is deduplicated within a repository. Other generations
        // sharing an original, or potentially sharing encrypted index chunks,
        // require a fresh read-back. Keep their previous success timestamps.
        if !matches!(r.shared_fault, PackRisk::None) {
            tx.execute("UPDATE protection_generations SET phase='review'
                WHERE target_id=?1 AND generation_id<>?2 AND phase='verified' AND
                (?3 OR generation_id IN(
                    SELECT c.generation_id FROM protection_contents c JOIN protection_contents failed
                    USING(target_id,file_id) WHERE c.target_id=?1 AND failed.generation_id=?2))",
                params![r.target_id,r.generation_id,matches!(r.shared_fault, PackRisk::Index)])?;
        }
        if failure && r.card.is_none() {
            tx.execute(
                "DELETE FROM protection_contents WHERE target_id=? AND generation_id=?",
                params![r.target_id, r.generation_id],
            )?;
        }
        if r.verification && failure {
            let damaged = !matches!(r.failure, Some("unavailable" | "seal" | "space"));
            tx.execute("UPDATE protection_generations SET checked_at=?,phase=CASE WHEN ? THEN 'degraded' ELSE phase END
                WHERE target_id=? AND generation_id=?",params![r.checked_at,damaged,r.target_id,r.generation_id])?;
        } else {
            let card = r.card.as_ref().map(serde_json::to_string).transpose()?;
            ensure!(tx.execute("UPDATE protection_generations SET phase=?,snapshot_id=?,manifest_sha256=?,file_count=?,card=?,verified_at=?,checked_at=?,elapsed_ms=?
                WHERE target_id=? AND generation_id=?",params![r.phase,r.snapshot_id,r.card.as_ref().map(|c|&c.digest),r.card.as_ref().map(|c|c.files),card,
                    (!failure).then_some(r.checked_at),r.checked_at,r.elapsed_ms,r.target_id,r.generation_id])?==1,"代次已失效");
        }
        tx.commit()?;
        self.protection_target(&r.target_id)
    }

    pub fn run_protection(
        &mut self,
        tool: &Restic,
        target_id: &str,
        force: bool,
    ) -> Result<TargetStatus> {
        self.check_roots()?;
        let t = self.protection_target(target_id)?;
        if (force || due(&t, now())) && t.state != "running" && tool.check_target(&t).is_err() {
            return self.mark_protection_offline(target_id, &t.settings.key_ref, force);
        }
        match self.begin_protection(target_id, force)? {
            Some(job) => self.finish_protection(job.execute(tool)),
            None => self.protection_target(target_id),
        }
    }
    pub fn verify_protection(
        &mut self,
        tool: &Restic,
        target_id: &str,
        generation_id: &str,
    ) -> Result<TargetStatus> {
        let job = self.begin_verification(target_id, generation_id)?;
        self.finish_protection(job.execute(tool))
    }
}
