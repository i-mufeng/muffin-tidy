//! Self-contained, immutable local generations and offline recovery.
//! Trust the bootstrap digest kept separately, never a digest read from the generation.
use super::*;
use rusqlite::{
    params_from_iter,
    types::{Value, ValueRef},
};
use serde_json::Value as Json;
use std::{
    collections::HashSet,
    io::{BufRead, BufReader, BufWriter, Read},
};
use tidy_core::staging::{SNAPSHOT_INDEX as INDEX, StagedFile, stage};
const MANIFEST: &str = "library.jsonl";
const TABLES: &[&str] = &[
    "files",
    "locations",
    "imports",
    "import_items",
    "assets",
    "asset_versions",
    "asset_members",
    "asset_lineage",
    "intake_groups",
    "expected_members",
    "decisions",
    "decision_batches",
    "decision_events",
    "view_state",
];
const V3_TABLES: &[&str] = &[
    "inbox_batches",
    "inbox_entries",
    "portable_batches",
    "portable_items",
    "analysis_groups",
    "analysis_members",
    "analysis_feedback",
    "analysis_preferences",
    "publish_targets",
    "publish_plans",
    "publish_items",
    "publish_members",
    "publish_attempts",
    "publish_mappings",
];
// Parent before child. Never carry per-instance grants, sessions or executable models.
const V4_TABLES: &[&str] = &[
    "ai_clear_history",
    "ai_exclusions",
    "ai_event_links",
    "ai_trials",
    "ai_trial_members",
    "ai_choices",
    "ai_gold",
    "ai_exposures",
    "ai_charges",
    "ai_history",
];
fn tables(head: &Header) -> impl Iterator<Item = &'static str> {
    TABLES
        .iter()
        .copied()
        .chain(
            V3_TABLES
                .iter()
                .copied()
                .filter(move |_| head.schema_version >= 3),
        )
        .chain(
            V4_TABLES
                .iter()
                .copied()
                .filter(move |_| head.schema_version >= 4),
        )
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Clone)]
pub struct Snapshot {
    pub generation_id: String,
    pub digest: String,
    pub files: usize,
    pub through_seq: i64,
    #[serde(default)]
    pub exposure_seq: i64,
    #[serde(default)]
    pub charge_seq: i64,
    pub path: PathBuf,
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
struct Header {
    schema_version: i64,
    library_id: String,
    instance_epoch: String,
    root_id: String,
    through_seq: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    exposure_seq: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    charge_seq: Option<i64>,
    generation_id: String,
    files: usize,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Bootstrap {
    header: Header,
    sqlite_sha256: String,
    jsonl_sha256: String,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    table: String,
    data: serde_json::Map<String, Json>,
}

fn header(conn: &Connection, generation_id: String, schema_version: i64) -> Result<Header> {
    let watermarks = if schema_version >= 4 {
        Some(review::watermarks(conn)?)
    } else {
        None
    };
    Ok(conn.query_row("SELECT library_id,instance_epoch,root_id,change_seq,(SELECT count(*) FROM files) FROM library WHERE singleton=1",[],|r|Ok(Header{
        library_id:r.get(0)?,instance_epoch:r.get(1)?,root_id:r.get(2)?,through_seq:r.get(3)?,files:r.get(4)?,schema_version,generation_id,
        exposure_seq:watermarks.map(|w|w.0),charge_seq:watermarks.map(|w|w.1)
    }))?)
}

fn write_manifest(conn: &Connection, head: &Header, mut out: impl Write) -> Result<()> {
    serde_json::to_writer(&mut out, head)?;
    out.write_all(b"\n")?;
    for table in tables(head) {
        let mut stmt = conn.prepare(&format!("SELECT * FROM {table} ORDER BY rowid"))?;
        let names: Vec<String> = stmt.column_names().into_iter().map(String::from).collect();
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let mut data = serde_json::Map::new();
            for (i, name) in names.iter().enumerate() {
                let value = match row.get_ref(i)? {
                    ValueRef::Null => Json::Null,
                    ValueRef::Text(t) => std::str::from_utf8(t)?.into(),
                    ValueRef::Integer(n) => n.into(),
                    _ => anyhow::bail!("不支持清单字段 {table}.{name}"),
                };
                data.insert(name.clone(), value);
            }
            serde_json::to_writer(
                &mut out,
                &Row {
                    table: table.to_owned(),
                    data,
                },
            )?;
            out.write_all(b"\n")?;
        }
    }
    out.flush()?;
    Ok(())
}

fn read_manifest(conn: &Connection, path: &Path, head: &Header) -> Result<()> {
    let mut lines = BufReader::new(File::open(path)?).lines();
    let first: Header = serde_json::from_str(&lines.next().context("空清单")??)?;
    ensure!(first == *head, "清单不属于本代");
    // Only the schema compiled into this binary may supply SQL identifiers.
    let mut statements = std::collections::HashMap::new();
    for table in tables(head) {
        let query = conn.prepare(&format!("SELECT * FROM {table} LIMIT 0"))?;
        let names: Vec<String> = query.column_names().into_iter().map(String::from).collect();
        let placeholders = vec!["?"; names.len()].join(",");
        statements.insert(
            table,
            (
                names,
                conn.prepare(&format!("INSERT INTO {table} VALUES({placeholders})"))?,
            ),
        );
    }
    for line in lines {
        let mut row: Row = serde_json::from_str(&line?)?;
        let (fields, stmt) = statements.get_mut(row.table.as_str()).context("未知表")?;
        ensure!(row.data.len() == fields.len(), "字段数错误");
        let values = fields
            .iter()
            .map(|k| -> Result<Value> {
                Ok(match row.data.remove(k).context("字段缺失")? {
                    Json::String(s) => Value::Text(s),
                    Json::Null => Value::Null,
                    Json::Number(n) => Value::Integer(n.as_i64().context("无效整数")?),
                    _ => anyhow::bail!("无效记录"),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        stmt.execute(params_from_iter(values))?;
    }
    Ok(())
}

fn file_hash(path: &Path) -> Result<String> {
    Ok(hex::encode(hash_path(path)?))
}
fn db_at(dir: &Path) -> Result<Connection> {
    for ext in ["-wal", "-journal", "-shm"] {
        ensure!(
            !safe_path(dir, &format!("{DATABASE}{ext}"))?.try_exists()?,
            "快照不应有活动日志"
        );
    }
    let conn =
        Connection::open_with_flags(safe_path(dir, DATABASE)?, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON;")?;
    ensure!(
        (2..=VERSION)
            .contains(&conn.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))?),
        "未知快照版本"
    );
    integrity(&conn)?;
    Ok(conn)
}

struct Object {
    rel: String,
    bytes: u64,
    hash: String,
}
fn objects(db: &Connection, head: &Header) -> Result<Vec<Object>> {
    let mut stmt=db.prepare("SELECT l.relpath,f.bytes,f.sha256 FROM files f JOIN locations l USING(file_id) WHERE l.root_id=? AND l.health='healthy' ORDER BY l.relpath")?;
    let rows = stmt
        .query_map([&head.root_id], |r| {
            Ok(Object {
                rel: r.get(0)?,
                bytes: r.get(1)?,
                hash: r.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut keys = HashSet::new();
    for item in &rows {
        ensure!(
            item.rel.starts_with("Originals/") && keys.insert(item.rel.to_lowercase()),
            "不合法或重复的恢复位置"
        );
        ensure!(
            item.hash.len() == 64 && item.hash.bytes().all(|b| b.is_ascii_hexdigit()),
            "无效文件摘要"
        );
    }
    ensure!(rows.len() == head.files, "原件位置缺失、未核验或根不匹配");
    Ok(rows)
}
impl Object {
    fn verify(&self, dir: &Path) -> Result<PathBuf> {
        let path = safe_path(dir, &self.rel)?;
        let meta = fs::symlink_metadata(&path).with_context(|| format!("缺少 {}", self.rel))?;
        ensure!(
            meta.is_file() && meta.len() == self.bytes && file_hash(&path)? == self.hash,
            "原件读回核对失败 {}",
            self.rel
        );
        Ok(path)
    }
    fn copy(&self, src: &Path, target: &Path, stamp: &str) -> Result<()> {
        ensure!(identity(target)? == stamp, "目标已换卷");
        let path = safe_path(target, &self.rel)?;
        let parent = path.parent().context("无效目录")?;
        fs::create_dir_all(parent)?;
        safe_path(target, &self.rel)?;
        let src = safe_path(src, &self.rel)?;
        let hash = hex::decode(&self.hash)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("无效摘要"))?;
        let file = if self.bytes > 0 {
            stage(&src, parent, self.bytes, &hash)?
        } else {
            ensure!(
                file_hash(&src)? == self.hash && self.hash == digest(&[]),
                "空文件已变化"
            );
            let mut f = StagedFile::new(parent)?;
            f.as_file_mut().sync_all()?;
            f
        };
        ensure!(identity(target)? == stamp, "目标已换卷");
        file.persist_noclobber(&safe_path(target, &self.rel)?)?;
        self.verify(target)?;
        Ok(())
    }
}

fn validate_manifest(db: &Connection, boot: &Bootstrap) -> Result<()> {
    integrity(db)?;
    let head = &boot.header;
    if head.schema_version >= 4 {
        review::validate(db)?;
    }
    ensure!(
        header(db, head.generation_id.clone(), head.schema_version)? == *head,
        "快照身份或修订不一致"
    );
    ensure!(!db.prepare("SELECT 1 FROM assets a LEFT JOIN asset_versions v ON a.asset_id=v.asset_id AND a.current_rev=v.asset_rev
      LEFT JOIN decisions d ON d.asset_id=a.asset_id AND d.asset_rev=a.current_rev WHERE v.asset_id IS NULL OR d.asset_id IS NULL")?.exists([])?,"缺少当前版本或决定");
    let mut hasher = Sha256::new();
    write_manifest(db, head, &mut hasher)?;
    ensure!(
        hex::encode(hasher.finalize()) == boot.jsonl_sha256,
        "数据库与清单不一致"
    );
    Ok(())
}

fn verify(dir: &Path, trusted: &str, json_only: bool) -> Result<(Snapshot, Bootstrap)> {
    let dir = checked_root(dir)?;
    // This is the first untrusted object. Even a damaged generation must
    // not cause an unbounded allocation or block opening a special file.
    const MAX_BOOTSTRAP: u64 = 65_536;
    let path = safe_path(&dir, INDEX)?;
    let meta = fs::symlink_metadata(&path)?;
    ensure!(
        meta.is_file() && meta.len() <= MAX_BOOTSTRAP,
        "引导文件无效"
    );
    let mut raw = Vec::new();
    File::open(path)?
        .take(MAX_BOOTSTRAP + 1)
        .read_to_end(&mut raw)?;
    ensure!(raw.len() as u64 <= MAX_BOOTSTRAP, "引导文件过大");
    ensure!(
        digest(&raw) == trusted,
        "引导摘要不匹配，请使用另存的受信摘要"
    );
    let boot: Bootstrap = serde_json::from_slice(&raw)?;
    let h = &boot.header;
    ensure!(
        (2..=VERSION).contains(&h.schema_version) && h.through_seq >= 0,
        "未知快照格式或序号"
    );
    let manifest = safe_path(&dir, MANIFEST)?;
    ensure!(file_hash(&manifest)? == boot.jsonl_sha256, "清单损坏");
    let db = if json_only {
        let mut db = Connection::open_in_memory()?;
        db.execute_batch(HEADER)?;
        migrate(&mut db, &dir, true, None)?;
        let tx = db.transaction()?;
        tx.execute(
            "INSERT INTO library VALUES (1,?,?,?,?, 'offline','offline','')",
            params![h.library_id, h.instance_epoch, h.through_seq, h.root_id],
        )?;
        read_manifest(&tx, &manifest, h)?;
        tx.commit()?;
        db
    } else {
        ensure!(
            file_hash(&safe_path(&dir, DATABASE)?)? == boot.sqlite_sha256,
            "数据库副本损坏，可单独尝试 JSONL 恢复"
        );
        let db = db_at(&dir)?;
        ensure!(
            db.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))?
                == h.schema_version,
            "快照模式版本不一致"
        );
        db
    };
    validate_manifest(&db, &boot)?;
    let mut expected = HashSet::new();
    for item in objects(&db, h)? {
        expected.insert(item.verify(&dir)?);
    }
    let originals = safe_path(&dir, "Originals")?;
    if originals.try_exists()? {
        let mut dirs = vec![originals];
        while let Some(path) = dirs.pop() {
            for entry in fs::read_dir(path)? {
                let path = entry?.path();
                let meta = fs::symlink_metadata(&path)?;
                ensure!(!link(&meta), "快照中存在重定向");
                if meta.is_dir() {
                    dirs.push(path);
                } else {
                    ensure!(
                        expected.remove(&path),
                        "快照有未登记文件 {}",
                        path.display()
                    );
                }
            }
        }
    }
    ensure!(expected.is_empty(), "快照文件缺失");
    Ok((
        Snapshot {
            generation_id: h.generation_id.clone(),
            through_seq: h.through_seq,
            exposure_seq: h.exposure_seq.unwrap_or_default(),
            charge_seq: h.charge_seq.unwrap_or_default(),
            files: h.files,
            path: dir,
            digest: trusted.to_owned(),
        },
        boot,
    ))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Stats {
    pub files: u64,
    pub assets: u64,
    pub change_seq: i64,
    pub exposure_seq: i64,
    pub charge_seq: i64,
    pub pending_changes: bool,
    pub source_errors: u64,
    pub pending_backup: u64,
    pub pending_decisions: u64,
    pub incomplete: u64,
    pub device_unverified: u64,
    pub unassembled: usize,
    pub last_snapshot: Option<Snapshot>,
}
impl Catalog {
    /// Only candidate exposure receipts may carry the count snapshot across
    /// a local write. A preceding import, cache edit or external commit must
    /// still invalidate it. The watermarks are always read again in stats().
    pub(super) fn carry_stats_after_exposure(&self, before: crate::ReadStamp) {
        if let Some((mut stamp, stats)) = self.cached_stats.take() {
            if stamp == before {
                stamp.local = self.conn.total_changes();
                self.cached_stats.set(Some((stamp, stats)));
            }
        }
    }

    pub fn stats(&self) -> Result<Stats> {
        self.check_roots()?;
        // Never cache the contents of an uncommitted outer transaction.
        let tx = self
            .conn
            .is_autocommit()
            .then(|| self.conn.unchecked_transaction())
            .transpose()?;
        let stamp = crate::ReadStamp::read(&self.conn)?;
        let mut stats = match self.cached_stats.take() {
            Some((saved, value)) if tx.is_some() && saved == stamp => value,
            _ => self.read_counts(stamp.seq)?,
        };
        let (exposure_seq, charge_seq) = review::watermarks(&self.conn)?;
        stats.exposure_seq = exposure_seq;
        stats.charge_seq = charge_seq;
        stats.pending_changes = (stamp.seq, exposure_seq, charge_seq)
            != stats
                .last_snapshot
                .as_ref()
                .map(|s| (s.through_seq, s.exposure_seq, s.charge_seq))
                .unwrap_or_default();
        if let Some(tx) = tx {
            tx.commit()?;
            self.cached_stats.set(Some((stamp, stats.clone())));
        }
        Ok(stats)
    }

    fn read_counts(&self, change_seq: i64) -> Result<Stats> {
        let count = |sql: &str| self.conn.query_row(sql, [], |r| r.get::<_, u64>(0));
        let last_snapshot:Option<Snapshot>=self.conn.query_row("SELECT result FROM operation_receipts WHERE kind='snapshot' AND instance_epoch=? ORDER BY rowid DESC LIMIT 1",[&self.epoch],|r|r.get::<_,String>(0)).optional()?.map(|s|serde_json::from_str(&s)).transpose()?;
        Ok(Stats {
            last_snapshot,
            files: count("SELECT count(*) FROM files")?,
            assets: count("SELECT count(*) FROM assets WHERE state!='retired'")?,
            change_seq,
            exposure_seq: 0,
            charge_seq: 0,
            pending_changes: false,
            source_errors: count("SELECT count(*) FROM import_items WHERE outcome='error'")?,
            pending_backup: count("SELECT count(*) FROM backup_pending")?,
            pending_decisions: count(
                "SELECT count(*) FROM decisions WHERE decision_rev>0 AND change_seq>coalesce((SELECT max(through_seq) FROM generations),-1)",
            )?,
            incomplete: count(
                "SELECT count(*) FROM available_assets WHERE state IN ('needs_review','incomplete')",
            )?,
            device_unverified: count(
                "SELECT count(*) FROM import_items WHERE source_verify='device_unverified' AND file_id IS NOT NULL",
            )?,
            unassembled: self.unassembled_batches()?.len(),
        })
    }

    pub fn snapshot(&mut self, op: &str, target: &Path) -> Result<Snapshot> {
        self.check_roots()?;
        let dir = checked_root(target)?;
        if let Some(old) = receipt::<Snapshot>(&self.conn, "snapshot", op, &dir)? {
            Self::verify_snapshot(&dir, &old.digest)?;
            return Ok(old);
        }
        self.destination(&dir)?;
        empty(&dir)?;
        db_backup(&self.conn, &safe_path(&dir, DATABASE)?)?;
        let snapshot = finish_generation(&dir, &self.media, id())?;
        self.check_roots()?;
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO generations VALUES (?,?,?,?,?,CURRENT_TIMESTAMP)",
            params![
                snapshot.generation_id,
                self.epoch,
                snapshot.through_seq,
                dir.to_str(),
                snapshot.digest
            ],
        )?;
        tx.execute(
            "DELETE FROM backup_pending WHERE change_seq<=?",
            [snapshot.through_seq],
        )?;
        save_receipt(&tx, "snapshot", op, &dir, &snapshot)?;
        tx.commit()?;
        Ok(snapshot)
    }

    pub fn verify_snapshot(backup: &Path, trusted_digest: &str) -> Result<Snapshot> {
        Ok(verify(backup, trusted_digest, false)?.0)
    }

    pub fn restore(
        backup: &Path,
        trusted_digest: &str,
        root: &Path,
        media: &Path,
        json_only: bool,
    ) -> Result<Self> {
        let (root, media) = roots(root, media)?;
        let backup = checked_root(backup)?;
        ensure!(
            independent(&root, &backup) && independent(&media, &backup),
            "恢复目录与快照重叠"
        );
        empty_destination(&root)?;
        empty_destination(&media)?;
        let (snap, boot) = verify(&backup, trusted_digest, json_only)?;
        let h = &boot.header;
        let mut cat = Self::initialize(&root, &media, h.library_id.clone(), true)?;
        let tx = cat.conn.transaction()?;
        read_manifest(&tx, &safe_path(&backup, MANIFEST)?, h)?;
        // Recheck canonical records after insertion. A changed JSONL must not be able
        // to trigger copying even if disk contents changed since verification.
        tx.execute(
            "UPDATE library SET instance_epoch=?,root_id=?,change_seq=?",
            params![h.instance_epoch, h.root_id, snap.through_seq],
        )?;
        validate_manifest(&tx, &boot)?;
        for item in objects(&tx, h)? {
            item.copy(&backup, &media, &cat.identities[1])?;
        }
        tx.execute(
            "UPDATE library SET instance_epoch=?,root_id=?",
            params![cat.epoch, cat.root_id],
        )?;
        tx.execute(
            "UPDATE locations SET root_id=?,verified_at=CURRENT_TIMESTAMP",
            [&cat.root_id],
        )?;
        tx.execute(
            "INSERT INTO backup_pending SELECT file_id,? FROM files",
            [snap.through_seq],
        )?;
        intake::reset_after_restore(&tx)?;
        publish::reset_after_restore(&tx)?;
        review::reset_after_restore(&tx, h.schema_version)?;
        tx.execute(
            "UPDATE view_state SET settings=json_set(settings,'$.undo_id',null)",
            [],
        )?;
        integrity(&tx)?;
        tx.execute("DELETE FROM restore_pending", [])?;
        tx.commit()?;
        cat.check_roots()?;
        Ok(cat)
    }
}

pub(crate) fn finish_generation(
    dir: &Path,
    media: &Path,
    generation_id: String,
) -> Result<Snapshot> {
    let media_stamp = identity(media)?;
    let stamp = identity(dir)?;
    let database = safe_path(dir, DATABASE)?;

    let db = db_at(dir)?;
    let h = header(&db, generation_id, VERSION)?;
    let manifest = safe_path(dir, MANIFEST)?;
    let output = File::create_new(&manifest)?;
    write_manifest(&db, &h, BufWriter::new(&output))?;
    output.sync_all()?;
    drop(output);
    for item in objects(&db, &h)? {
        ensure!(identity(media)? == media_stamp, "封代期间原片盘已变化");
        item.copy(media, dir, &stamp)?;
    }
    let boot = Bootstrap {
        header: h,
        sqlite_sha256: file_hash(&database)?,
        jsonl_sha256: file_hash(&manifest)?,
    };
    let raw = serde_json::to_vec_pretty(&boot)?;
    let mut index = File::create_new(safe_path(dir, INDEX)?)?;
    index.write_all(&raw)?;
    index.sync_all()?;
    let snapshot = Catalog::verify_snapshot(dir, &digest(&raw))?;

    ensure!(identity(dir)? == stamp, "目标已换卷");

    Ok(snapshot)
}

#[test]
fn previous_generation_is_readable_before_and_after_migration() -> Result<()> {
    check_legacy_generation(2)?;
    check_legacy_generation(3)
}

#[cfg(test)]
fn check_legacy_generation(version: i64) -> Result<()> {
    let backup = tempfile::tempdir()?;
    let legacy = tempfile::tempdir()?;
    let mut conn = Connection::open_in_memory()?;
    for sql in [
        HEADER,
        OPERATIONS,
        intake::SCHEMA,
        assets::SCHEMA,
        decisions::SCHEMA,
    ] {
        conn.execute_batch(sql)?;
    }
    if version >= 3 {
        for sql in [
            analysis::SCHEMA,
            protection::SCHEMA,
            publish::SCHEMA,
            inbox::SCHEMA,
            intake::portable::SCHEMA,
        ] {
            conn.execute_batch(sql)?;
        }
    }
    conn.pragma_update(None, "user_version", version)?;
    let library_id = id();
    conn.execute(
        "INSERT INTO library VALUES (1,?,?,7,?, 'offline','offline','')",
        params![library_id, id(), id()],
    )?;
    conn.execute_batch(
        "INSERT INTO assets VALUES ('a',1,'complete','','{}',1),('b',1,'complete','','{}',1);
         INSERT INTO asset_versions VALUES ('a',1,'a','{}','complete',1),('b',1,'b','{}','complete',1);
         INSERT INTO decisions(asset_id,asset_rev,decision_rev,decision,change_seq) VALUES
           ('a',1,1,'keep',2), ('b',1,0,'pending',1);",
    )?;
    if version == 3 {
        conn.execute_batch(
            "INSERT INTO analysis_groups VALUES ('group','a',5);
             INSERT INTO analysis_members VALUES ('group','a',1),('group','b',1);
             INSERT INTO analysis_preferences VALUES ('a',1,'b',1,1,1,25,7);
             INSERT INTO analysis_models VALUES ('legacy','test','v1',7,'{}',1);",
        )?;
    }
    let old = header(&conn, id(), version)?;
    let path = backup.path();
    let sql = path.join(DATABASE);
    let manifest = path.join(MANIFEST);
    db_backup(&conn, &sql)?;
    write_manifest(&conn, &old, File::create_new(&manifest)?)?;
    assert!(!fs::read_to_string(&manifest)?.contains("exposure_seq"));
    let raw = serde_json::to_vec_pretty(&Bootstrap {
        header: old,
        sqlite_sha256: file_hash(&sql)?,
        jsonl_sha256: file_hash(&manifest)?,
    })?;
    fs::write(path.join(INDEX), &raw)?;
    let trusted = digest(&raw);
    Catalog::verify_snapshot(path, &trusted)?;
    migrate(&mut conn, legacy.path(), false, Some("legacy"))?;
    assert_eq!(seq(&conn)?, 7);
    assert_eq!(review::watermarks(&conn)?, (1, 0));
    assert!(
        !conn
            .prepare("SELECT 1 FROM analysis_models WHERE active=1")?
            .exists([])?
    );
    for json_only in [false, true] {
        let root = tempfile::tempdir()?;
        let media = tempfile::tempdir()?;
        let mut cat = Catalog::restore(path, &trusted, root.path(), media.path(), json_only)?;
        assert_eq!(cat.library_id(), library_id);
        assert_eq!(cat.change_seq()?, 7);
        assert_eq!(review::watermarks(&cat.conn)?, (1, 0));
        assert!(
            cat.conn
                .prepare("SELECT 1 FROM decisions WHERE asset_id='a' AND decision='keep'")?
                .exists([])?
        );
        assert!(
            cat.conn
                .prepare("SELECT 1 FROM ai_exposures WHERE asset_id='b' AND source='legacy'")?
                .exists([])?
        );
        assert!(
            !cat.conn
                .prepare("SELECT 1 FROM analysis_models")?
                .exists([])?
        );
        if version == 3 {
            assert!(
                cat.conn
                    .prepare(
                        "SELECT 1 FROM analysis_members WHERE group_id='group' AND asset_id='b'"
                    )?
                    .exists([])?
            );
            assert!(
                cat.conn
                    .prepare(
                        "SELECT 1 FROM analysis_preferences WHERE first_id='a' AND chose_first=1"
                    )?
                    .exists([])?
            );
        }
        assert!(cat.publication_targets()?.is_empty());
        assert!(cat.protection_status()?.is_empty());
        let next = tempfile::tempdir()?;
        let current = cat.snapshot(&id(), next.path())?;
        assert_eq!(
            Catalog::verify_snapshot(next.path(), &current.digest)?.through_seq,
            7
        );
    }
    Ok(())
}
