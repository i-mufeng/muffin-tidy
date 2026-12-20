//! Per-source receipt for a freshly granted portable-device enumeration.
use super::*;
pub(crate) const SCHEMA: &str = r#"
CREATE TABLE portable_batches(
 batch_id TEXT PRIMARY KEY REFERENCES imports(batch_id),
 epoch TEXT NOT NULL,device TEXT NOT NULL,listing_digest TEXT NOT NULL
);
CREATE TABLE portable_items(
 item_id TEXT PRIMARY KEY REFERENCES import_items(item_id),
 callback TEXT NOT NULL,sha256 TEXT,detail TEXT
);
"#;

/// Paths are presentation and grouping metadata. No device name is joined to
/// a local path, and no shell handle or transport token enters the database.
#[derive(Debug, Clone, Serialize)]
pub struct Entry {
    pub path: String,
    /// An inaccessible subdirectory or entry. Its descendants are unknown.
    pub gap: bool,
}

pub struct Stream<'a> {
    pub bytes: u64,
    pub reader: Box<dyn Read + 'a>,
}

/// Implementations keep the transport session local to this call. Read errors
/// must return Err, including a failed final callback after all bytes arrived.
pub trait Device {
    fn open(&mut self, index: usize) -> Result<Stream<'_>>;
}

#[derive(Debug, Serialize)]
pub struct History {
    pub batch_id: String,
    pub device: String,
    pub state: String,
    pub enumeration_complete: bool,
    pub total: u64,
    pub received: u64,
    pub created_at: String,
}
#[derive(Debug, Serialize)]
pub struct Record {
    pub path: String,
    pub actual: Option<String>,
    pub bytes: u64,
    pub callback: String,
    pub outcome: String,
    pub error: Option<String>,
    pub sha256: Option<String>,
}
struct Work {
    index: usize,
    item: String,
    file: Option<String>,
    sha256: Option<String>,
    kind: String,
}

fn listing(device: &str, entries: &[Entry]) -> Result<(String, Vec<usize>)> {
    ensure!(
        !device.trim().is_empty() && !entries.is_empty(),
        "没有可接收的设备项目"
    );
    let mut order: Vec<usize> = (0..entries.len()).collect();
    order.sort_unstable_by_key(|&i| &entries[i].path);
    let mut previous = None;
    let mut hash = Sha256::new();
    hash.update(serde_json::to_vec(device)?);
    for &n in &order {
        let entry = &entries[n];
        ensure!(
            !entry.path.contains(['\\', '\0'])
                && !entry.path.split('/').any(|s| matches!(s, "" | "." | "..")),
            "无法表示设备原始名称"
        );
        ensure!(
            previous != Some(&entry.path),
            "同一目录出现同名项，请缩小选择范围"
        );
        previous = Some(&entry.path);
        hash.update(serde_json::to_vec(entry)?);
    }
    Ok((hex::encode(hash.finalize()), order))
}

impl Catalog {
    pub fn portable_history(&self) -> Result<Vec<History>> {
        self.check_roots()?;
        Ok(self
            .conn
            .prepare(
                "SELECT p.batch_id,p.device,i.state,i.enumeration_state,count(*),
             count(t.file_id),i.created_at FROM portable_batches p
             JOIN imports i USING(batch_id) JOIN import_items t USING(batch_id)
             GROUP BY p.batch_id ORDER BY p.rowid DESC",
            )?
            .query_map([], |r| {
                Ok(History {
                    batch_id: r.get(0)?,
                    device: r.get(1)?,
                    state: r.get(2)?,
                    enumeration_complete: r.get::<_, String>(3)? == "complete",
                    total: r.get(4)?,
                    received: r.get(5)?,
                    created_at: r.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn portable_items(&self, batch: &str, offset: u64, limit: u64) -> Result<Vec<Record>> {
        self.check_roots()?;
        ensure!((1..=256).contains(&limit), "每页 1–256 项");
        Ok(self.conn.prepare("SELECT t.source_relpath,l.relpath,t.bytes,p.callback,t.outcome,
             coalesce(p.detail,t.error),p.sha256 FROM portable_items p JOIN import_items t USING(item_id)
             LEFT JOIN locations l USING(file_id) WHERE t.batch_id=? ORDER BY t.source_relpath LIMIT ? OFFSET ?")?
          .query_map(params![batch,limit,offset],|r|Ok(Record{path:r.get(0)?,actual:r.get(1)?,bytes:r.get(2)?,
              callback:r.get(3)?,outcome:r.get(4)?,error:r.get(5)?,sha256:r.get(6)?}))?
          .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    fn portable_inventory(
        &mut self,
        op: &str,
        device: &str,
        entries: &[Entry],
        digest: &str,
    ) -> Result<String> {
        let batch = id();
        let tx = self.conn.transaction()?;
        save_receipt(&tx, "receive_portable", op, &(digest, None::<&str>), &batch)?;
        let complete = entries.iter().all(|e| !e.gap);
        tx.execute("INSERT INTO imports(batch_id,source_ref,source_identity,source_verify,enumeration_state,state)
           VALUES(?,?,?,'device_unverified',?,'ready')",params![batch,format!("portable/{batch}"),digest,
             if complete {"complete"} else {"partial"}])?;
        tx.execute(
            "INSERT INTO portable_batches VALUES(?,?,?,?)",
            params![batch, self.epoch, device, digest],
        )?;
        {
            let mut register=tx.prepare("INSERT INTO import_items(item_id,batch_id,parent_relpath,source_relpath,kind,bytes,
                source_verify,hidden,outcome,error) VALUES (?,?,?,?,?,0,'device_unverified',0,?,?)")?;
            let mut detail =
                tx.prepare("INSERT INTO portable_items(item_id,callback) VALUES(?,?)")?;
            for entry in entries {
                let item = id();
                let kind = if entry.gap {
                    Kind::Other
                } else {
                    Kind::classify(Path::new(&entry.path))
                };
                let (outcome, callback, error) = match kind {
                    Kind::Other => ("error", "gap", Some("设备项目不可访问或枚举未完成")),
                    Kind::Unknown => ("excluded", "excluded", None),
                    _ => ("candidate", "pending", None),
                };
                register.execute(params![
                    item,
                    batch,
                    entry.path.rsplit_once('/').map(|p| p.0),
                    entry.path,
                    kind.as_str(),
                    outcome,
                    error
                ])?;
                detail.execute(params![item, callback])?;
            }
        }
        bump(&tx)?;
        tx.commit()?;
        Ok(batch)
    }

    fn portable_work(&self, batch: &str, entries: &[Entry], order: &[usize]) -> Result<Vec<Work>> {
        let mut result = Vec::new();
        let mut stmt=self.conn.prepare("SELECT t.item_id,t.source_relpath,t.kind,t.file_id,p.sha256,t.outcome
            FROM import_items t JOIN portable_items p USING(item_id) WHERE t.batch_id=? ORDER BY t.source_relpath")?;
        let mut rows = stmt.query([batch])?;
        for &index in order {
            let r = rows.next()?.context("来源清单缺件")?;
            let entry = &entries[index];
            ensure!(entry.path == r.get::<_, String>(1)?, "来源清单不匹配");
            if entry.gap || r.get::<_, String>(5)? == "excluded" {
                continue;
            }
            result.push(Work {
                index,
                item: r.get(0)?,
                kind: r.get(2)?,
                file: r.get(3)?,
                sha256: r.get(4)?,
            });
        }
        ensure!(rows.next()?.is_none(), "来源清单多出条目");
        // Never mix new content into an interrupted selection until all
        // previously accepted bytes have been re-read from the new grant.
        result.sort_by_key(|w| w.file.is_none());
        Ok(result)
    }

    /// Every retry requires a newly enumerated live source. The immutable
    /// session token, list digest and original paths convey no device access.
    pub fn receive_portable(
        &mut self,
        op: &str,
        device: &str,
        entries: &[Entry],
        resume: Option<&str>,
        source: &mut dyn Device,
        mut progress: impl FnMut(u64) -> bool,
    ) -> Result<ImportReport> {
        self.check_roots()?;
        let (digest, order) = listing(device, entries)?;
        let request = (&digest, resume);
        let job_op = format!("portable:{}", crate::digest(op.as_bytes()));
        if let Some(batch) = receipt::<String>(&self.conn, "receive_portable", op, &request)? {
            let result:Option<String>=self.conn.query_row(
                "SELECT result FROM jobs WHERE kind='import' AND batch_id=? AND instance_epoch=? AND operation_id=?",
                params![batch,self.epoch,job_op], |r|r.get(0)).optional()?.flatten();
            return Ok(serde_json::from_str(
                &result.context("该操作已登记，回执不完整，请核对后重新授权")?,
            )?);
        }
        let batch = if let Some(batch) = resume {
            ensure!(self.conn.prepare("SELECT 1 FROM portable_batches p JOIN imports i USING(batch_id)
                WHERE p.batch_id=? AND p.epoch=? AND p.listing_digest=? AND i.state!='restored' AND i.enumeration_state='complete'")?
                .exists(params![batch,self.epoch,digest])?,"设备或清单已变化，请重新接收为新批次");
            save_receipt(&self.conn, "receive_portable", op, &request, &batch)?;
            batch.to_owned()
        } else {
            self.portable_inventory(op, device, entries, &digest)?
        };
        let work = self.portable_work(&batch, entries, &order)?;
        let marker = Source {
            path: PathBuf::from(format!("portable/{batch}")),
            identity: digest.clone(),
        };
        let claim: Claim<ImportReport> =
            self.claim("import", &job_op, &marker, &request, Some(&batch), "")?;
        let mut cancelled = false;
        for (n, w) in work.iter().enumerate() {
            let mut live = || {
                let ok = progress(n as u64);
                cancelled |= !ok;
                ok
            };
            if !live() {
                break;
            }
            self.check_roots()?;
            renew(&self.conn, &claim.job.job_id, claim.fence, &self.epoch)?;
            self.conn.execute(
                "UPDATE portable_items SET callback=?,detail=NULL WHERE item_id=?",
                params![
                    if w.file.is_some() {
                        "checking"
                    } else {
                        "reading"
                    },
                    w.item
                ],
            )?;
            let result = (|| {
                if w.file.is_none() && self.intent(&w.item)?.is_some() {
                    bail!("上次落位未完成，请重新打开图库核对后再试")
                }
                let mut stream = source
                    .open(w.index)
                    .map_err(|_| anyhow::anyhow!("无法打开设备文件，请检查连接和权限"))?;
                ensure!(
                    stream.bytes <= i64::MAX as u64 && (stream.bytes > 0 || w.kind == "sidecar"),
                    "设备报告的媒体长度异常"
                );
                if let Some(file) = &w.file {
                    let hash = self.pull(&claim, &mut stream, &mut io::sink(), &mut live)?;
                    ensure!(
                        Some(&hash) == w.sha256.as_ref(),
                        "同名文件内容已变，请新建批次"
                    );
                    self.verify_file(file)
                        .context("已接收的本地副本异常，请新建批次")?;
                    self.conn.execute(
                        "UPDATE portable_items SET callback='matched',detail=NULL WHERE item_id=?",
                        [&w.item],
                    )?;
                } else {
                    let input = Input {
                        item: w.item.clone(),
                        rel: entries[w.index].path.clone(),
                        bytes: stream.bytes,
                        fingerprint: String::new(),
                        kind: w.kind.clone(),
                        mtime: None,
                    };
                    self.portable_stage(&claim, &input, &mut stream, &mut live)?;
                }
                Ok::<_, anyhow::Error>(())
            })();
            if let Err(error) = result {
                if error.is::<rusqlite::Error>() {
                    return Err(error);
                }
                let message = if cancelled {
                    "已取消接收".to_owned()
                } else {
                    error.to_string()
                };
                let phase = if cancelled { "cancelled" } else { "error" };
                let tx = self.conn.transaction()?;
                tx.execute(
                    "UPDATE portable_items SET callback=?,detail=? WHERE item_id=? AND (callback!='received' OR sha256 IS NULL)",
                    params![phase, message, w.item],
                )?;
                tx.execute("UPDATE import_items SET outcome='error',error=? WHERE file_id IS NULL AND item_id=?",
                      params![message,w.item])?;
                bump(&tx)?;
                tx.commit()?;
                // Stop at the first failure. A disconnected phone must not
                // convert thousands of pending files to speculative failures.
                break;
            }
        }
        let mut report = self.import_report(&batch)?;
        let problem = self
            .conn
            .prepare(
                "SELECT 1 FROM portable_items p JOIN import_items i USING(item_id)
            WHERE i.batch_id=? AND p.callback IN ('error','cancelled','checking','reading')",
            )?
            .exists([&batch])?;
        let state = if cancelled {
            "cancelled"
        } else if report.copied + report.reused == 0 && !problem && report.enumeration_complete {
            "failed"
        } else if problem || !report.enumeration_complete || report.pending + report.errors != 0 {
            "partial"
        } else {
            "succeeded"
        };
        report.state = state.to_owned();
        self.finish(&claim, state, None, &report)?;
        Ok(report)
    }

    fn pull(
        &self,
        claim: &Claim<ImportReport>,
        stream: &mut Stream<'_>,
        out: &mut dyn Write,
        live: &mut impl FnMut() -> bool,
    ) -> Result<String> {
        let mut hash = Sha256::new();
        let mut buf = vec![0u8; 128 * 1024];
        let mut total = 0u64;
        let mut renewed = Instant::now();
        loop {
            ensure!(live(), "已取消接收");
            let n = stream
                .reader
                .read(&mut buf)
                .context("设备读取中断，请重新连接")?;
            if n == 0 {
                break;
            }
            total += n as u64;
            ensure!(total <= stream.bytes, "设备文件长度增加");
            hash.update(&buf[..n]);
            out.write_all(&buf[..n])
                .context("暂存写入失败，请检查可用空间")?;
            if renewed.elapsed().as_secs() >= 20 {
                renew(&self.conn, &claim.job.job_id, claim.fence, &self.epoch)?;
                renewed = Instant::now();
            }
        }
        ensure!(total == stream.bytes, "设备文件长度不足");
        ensure!(live(), "已取消接收");
        Ok(hex::encode(hash.finalize()))
    }

    fn portable_stage(
        &mut self,
        claim: &Claim<ImportReport>,
        input: &Input,
        stream: &mut Stream<'_>,
        live: &mut impl FnMut() -> bool,
    ) -> Result<()> {
        let job = &claim.job;
        self.discard_incomplete(&input.item)?;
        self.conn.execute(
            "UPDATE import_items SET bytes=?,error=NULL WHERE item_id=? AND file_id IS NULL",
            params![input.bytes, input.item],
        )?;
        ensure!(
            enough_space(
                input.bytes,
                1,
                fs2::available_space(&self.media)?,
                fs2::available_space(&self.root)?
            ),
            "暂存空间不足，请腾出空间后重连"
        );
        let rel = format!(".staging/{}/{}/{}.partial", job.batch_id, input.item, id());
        ensure!(self.conn.execute("INSERT INTO copy_operations(item_id,batch_id,operation_id,root_id,plan_rev,phase,expected_bytes,staged_path)
            VALUES(?,?,?,?,1,'reading',?,?) ON CONFLICT(item_id) DO UPDATE SET
            operation_id=excluded.operation_id,plan_rev=plan_rev+1,expected_bytes=excluded.expected_bytes,
            stage_identity=NULL,staged_path=excluded.staged_path
            WHERE copy_operations.phase='reading' AND copy_operations.root_id=excluded.root_id",
            params![input.item,job.batch_id,job.job_id,self.root_id,input.bytes,rel])?==1,"暂存意图已变化");
        let stage = ensure_parent(&self.media, &rel)?;
        let mut temp = fs::File::options()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&stage)?;
        let identity = stage_id(&temp)?;
        ensure!(self.conn.execute("UPDATE copy_operations SET stage_identity=? WHERE item_id=? AND staged_path=? AND phase='reading'",
            params![identity,input.item,rel])?==1,"暂存意图已失效");
        let digest = self.pull(claim, stream, &mut temp, live)?;
        temp.sync_all()?;
        temp.rewind()?;
        ensure!(
            self.readback(&mut temp, Some(claim))? == digest
                && temp.metadata()?.len() == input.bytes,
            "设备副本回读不符"
        );
        drop(temp);
        sync_parent(&stage)?;
        ensure!(
            stage_id(&attributes(&stage)?)? == identity,
            "设备暂存身份已变化"
        );
        self.check_roots()?;
        ensure!(live(), "已取消接收");
        let dest = new_name(input, &job.batch_id, &digest);
        let tx = self.conn.transaction()?;
        renew(&tx, &job.job_id, claim.fence, &self.epoch)?;
        ensure!(tx.execute("UPDATE copy_operations SET phase='verified',source_sha256=?,final_path=?,path_key=?
            WHERE item_id=? AND stage_identity=? AND phase='reading'",
            params![digest,dest,dest.to_lowercase(),input.item,identity])?==1,"暂存状态已过期");
        tx.execute(
            "UPDATE portable_items SET callback='received',sha256=?,detail=NULL WHERE item_id=?",
            params![digest, input.item],
        )?;
        tx.commit()?;
        checkpoint("verified");
        let intent = self.intent(&input.item)?.context("找不到预留位置")?;
        self.publish(&intent, Some(claim))
    }
}
