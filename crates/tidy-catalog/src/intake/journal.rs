//! Per-member durable intent. A hard link publishes a verified, same-volume
//! stage without replacing any existing directory entry. Its identity survives
//! a crash between publication and the SQLite receipt.
pub mod portable;
use super::*;
use anyhow::bail;
use identity::{attributes, open_source, stage_id};
use sha2::{Digest, Sha256};
use std::io::{self, Read, Seek, Write};
use std::time::Instant;
use tidy_core::staging::hash_reader;

fn checkpoint(_name: &str) {
    #[cfg(test)]
    super::faults::checkpoint(_name)
}

#[derive(Debug)]
struct Input {
    item: String,
    rel: String,
    bytes: u64,
    fingerprint: String,
    kind: String,
    mtime: Option<i64>,
}

struct Intent {
    item: String,
    batch: String,
    bytes: u64,
    digest: String,
    stage: String,
    identity: String,
    dest: String,
}

fn ensure_parent(root: &Path, rel: &str) -> Result<PathBuf> {
    let mut prefix = String::new();
    for piece in rel.split('/').take(rel.matches('/').count()) {
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(piece);
        let path = safe_path(root, &prefix)?;
        match fs::create_dir(&path) {
            Ok(()) => sync_parent(&path)?,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
        ensure!(safe_path(root, &prefix)?.is_dir(), "输出目录不可用");
    }
    safe_path(root, rel)
}

fn sync_parent(_path: &Path) -> Result<()> {
    #[cfg(unix)]
    fs::File::open(_path.parent().context("缺少父目录")?)?.sync_all()?;
    Ok(())
}

fn new_name(input: &Input, batch: &str, digest: &str) -> String {
    let date = input
        .mtime
        .and_then(chrono::DateTime::from_timestamp_millis)
        .filter(|t| (1..=9999).contains(&chrono::Datelike::year(t)));
    let prefix = match input.kind.as_str() {
        "video" => "Vdo",
        "sidecar" => "Sidecar",
        "unknown" => "File",
        _ => "Img",
    };
    // Archive names are generated, never joined from an untrusted camera name.
    // Retain the original name and extension in import_items. Explicit unknowns
    // have inert names in the managed root, even if their source is executable.
    let ext = if input.kind == "unknown" {
        "bin"
    } else {
        Path::new(&input.rel)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("bin")
    }
    .to_ascii_lowercase();
    let stem = if let Some(dt) = date {
        format!(
            "Originals/{}/{prefix}-{}",
            dt.format("%Y/%m"),
            dt.format("%Y%m%d%H%M%S")
        )
    } else {
        format!("Originals/Undated/{batch}/{prefix}")
    };
    format!("{stem}-{}-{}.{ext}", &digest[..12], id())
}

// Reuse the core hash implementation without allowing a long video readback
// on a slow drive to exhaust the current writer's lease.
struct LeasedReader<'a> {
    file: &'a mut fs::File,
    cat: &'a Catalog,
    claim: &'a Claim<ImportReport>,
    renewed: Instant,
    failure: Option<anyhow::Error>,
}
impl Read for LeasedReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.renewed.elapsed().as_secs() >= 20 {
            if let Err(e) = renew(
                &self.cat.conn,
                &self.claim.job.job_id,
                self.claim.fence,
                &self.cat.epoch,
            ) {
                self.failure = Some(e);
                return Err(io::Error::other("无法续租"));
            }
            self.renewed = Instant::now();
        }
        self.file.read(buffer)
    }
}

impl Catalog {
    fn readback(&self, file: &mut fs::File, claim: Option<&Claim<ImportReport>>) -> Result<String> {
        let Some(claim) = claim else {
            return Ok(hex::encode(hash_reader(file)?));
        };
        let mut reader = LeasedReader {
            file,
            cat: self,
            claim,
            renewed: Instant::now(),
            failure: None,
        };
        let result = hash_reader(&mut reader);
        if let Some(e) = reader.failure {
            return Err(e);
        }
        Ok(hex::encode(result?))
    }

    fn verify_content(
        &self,
        path: &Path,
        expected: &Intent,
        claim: Option<&Claim<ImportReport>>,
    ) -> Result<()> {
        let mut file = open_source(path)?;
        let stamp = fingerprint(&file, expected.bytes)?;
        ensure!(stage_id(&file)? == expected.identity, "无法核实文件归属");
        ensure!(
            self.readback(&mut file, claim)? == expected.digest
                && fingerprint(&file, expected.bytes)? == stamp
                && fingerprint(&attributes(path)?, expected.bytes)? == stamp,
            "位置内容或身份不符"
        );
        Ok(())
    }
}

fn remove_stage(root: &Path, rel: &str, stamp: &str) -> Result<()> {
    ensure!(
        rel.starts_with(".staging/") && rel.ends_with(".partial"),
        "暂存位置异常"
    );
    let path = safe_path(root, rel)?;
    if path.try_exists()? {
        ensure!(
            stage_id(&attributes(&path)?)? == stamp,
            "暂存文件已被替换，保留现场"
        );
        fs::remove_file(path)?;
    }
    Ok(())
}

impl Catalog {
    pub fn start_import(&mut self, op: &str, batch: &str, source: &Path) -> Result<ImportReport> {
        self.start_import_with(op, batch, source, |_| true)
    }
    pub fn start_import_with(
        &mut self,
        op: &str,
        batch: &str,
        source: &Path,
        progress: impl FnMut(u64) -> bool,
    ) -> Result<ImportReport> {
        self.check_roots()?;
        ensure!(
            self.import_report(batch)?.origin.is_none(),
            "请从设备接收或无线收件箱重新核对专用批次"
        );
        self.start_validated_import(op, batch, source, progress)
    }
    pub(crate) fn start_validated_import(
        &mut self,
        op: &str,
        batch: &str,
        source: &Path,
        mut progress: impl FnMut(u64) -> bool,
    ) -> Result<ImportReport> {
        let source = Source::new(self, source)?;
        let claim = self.claim(
            "import",
            op,
            &source,
            &(batch, &source.path, &source.identity),
            Some(batch),
            "",
        )?;
        if let Some(result) = claim.result {
            return Ok(result);
        }
        // A partial write can itself occupy the space needed to retry it.
        // Only remove our own incomplete stages after reauthorizing a source.
        let stale=self.conn.prepare("SELECT item_id FROM copy_operations WHERE root_id=? AND batch_id=? AND phase='reading'")?
            .query_map(params![self.root_id,batch],|r|r.get::<_,String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for item in stale {
            if let Err(e) = self.discard_incomplete(&item) {
                if e.is::<rusqlite::Error>() {
                    return Err(e);
                }
                self.note_error(&item, &e)?;
            }
        }
        // Recompute the upper bound for the remaining *unverified* bytes.
        // Already verified stages occupy their own space and need only a link.
        let (bytes, count): (u64, u64) = self.conn.query_row(
            "SELECT coalesce(sum(i.bytes),0), count(*) FROM import_items i
             LEFT JOIN copy_operations c USING(item_id)
             WHERE i.batch_id=? AND i.source_fingerprint IS NOT NULL
             AND i.file_id IS NULL AND c.phase IS NOT 'verified'",
            [batch],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if count > 0
            && !enough_space(
                bytes,
                count,
                fs2::available_space(&self.media)?,
                fs2::available_space(&self.root)?,
            )
        {
            let mut result = self.import_report(batch)?;
            result.state = "blocked".into();
            self.finish(&claim, "blocked", None, &result)?;
            return Ok(result);
        }
        let mut after = String::new();
        let mut done = 0;
        let mut cancelled = false;
        while let Some(input) = self.next_input(batch, &after)? {
            after.clone_from(&input.rel);
            if !progress(done) {
                cancelled = true;
                break;
            }
            self.check_roots()?;
            if let Err(error) = source.verify() {
                self.note_error(&input.item, &error)?;
                break;
            }
            renew(&self.conn, &claim.job.job_id, claim.fence, &self.epoch)?;
            let mut active = || {
                let ok = progress(done);
                cancelled |= !ok;
                ok
            };
            match self.accept(&claim, &source, &input, &mut active) {
                Ok(()) => {}
                Err(error) if error.is::<rusqlite::Error>() => return Err(error),
                Err(error) if cancelled => {
                    self.note_error(&input.item, &error)?;
                    break;
                }
                Err(error) => {
                    self.note_error(&input.item, &error)?;
                    if error
                        .downcast_ref::<io::Error>()
                        .is_some_and(|e| e.kind() == io::ErrorKind::StorageFull)
                    {
                        break;
                    }
                }
            }
            done += 1;
        }
        let mut result = self.import_report(batch)?;
        let state = if cancelled {
            "cancelled"
        } else if result.pending > 0 {
            "blocked"
        } else if result.errors > 0 || !result.enumeration_complete {
            if result.copied + result.reused > 0 {
                "partial"
            } else {
                "failed"
            }
        } else {
            "succeeded"
        };
        result.state = state.into();
        self.finish(&claim, state, None, &result)?;
        checkpoint("response");
        Ok(result)
    }

    fn next_input(&self, batch: &str, after: &str) -> Result<Option<Input>> {
        Ok(self.conn.query_row("SELECT item_id,source_relpath,bytes,source_fingerprint,kind,mtime_ms
            FROM import_items WHERE batch_id=? AND source_relpath>? AND source_fingerprint IS NOT NULL
            AND outcome IN ('candidate','error') ORDER BY source_relpath LIMIT 1",
            params![batch,after], |row|Ok(Input{item:row.get(0)?,rel:row.get(1)?,bytes:row.get(2)?,
                fingerprint:row.get(3)?,kind:row.get(4)?,mtime:row.get(5)?})).optional()?)
    }

    fn note_error(&mut self, item: &str, error: &anyhow::Error) -> Result<()> {
        let tx = self.conn.transaction()?;
        let changed = tx.execute(
            "UPDATE import_items SET error=?1,outcome='error' WHERE item_id=?2 AND file_id IS NULL
            AND (error IS NOT ?1 OR outcome!='error')",
            params![format!("{error:#}"), item],
        )?;
        if changed > 0 {
            bump(&tx)?;
        }
        tx.commit()?;
        Ok(())
    }

    fn intent(&self, item: &str) -> Result<Option<Intent>> {
        Ok(self.conn.query_row("SELECT item_id,batch_id,expected_bytes,source_sha256,staged_path,stage_identity,final_path
            FROM copy_operations WHERE item_id=? AND root_id=? AND phase='verified'",params![item,self.root_id],
            |r|Ok(Intent{item:r.get(0)?,batch:r.get(1)?,bytes:r.get(2)?,digest:r.get(3)?,stage:r.get(4)?,identity:r.get(5)?,dest:r.get(6)?})).optional()?)
    }

    fn accept(
        &mut self,
        claim: &Claim<ImportReport>,
        source: &Source,
        input: &Input,
        active: &mut impl FnMut() -> bool,
    ) -> Result<()> {
        if let Some(intent) = self.intent(&input.item)? {
            // Resolve any complete receipt before considering a source retry.
            // An unrelated target is never adopted, even with matching bytes.
            let stage = safe_path(&self.media, &intent.stage)?;
            let dest = safe_path(&self.media, &intent.dest)?;
            if stage.try_exists()? || dest.try_exists()? {
                return self.publish(&intent, Some(claim));
            }
        }
        self.discard_incomplete(&input.item)?;
        let job = &claim.job;
        let rel = format!(".staging/{}/{}.partial", job.batch_id, id());
        let src = safe_path(&source.path, &input.rel)?;
        let mut file = open_source(&src)?;
        ensure!(
            fingerprint(&file, input.bytes)? == input.fingerprint,
            "来源已换件，请重新盘点"
        );
        if !enough_space(
            input.bytes,
            1,
            fs2::available_space(&self.media)?,
            fs2::available_space(&self.root)?,
        ) {
            return Err(io::Error::new(io::ErrorKind::StorageFull, "剩余空间不足").into());
        }
        ensure!(self.conn.execute("INSERT INTO copy_operations(item_id,batch_id,operation_id,root_id,plan_rev,phase,expected_bytes,staged_path)
            VALUES(?,?,?,?,1,'reading',?,?) ON CONFLICT(item_id) DO UPDATE SET
            operation_id=excluded.operation_id,plan_rev=plan_rev+1,phase='reading',stage_identity=NULL,
            staged_path=excluded.staged_path,source_sha256=NULL,final_path=NULL,path_key=NULL
            WHERE copy_operations.phase!='registered' AND copy_operations.root_id=excluded.root_id",
            params![input.item,job.batch_id,job.job_id,self.root_id,input.bytes,rel])?==1,"暂存意图不属于当前根");
        let stage = ensure_parent(&self.media, &rel)?;
        let mut temp = fs::File::options()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&stage)?;
        let identity = stage_id(&temp)?;
        ensure!(self.conn.execute("UPDATE copy_operations SET stage_identity=? WHERE item_id=? AND staged_path=? AND phase='reading'",
            params![identity,input.item,rel])?==1,"暂存意图已失效");
        let mut buffer = [0u8; 64 * 1024];
        let mut hash = Sha256::new();
        let mut copied = 0u64;
        let mut renewed = Instant::now();
        loop {
            let n = match file.read(&mut buffer) {
                Ok(0) => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Ok(n) => n,
                Err(e) => return Err(e.into()),
            };
            copied += n as u64;
            ensure!(copied <= input.bytes, "读取期间源文件变长");
            hash.update(&buffer[..n]);
            temp.write_all(&buffer[..n])?;
            if copied == n as u64 {
                checkpoint("reading");
            }
            if renewed.elapsed().as_secs() >= 20 {
                ensure!(active(), "已取消接收");
                renew(&self.conn, &job.job_id, claim.fence, &self.epoch)?;
                renewed = Instant::now();
            }
        }
        ensure!(
            copied == input.bytes
                && fingerprint(&file, input.bytes)? == input.fingerprint
                && fingerprint(&attributes(&src)?, input.bytes)? == input.fingerprint,
            "读取期间源文件变化"
        );
        let digest = hex::encode(hash.finalize());
        crate::inbox::check_manifest(&self.conn, &input.item, &digest)?;
        temp.sync_all()?;
        temp.rewind()?;
        ensure!(
            self.readback(&mut temp, Some(claim))? == digest
                && temp.metadata()?.len() == input.bytes,
            "暂存读回校验失败"
        );
        let metadata = file.metadata()?;
        if let Err(e) = filetime::set_file_handle_times(
            &temp,
            None,
            Some(filetime::FileTime::from_last_modification_time(&metadata)),
        ) {
            self.conn.execute(
                "UPDATE import_items SET error=? WHERE item_id=?",
                params![format!("时间未保留：{e}"), input.item],
            )?;
        }
        temp.sync_all()?;
        // Setting an old modification time may also move the birth time.
        // Refresh the witness from the original open handle, never by name.
        let verified_identity = stage_id(&temp)?;
        drop(temp);
        sync_parent(&stage)?;
        source.verify()?;
        ensure!(
            fingerprint(&attributes(&src)?, input.bytes)? == input.fingerprint
                && stage_id(&attributes(&stage)?)? == verified_identity,
            "暂存或来源身份已变化"
        );
        self.check_roots()?;
        let dest = new_name(input, &job.batch_id, &digest);
        let tx = self.conn.transaction()?;
        renew(&tx, &job.job_id, claim.fence, &self.epoch)?;
        ensure!(tx.execute("UPDATE copy_operations SET phase='verified',source_sha256=?,final_path=?,path_key=?,stage_identity=?
            WHERE item_id=? AND stage_identity=? AND phase='reading'", params![digest,dest,dest.to_lowercase(),verified_identity,input.item,identity])?==1,
            "暂存状态已过期");
        tx.commit()?;
        checkpoint("verified");
        let intent = self.intent(&input.item)?.context("找不到预留位置")?;
        self.publish(&intent, Some(claim))
    }

    // Don't turn a transient sharing violation into a permanent relocation.
    // Only proven missing or inconsistent content can be replaced by a new
    // location. The old directory entry is always left in place.
    fn reusable(
        &mut self,
        key: &str,
        intent: &Intent,
        claim: Option<&Claim<ImportReport>>,
    ) -> Result<bool> {
        let existing: Option<(String, String)> = self
            .conn
            .query_row(
                "SELECT relpath,health FROM locations WHERE file_id=? AND root_id=?",
                params![key, self.root_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((rel, health)) = existing else {
            return Ok(false);
        };
        ensure!(rel.starts_with("Originals/"), "受管位置越界");
        let path = safe_path(&self.media, &rel)?;
        let ok = match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() && meta.len() == intent.bytes => {
                let mut file = open_source(&path)?;
                let stamp = fingerprint(&file, intent.bytes)?;
                let digest = self.readback(&mut file, claim)?;
                ensure!(
                    fingerprint(&file, intent.bytes)? == stamp
                        && fingerprint(&attributes(&path)?, intent.bytes)? == stamp,
                    "现有原件读取时发生变化"
                );
                digest == intent.digest
            }
            Ok(_) => false,
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) => return Err(e.into()),
        };
        self.check_roots()?;
        if !ok && health == "healthy" {
            let tx = self.conn.transaction()?;
            tx.execute(
                "UPDATE locations SET health='damaged' WHERE file_id=?",
                [key],
            )?;
            bump(&tx)?;
            tx.commit()?;
        }
        Ok(ok)
    }

    fn publish(&mut self, intent: &Intent, claim: Option<&Claim<ImportReport>>) -> Result<()> {
        self.check_roots()?;
        ensure!(
            intent
                .stage
                .starts_with(&format!(".staging/{}/", intent.batch))
                && intent.dest.starts_with("Originals/"),
            "未知暂存或目标归属"
        );
        let stage = safe_path(&self.media, &intent.stage)?;
        let dest = safe_path(&self.media, &intent.dest)?;
        let prior: Option<String> = self
            .conn
            .query_row(
                "SELECT file_id FROM files WHERE sha256=? AND bytes=?",
                params![intent.digest, intent.bytes],
                |r| r.get(0),
            )
            .optional()?;
        let final_exists = dest.try_exists()?;
        let reuse = if final_exists {
            false
        } else if let Some(key) = &prior {
            self.reusable(key, intent, claim)?
        } else {
            false
        };
        if !reuse {
            if !final_exists {
                self.verify_content(&stage, intent, claim)?;
                self.check_roots()?;
                ensure_parent(&self.media, &intent.dest)?;
                if let Some(claim) = claim {
                    renew(&self.conn, &claim.job.job_id, claim.fence, &self.epoch)?;
                }
                fs::hard_link(&stage, &dest)
                    .context("同卷排他落位失败，请确认介质支持硬链接且目标未被占用")?;
                sync_parent(&dest)?;
                checkpoint("published");
            }
            // A crash may have left just the target or both names. Require
            // the reserved handle identity AND the original source digest.
            self.verify_content(&dest, intent, claim)?;
        }
        self.check_roots()?;
        let key = prior.unwrap_or_else(id);
        let outcome = if reuse { "reused" } else { "copied" };
        let tx = self.conn.transaction()?;
        if let Some(claim) = claim {
            renew(&tx, &claim.job.job_id, claim.fence, &self.epoch)?;
        }
        let seq = bump(&tx)?;
        tx.execute("INSERT INTO files(file_id,sha256,bytes) VALUES (?,?,?) ON CONFLICT(sha256,bytes) DO NOTHING",
            params![key,intent.digest,intent.bytes])?;
        if !reuse {
            tx.execute("INSERT INTO locations(file_id,root_id,relpath,path_key,health,verified_at) VALUES (?,?,?,?,'healthy',CURRENT_TIMESTAMP)
                ON CONFLICT(file_id) DO UPDATE SET root_id=excluded.root_id,relpath=excluded.relpath,path_key=excluded.path_key,
                health='healthy',verified_at=CURRENT_TIMESTAMP",
                params![key,self.root_id,intent.dest,intent.dest.to_lowercase()])?;
            tx.execute(
                "INSERT OR IGNORE INTO backup_pending(file_id,change_seq) VALUES (?,?)",
                params![key, seq],
            )?;
        } else {
            tx.execute(
                "UPDATE locations SET health='healthy',verified_at=CURRENT_TIMESTAMP WHERE file_id=?",
                [&key],
            )?;
        }
        ensure!(
            tx.execute(
                "UPDATE import_items SET outcome=?,file_id=?,
                    error=CASE WHEN error LIKE '时间未保留%' THEN error END
                    WHERE item_id=? AND file_id IS NULL",
                params![outcome, key, intent.item]
            )? == 1,
            "来源已登记"
        );
        ensure!(
            tx.execute(
                "UPDATE copy_operations SET phase='registered',receipt=?1,
                    final_path=(SELECT relpath FROM locations WHERE file_id=?1),
                    path_key=(SELECT path_key FROM locations WHERE file_id=?1)
            WHERE item_id=?2 AND root_id=?3 AND phase='verified'",
                params![key, intent.item, self.root_id]
            )? == 1,
            "接收回执状态不符"
        );
        tx.commit()?;
        checkpoint("registered");
        self.cleanup_registered(&intent.item, true)?;
        Ok(())
    }

    fn discard_incomplete(&self, item: &str) -> Result<()> {
        let paths: Option<(String, String)> = self
            .conn
            .query_row(
                "SELECT staged_path,stage_identity FROM copy_operations
            WHERE item_id=? AND root_id=? AND phase='reading' AND stage_identity IS NOT NULL",
                params![item, self.root_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((path, identity)) = paths {
            remove_stage(&self.media, &path, &identity)?;
        }
        Ok(())
    }

    fn cleanup_registered(&self, item: &str, just_verified: bool) -> Result<()> {
        let paths: Option<(String, String, String)> = self
            .conn
            .query_row(
                "SELECT staged_path,stage_identity,receipt FROM copy_operations
            WHERE item_id=? AND root_id=? AND phase='registered' AND staged_path IS NOT NULL",
                params![item, self.root_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        if let Some((path, identity, key)) = paths {
            // Cleanup never turns a successful copy into an error or removes
            // an unrelated path. A failed cleanup can be retried on reopen.
            let available = if just_verified {
                self.file_path(&key)
            } else {
                self.verify_file(&key)
            };
            if available.is_ok() && remove_stage(&self.media, &path, &identity).is_ok() {
                self.conn.execute(
                    "UPDATE copy_operations SET staged_path=NULL WHERE item_id=?",
                    [item],
                )?;
            }
        }
        Ok(())
    }

    /// Never consult stored external paths during recovery. A completed
    /// snapshot can be reconciled without re-opening the camera or phone.
    pub fn recover_imports(&mut self) -> Result<u64> {
        self.check_roots()?;
        let ids=self.conn.prepare("SELECT item_id,phase FROM copy_operations WHERE root_id=? AND staged_path IS NOT NULL")?
            .query_map([&self.root_id],|r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut recovered = 0;
        for (item, phase) in ids {
            match phase.as_str() {
                "registered" => self.cleanup_registered(&item, false)?,
                "verified" => {
                    let intent = self.intent(&item)?.context("缺少已核验的暂存记录")?;
                    match self.publish(&intent, None) {
                        Ok(()) => recovered += 1,
                        Err(e) if e.is::<rusqlite::Error>() => return Err(e),
                        Err(e) => self.note_error(&item, &e)?,
                    }
                }
                "reading" => {
                    self.note_error(&item, &anyhow::anyhow!("来源尚未核验，请重新选择来源目录"))?
                }
                _ => bail!("未知接收阶段"),
            }
        }
        // No renewed source grant is needed to close an already complete
        // batch. Retain immutable responses issued before a later retry.
        let finished=self.conn.prepare("SELECT batch_id FROM imports i
            WHERE state IN ('running','blocked','failed','partial') AND enumeration_state='complete'
              AND NOT EXISTS(SELECT 1 FROM portable_items p JOIN import_items t USING(item_id)
                WHERE t.batch_id=i.batch_id AND p.callback NOT IN ('received','matched','excluded'))
              AND EXISTS(SELECT 1 FROM import_items WHERE batch_id=i.batch_id AND outcome IN ('copied','reused'))
              AND NOT EXISTS(SELECT 1 FROM import_items WHERE batch_id=i.batch_id AND outcome IN ('candidate','error'))")?
            .query_map([],|r|r.get::<_,String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut results = Vec::with_capacity(finished.len());
        for batch in finished {
            let mut report = self.import_report(&batch)?;
            report.state = "succeeded".into();
            results.push(report);
        }
        let tx = self.conn.transaction()?;
        for report in &results {
            tx.execute(
                "UPDATE imports SET state='succeeded' WHERE batch_id=?",
                [&report.batch_id],
            )?;
            tx.execute("UPDATE jobs SET state='succeeded',lease_until=NULL,result=?
                WHERE batch_id=? AND kind='import' AND result IS NULL AND state IN ('running','blocked')",
                params![serde_json::to_string(report)?,report.batch_id])?;
        }
        tx.execute(
            "UPDATE jobs SET state='blocked',lease_until=NULL WHERE state='running'",
            [],
        )?;
        if tx.execute(
            "UPDATE imports SET state='blocked' WHERE state='running'",
            [],
        )? > 0
            || !results.is_empty()
        {
            bump(&tx)?;
        }
        tx.commit()?;
        Ok(recovered)
    }
}

#[test]
fn slow_readback_renews_its_own_fence_and_stops_after_reclaim() -> Result<()> {
    use std::time::Duration;
    let index = tempfile::tempdir()?;
    let media = tempfile::tempdir()?;
    let source = tempfile::tempdir()?;
    let mut cat = Catalog::create(index.path(), media.path())?;
    let src = source.path().canonicalize()?;
    let path = src.join("example.mov");
    fs::write(&path, b"video")?;
    let batch = cat
        .inventory_source("observe", &src, &Default::default())?
        .batch_id;
    let source = Source::new(&cat, &src)?;
    let claim = cat.claim::<ImportReport>("import", "reader", &source, &batch, Some(&batch), "")?;
    let mut file = fs::File::open(&path)?;
    let elapsed = Instant::now() - Duration::from_secs(25);
    let mut reader = LeasedReader {
        file: &mut file,
        cat: &cat,
        claim: &claim,
        renewed: elapsed,
        failure: None,
    };
    cat.conn.execute(
        "UPDATE jobs SET lease_until=unixepoch()+5 WHERE state='running'",
        [],
    )?;
    let mut buf = [0; 1];
    reader.read_exact(&mut buf)?;
    let remaining: i64 = cat.conn.query_row(
        "SELECT lease_until-unixepoch() FROM jobs WHERE state='running'",
        [],
        |r| r.get(0),
    )?;
    assert!(remaining > 240);
    cat.conn
        .execute("UPDATE jobs SET fence=fence+1 WHERE state='running'", [])?;
    reader.renewed = elapsed;
    assert!(reader.read_exact(&mut buf).is_err());
    assert!(reader.failure.is_some());
    Ok(())
}
