use super::*;
use manifest::{Observation, Submission};
use tidy_core::discovery::Kind;

impl Catalog {
    // Use a single transaction for the device manifest and all journal rows.
    // There is no state in which unbound candidates can be imported.
    fn prepare_inbox(
        &mut self,
        m: &Submission,
        rows: &[Observation],
        existing: Option<Existing>,
    ) -> Result<String> {
        self.check_roots()?;
        let (root, stamp) = directory_identity(&m.root)?;
        let path = root.to_str().context("批次目录不可用")?;
        let tx = self.conn.transaction()?;
        let version = bump(&tx)?;
        let batch = if let Some(old) = existing {
            // A restore drops active jobs. A freshly granted source with the
            // same fully verified manifest may resume only the missing files.
            tx.execute(
                "UPDATE imports SET source_ref=?,source_identity=?,state='ready' WHERE batch_id=?",
                params![path, stamp, old.import_id],
            )?;
            tx.execute(
                "UPDATE inbox_batches SET change_seq=? WHERE batch_id=?",
                params![version, old.import_id],
            )?;
            for (file, row) in m.files.iter().zip(rows) {
                tx.execute("UPDATE import_items SET source_fingerprint=?,mtime_ms=? WHERE batch_id=? AND source_relpath=? AND file_id IS NULL",
                    params![row.fingerprint,row.modified,old.import_id,file.path])?;
            }
            old.import_id
        } else {
            let batch = id();
            tx.execute("INSERT INTO imports(batch_id,source_ref,source_identity,source_verify,enumeration_state,state)
                VALUES(?,?,?,'device_unverified','complete','ready')",params![batch,path,stamp])?;
            tx.execute("INSERT INTO inbox_batches(device_id,submission_id,manifest_digest,batch_id,change_seq)
                VALUES(?,?,?,?,?)",params![m.key.device_id,m.key.batch_id,m.key.manifest_digest,batch,version])?;
            for (file, row) in m.files.iter().zip(rows) {
                let item = id();
                let kind = Kind::classify(Path::new(&file.path)).as_str();
                let parent = file.path.rsplit_once('/').map(|(p, _)| p);
                tx.execute("INSERT INTO import_items(item_id,batch_id,parent_relpath,source_relpath,kind,bytes,mtime_ms,source_fingerprint,source_verify,hidden,outcome)
                    VALUES(?,?,?,?,?,?,?,?,'device_unverified',0,'candidate')",
                    params![item,batch,parent,file.path,kind,file.bytes,row.modified,row.fingerprint])?;
                tx.execute(
                    "INSERT INTO inbox_entries VALUES(?,?)",
                    params![item, file.sha256],
                )?;
            }
            batch
        };
        tx.commit()?;
        Ok(batch)
    }

    fn check_received(
        &self,
        batch: &str,
        m: &Submission,
        progress: &mut impl FnMut(u64) -> bool,
    ) -> Result<()> {
        let mut stmt = self.conn.prepare(
            "SELECT i.source_relpath,i.file_id,f.bytes,f.sha256,e.sha256
             FROM import_items i JOIN files f USING(file_id) JOIN inbox_entries e USING(item_id)
             WHERE i.batch_id=? ORDER BY i.source_relpath",
        )?;
        let mut rows = stmt.query([batch])?;
        for (i, file) in m.files.iter().enumerate() {
            ensure!(progress(i as u64), "已暂停收件");
            let row = rows.next()?.context("仍有未收件的文件")?;
            ensure!(
                row.get::<_, String>(0)? == file.path
                    && row.get::<_, u64>(2)? == file.bytes
                    && row.get::<_, String>(3)? == file.sha256
                    && row.get::<_, String>(4)? == file.sha256,
                "已登记原件与完成清单不符"
            );
            self.verify_file(&row.get::<_, String>(1)?)?;
        }
        ensure!(rows.next()?.is_none(), "登记条目超出清单范围");
        ensure!(progress(m.files.len() as u64), "已暂停收件");
        Ok(())
    }

    /// The (device, batch) identity is durable across restarts and restores.
    /// Operation IDs cannot be reused to switch submissions. An interruption
    /// after registration resumes the same journal even with a fresh ID.
    pub fn receive_inbox_with(
        &mut self,
        op: &str,
        source: &Path,
        key: &BatchKey,
        mut progress: impl FnMut(u64) -> bool,
    ) -> Result<InboxReceipt> {
        let (root, stamp) = self.inbox_source(source)?;
        let m = manifest::load(&root, &key.device_id, &key.batch_id)?;
        ensure!(m.key == *key, "完成清单已变化，请刷新后重新确认");
        let prior = self.registered(key)?;
        if receipt::<bool>(&self.conn, "inbox", op, key)?.is_none() {
            save_receipt(&self.conn, "inbox", op, key, &true)?;
        }
        if let Some(saved) = prior.as_ref().and_then(|p| p.receipt.as_ref()) {
            self.check_received(&saved.import_id, &m, &mut progress)?;
            return Ok(saved.clone());
        }
        let unchanged = || -> Result<()> {
            ensure!(directory_identity(&root)?.1 == stamp, "收件箱目录已变化");
            ensure!(
                manifest::load(&root, &key.device_id, &key.batch_id)?.key == *key,
                "完成清单已变化，请刷新后重新确认"
            );
            Ok(())
        };
        let rows = m.verify(&mut progress)?;
        unchanged()?;
        let count = m.files.len() as u64;
        let batch = self.prepare_inbox(&m, &rows, prior)?;
        let report =
            self.start_validated_import(&id(), &batch, &m.root, |n| progress(count + n))?;
        ensure!(
            report.state != "cancelled" && progress(count * 2),
            "已暂停收件"
        );
        ensure!(
            report.state == "succeeded"
                && report.errors == 0
                && report.copied + report.reused == count,
            "尚未收齐，请检查来源变化或磁盘容量并继续接收"
        );
        self.check_received(&batch, &m, &mut |n| progress(count * 2 + n))?;
        self.assemble(&batch)?;
        ensure!(progress(count * 3), "已暂停收件");
        m.stable(&rows, &mut |_| progress(count * 3))?;
        unchanged()?;
        self.check_roots()?;
        let tx = self.conn.transaction()?;
        let result = InboxReceipt {
            receipt_id: id(),
            library_id: self.library_id.clone(),
            submission: key.clone(),
            import_id: batch,
            files: count,
            bytes: m.total,
            accepted_at: tx.query_row("SELECT unixepoch()", [], |r| r.get(0))?,
        };
        let version = bump(&tx)?;
        ensure!(tx.execute(
            "UPDATE inbox_batches SET receipt=?,change_seq=? WHERE batch_id=? AND manifest_digest=? AND receipt IS NULL",
            params![serde_json::to_string(&result)?,version,result.import_id,key.manifest_digest])?==1,
            "收件批次已变化");
        tx.commit()?;
        Ok(result)
    }
}
