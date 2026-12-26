//! An offline managed library. Keep a single writer and two independent,
//! explicitly chosen directories. No catalog is opened by the legacy CLI.
use anyhow::{Context, Result, ensure};
use fs2::FileExt;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    time::Duration,
};
use tidy_core::{
    paths::{independent, is_direct_path},
    staging::hash_path,
};

use tidy_core::staging::{LIBRARY_MARKER as MARKER, outside_libraries};

const VERSION: i64 = 4;
const DATABASE: &str = "catalog.sqlite";
const HEADER: &str = r#"
CREATE TABLE library(singleton INTEGER PRIMARY KEY CHECK(singleton=1),library_id TEXT UNIQUE NOT NULL,
instance_epoch TEXT NOT NULL,change_seq INTEGER NOT NULL DEFAULT 0,root_id TEXT NOT NULL,
media_identity TEXT NOT NULL,db_identity TEXT NOT NULL,last_path TEXT NOT NULL);
CREATE TABLE operation_receipts(instance_epoch TEXT NOT NULL,kind TEXT NOT NULL,operation_id TEXT NOT NULL,
request_hash TEXT NOT NULL,result TEXT NOT NULL,PRIMARY KEY(instance_epoch,kind,operation_id));
CREATE TABLE files(file_id TEXT PRIMARY KEY,sha256 TEXT NOT NULL,bytes INTEGER NOT NULL CHECK(bytes>=0),UNIQUE(sha256,bytes));
CREATE TABLE locations(file_id TEXT PRIMARY KEY REFERENCES files,root_id TEXT NOT NULL,relpath TEXT NOT NULL,path_key TEXT UNIQUE NOT NULL,health TEXT NOT NULL,verified_at TEXT NOT NULL);
CREATE TABLE backup_pending(file_id TEXT PRIMARY KEY REFERENCES files,change_seq INTEGER NOT NULL);
PRAGMA user_version=1;
"#;

const OPERATIONS: &str = r#"
CREATE TABLE export_plans(plan_id TEXT PRIMARY KEY,instance_epoch TEXT NOT NULL,digest TEXT NOT NULL,plan TEXT NOT NULL,state TEXT NOT NULL);
CREATE TABLE generations(generation_id TEXT PRIMARY KEY,instance_epoch TEXT NOT NULL,through_seq INTEGER NOT NULL,
target TEXT NOT NULL,manifest_hash TEXT NOT NULL,verified_at TEXT NOT NULL);
"#;

pub mod analysis;
pub mod assets;
pub mod export;
pub mod inbox;
pub mod intake;
pub mod protection;
pub mod publish;
pub mod recovery;
pub mod review;
pub fn directory_identity(path: &Path) -> Result<(PathBuf, String)> {
    let dir = checked_root(path)?;
    let stamp = identity(&dir)?;
    Ok((dir, stamp))
}
pub mod decisions;
pub fn id() -> String {
    uuid::Uuid::new_v4().to_string()
}
pub(crate) fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}
pub(crate) fn seq(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row(
        "SELECT change_seq FROM library WHERE singleton=1",
        [],
        |r| r.get(0),
    )?)
}
pub(crate) fn bump(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row(
        "UPDATE library SET change_seq=change_seq+1 WHERE singleton=1 RETURNING change_seq",
        [],
        |r| r.get(0),
    )?)
}
fn request_digest(op: &str, request: &impl Serialize) -> Result<String> {
    ensure!(!op.trim().is_empty() && op.len() <= 256, "操作 ID 无效");
    Ok(digest(&serde_json::to_vec(request)?))
}
pub(crate) fn receipt<T: DeserializeOwned>(
    conn: &Connection,
    kind: &str,
    op: &str,
    request: &impl Serialize,
) -> Result<Option<T>> {
    let key = request_digest(op, request)?;
    let row:Option<(String,String)>=conn.query_row("SELECT request_hash,result FROM operation_receipts WHERE instance_epoch=(SELECT instance_epoch FROM library) AND kind=?1 AND operation_id=?2",
        params![kind,op],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    let Some((stored, result)) = row else {
        return Ok(None);
    };
    ensure!(stored == key, "该操作 ID 已用于不同请求");
    Ok(Some(serde_json::from_str(&result)?))
}
pub(crate) fn save_receipt(
    conn: &Connection,
    kind: &str,
    op: &str,
    request: &impl Serialize,
    result: &impl Serialize,
) -> Result<()> {
    conn.execute(
        "INSERT INTO operation_receipts VALUES((SELECT instance_epoch FROM library),?1,?2,?3,?4)",
        params![
            kind,
            op,
            request_digest(op, request)?,
            serde_json::to_string(result)?
        ],
    )?;
    Ok(())
}

#[cfg(windows)]
fn identity(dir: &Path) -> Result<String> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES,
    };
    let file = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(dir)?;
    handle_identity(&file)
}
#[cfg(windows)]
fn handle_identity(file: &File) -> Result<String> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::GetFileInformationByHandle;
    let mut info = std::mem::MaybeUninit::uninit();
    // SAFETY: handle lives for this call, the API initializes the entire result on success.
    let info = unsafe {
        if GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        info.assume_init()
    };
    Ok(format!(
        "{}:{}:{}",
        info.dwVolumeSerialNumber, info.nFileIndexHigh, info.nFileIndexLow
    ))
}
#[cfg(unix)]
fn identity(dir: &Path) -> Result<String> {
    use std::os::unix::fs::MetadataExt;
    let m = fs::metadata(dir)?;
    Ok(format!("{}:{}", m.dev(), m.ino()))
}
fn same_file(file: &File, path: &Path) -> Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let m = file.metadata()?;
        Ok(format!("{}:{}", m.dev(), m.ino()) == identity(path)?)
    }
    #[cfg(windows)]
    {
        Ok(handle_identity(file)? == identity(path)?)
    }
}
fn link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}
fn component(name: &str) -> Result<()> {
    let base = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    let reserved = matches!(
        base.as_str(),
        "CON" | "AUX" | "NUL" | "PRN" | "CONIN$" | "CONOUT$"
    ) || ((base.starts_with("COM") || base.starts_with("LPT"))
        && base.len() == 4
        && base.as_bytes()[3].is_ascii_digit());
    ensure!(
        !name.is_empty()
            && !name.ends_with(['.', ' '])
            && !name.contains(['/', '\\', ':', '<', '>', '"', '|', '?', '*'])
            && !name.chars().any(char::is_control)
            && !reserved,
        "无效的相对文件名"
    );
    Ok(())
}
pub(crate) fn safe_path(root: &Path, rel: &str) -> Result<PathBuf> {
    ensure!(
        root.is_absolute() && root.is_dir() && is_direct_path(root),
        "根目录已变化"
    );
    let mut path = root.to_owned();
    for part in rel.split('/') {
        component(part)?;
        path.push(part);
        match fs::symlink_metadata(&path) {
            Ok(meta) => ensure!(
                !link(&meta) && is_direct_path(&path),
                "路径包含重定向或别名"
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(path)
}
fn checked_root(root: &Path) -> Result<PathBuf> {
    let root = dunce::canonicalize(root).context("请选择已有的本地目录")?;
    ensure!(root.is_dir() && root.to_str().is_some(), "根目录无效");
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use std::path::{Component, Prefix};
        let disk = match root.components().next() {
            Some(Component::Prefix(p)) => match p.kind() {
                Prefix::Disk(d) | Prefix::VerbatimDisk(d) => d,
                _ => anyhow::bail!("请选择本机磁盘"),
            },
            _ => anyhow::bail!("磁盘无效"),
        };
        let volume: Vec<u16> = std::ffi::OsStr::new(&format!("{}:\\", char::from(disk)))
            .encode_wide()
            .chain([0])
            .collect();
        // SAFETY: NUL-terminated drive root remains live during the call.
        let kind =
            unsafe { windows_sys::Win32::Storage::FileSystem::GetDriveTypeW(volume.as_ptr()) };
        ensure!(matches!(kind, 2 | 3 | 6), "不支持网络盘或不可写卷");
    }
    Ok(root)
}
fn roots(root: &Path, media: &Path) -> Result<(PathBuf, PathBuf)> {
    let (root, media) = (checked_root(root)?, checked_root(media)?);
    ensure!(
        independent(&root, &media),
        "图库索引目录和原片目录不能相同或互相包含"
    );
    Ok((root, media))
}

fn empty_destination(dir: &Path) -> Result<()> {
    outside_libraries(dir)?;
    empty(dir)
}

fn empty(dir: &Path) -> Result<()> {
    ensure!(fs::read_dir(dir)?.next().is_none(), "新建或恢复要求空目录");
    Ok(())
}
struct Lease(File);
impl std::ops::Deref for Lease {
    type Target = File;
    fn deref(&self) -> &File {
        &self.0
    }
}
impl std::ops::DerefMut for Lease {
    fn deref_mut(&mut self) -> &mut File {
        &mut self.0
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        // A concurrent fork can inherit the open file description until exec.
        // Release the lock explicitly once this writer's SQLite connection is closed.
        let _ = FileExt::unlock(&self.0);
    }
}
fn exclusive(dir: &Path, create: bool) -> Result<Lease> {
    let path = safe_path(dir, MARKER)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(create)
        .open(path)
        .context("无法读取图库根标记，请确认所选目录")?;
    FileExt::try_lock_exclusive(&file).context("图库正在使用，请先关闭另一个写入会话")?;
    Ok(Lease(file))
}
fn marker(file: &File) -> Result<Marker> {
    use std::io::{Read, Seek};
    let mut input = file.try_clone()?;
    input.rewind()?;
    let mut data = Vec::new();
    input.take(2048).read_to_end(&mut data)?;
    Ok(serde_json::from_slice(&data)?)
}
#[derive(Debug, Serialize, Deserialize, PartialEq)]
struct Marker {
    kind: String,
    library_id: String,
    epoch: String,
    root_id: String,
}

/// Consent is tied to one source database, version, epoch, and revision.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpgradePlan {
    pub from_version: i64,
    pub to_version: i64,
    pub library_id: String,
    pub epoch: String,
    pub change_seq: i64,
    pub digest: String,
}

pub struct Catalog {
    pub(crate) conn: Connection,
    candidate_index: std::cell::Cell<Option<analysis::shortlist::PageIndex>>,
    cached_stats: std::cell::Cell<Option<(ReadStamp, recovery::Stats)>>,
    pub(crate) media: PathBuf,
    pub(crate) root: PathBuf,
    pub(crate) library_id: String,
    pub(crate) epoch: String,
    pub(crate) root_id: String,
    identities: [String; 2],
    db_file: String,
    _leases: [Lease; 2],
}

/// Read inside a transaction. The library sequence alone misses derived
/// writes. SQLite tracks this connection and external commits separately.
#[derive(Clone, Copy, PartialEq, Eq)]
struct ReadStamp {
    seq: i64,
    local: u64,
    external: i64,
}

impl ReadStamp {
    fn read(db: &Connection) -> Result<Self> {
        Ok(Self {
            seq: seq(db)?,
            local: db.total_changes(),
            external: db.pragma_query_value(None, "data_version", |r| r.get(0))?,
        })
    }
}

pub(crate) fn integrity(conn: &Connection) -> Result<()> {
    ensure!(
        conn.query_row("PRAGMA quick_check", [], |r| r.get::<_, String>(0))? == "ok",
        "数据库完整性检查失败"
    );
    ensure!(
        !conn.prepare("PRAGMA foreign_key_check")?.exists([])?,
        "数据库关联缺失"
    );
    Ok(())
}

pub(crate) fn db_backup(conn: &Connection, path: &Path) -> Result<()> {
    File::create_new(path)?.sync_all()?;
    let mut out = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let b = rusqlite::backup::Backup::new(conn, &mut out)?;
    let start = std::time::Instant::now();
    while !matches!(b.step(256)?, rusqlite::backup::StepResult::Done) {
        ensure!(
            start.elapsed() < Duration::from_secs(30),
            "图库快照等待超时"
        );
        std::thread::yield_now();
    }
    drop(b);
    out.pragma_update(None, "journal_mode", "DELETE")?;
    integrity(&out)?;
    Ok(())
}
fn version(conn: &Connection) -> Result<i64> {
    let current: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    ensure!(
        (1..=VERSION).contains(&current),
        "不支持此图库版本 {current}"
    );
    Ok(current)
}

fn migrate(
    conn: &mut Connection,
    root: &Path,
    restoring: bool,
    prefix: Option<&str>,
) -> Result<()> {
    let current = version(conn)?;
    let result = (|| -> Result<()> {
        let tx = conn.transaction()?;
        if current < 2 {
            for sql in [
                OPERATIONS,
                intake::SCHEMA,
                assets::SCHEMA,
                decisions::SCHEMA,
            ] {
                tx.execute_batch(sql)?;
            }
        }
        if current < 3 {
            for sql in [
                analysis::SCHEMA,
                protection::SCHEMA,
                publish::SCHEMA,
                inbox::SCHEMA,
                intake::portable::SCHEMA,
            ] {
                tx.execute_batch(sql)?;
            }
        }
        if current < 4 {
            review::install(&tx)?;
            // A restore must insert the singleton from its manifest first.
            if !restoring {
                review::initialize_history(&tx, prefix.is_some())?;
            }
        }
        tx.pragma_update(None, "user_version", VERSION)?;
        integrity(&tx)?;
        tx.commit()?;
        Ok(())
    })();
    if let (Err(_), Some(prefix)) = (&result, prefix) {
        db_backup(conn, &root.join(format!("{prefix}-failed.sqlite")))?;
        return result.context("升级失败，已回滚并保留迁移前和失败现场的数据库副本");
    }
    result
}

impl Catalog {
    pub fn create(root: &Path, media: &Path) -> Result<Self> {
        Self::initialize(root, media, id(), false)
    }
    fn initialize(root: &Path, media: &Path, library_id: String, restoring: bool) -> Result<Self> {
        let (root, media) = roots(root, media)?;
        empty_destination(&root)?;
        empty_destination(&media)?;
        let test = tempfile::NamedTempFile::new_in(&media)?;
        let link_path = media.join(format!(".probe-{}", id()));
        fs::hard_link(test.path(), &link_path)
            .context("此原片盘无法保证无覆盖落位，请选用支持硬链接的卷")?;
        fs::remove_file(link_path)?;
        drop(test);
        let epoch = id();
        let root_id = id();
        let first = exclusive(&root, true)?;
        let second = match exclusive(&media, true) {
            Ok(file) => file,
            Err(e) => {
                let path = root.join(MARKER);
                if same_file(&first, &path)? && first.metadata()?.len() == 0 {
                    fs::remove_file(path)?;
                }
                return Err(e);
            }
        };
        let mut leases = [first, second];
        for (i, file) in leases.iter_mut().enumerate() {
            file.write_all(&serde_json::to_vec(&Marker {
                kind: if i == 0 { "index" } else { "media" }.into(),
                library_id: library_id.clone(),
                epoch: epoch.clone(),
                root_id: root_id.clone(),
            })?)?;
            file.sync_all()?;
        }
        fs::create_dir(media.join("Originals"))?;
        fs::create_dir(media.join(".staging"))?;
        let path = safe_path(&root, DATABASE)?;
        File::create_new(&path)?.sync_all()?;
        let mut conn = connect(&root, false)?;
        let identities = [identity(&root)?, identity(&media)?];
        let tx = conn.transaction()?;
        tx.execute_batch(HEADER)?;
        if restoring {
            tx.execute_batch("CREATE TABLE restore_pending(pending INTEGER); INSERT INTO restore_pending VALUES(1);")?;
        }
        tx.execute("INSERT INTO library(singleton,library_id,instance_epoch,root_id,db_identity,media_identity,last_path) VALUES (1,?,?,?,?,?,?)",
            params![library_id,epoch,root_id,identities[0],identities[1],media.to_str()])?;
        tx.commit()?;
        migrate(&mut conn, &root, restoring, None)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        Ok(Self {
            conn,
            candidate_index: Default::default(),
            cached_stats: Default::default(),
            db_file: identity(&root.join(DATABASE))?,
            root,
            media,
            library_id,
            root_id,
            epoch,
            identities,
            _leases: leases,
        })
    }

    fn inspect_catalog(root: &Path, media: &Path) -> Result<(Self, String)> {
        let (root, media) = roots(root, media)?;
        let leases = [exclusive(&root, false)?, exclusive(&media, false)?];
        let conn = connect(&root, true)?;
        version(&conn)?;
        let (library_id,epoch,root_id,identities,last_path)=conn.query_row(
            "SELECT library_id,instance_epoch,root_id,db_identity,media_identity,last_path FROM library WHERE singleton=1",
            [],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,[r.get(3)?,r.get(4)?],r.get::<_,String>(5)?)))?;
        let cat = Self {
            conn,
            candidate_index: Default::default(),
            cached_stats: Default::default(),
            db_file: identity(&root.join(DATABASE))?,
            root,
            media,
            library_id,
            root_id,
            epoch,
            identities,
            _leases: leases,
        };
        cat.check_roots()?;
        ensure!(
            !cat.conn
                .prepare(
                    "SELECT 1 FROM sqlite_schema WHERE type='table' AND name='restore_pending'"
                )?
                .exists([])?
                || !cat
                    .conn
                    .prepare("SELECT 1 FROM restore_pending")?
                    .exists([])?,
            "此恢复未完成，请保留现场并选择其他空目录重试"
        );
        Ok((cat, last_path))
    }

    fn upgrade_plan(&self, db: &Connection) -> Result<Option<UpgradePlan>> {
        let from_version = version(db)?;
        if from_version == VERSION {
            return Ok(None);
        }
        let change_seq = seq(db)?;
        ensure!(db.prepare("SELECT 1 FROM library WHERE singleton=1 AND library_id=? AND instance_epoch=? AND root_id=? AND db_identity=? AND media_identity=?")?
            .exists(params![self.library_id,self.epoch,self.root_id,self.identities[0],self.identities[1]])?, "待迁移图库身份已变化");
        let digest = digest(&serde_json::to_vec(&(
            from_version,
            VERSION,
            &self.library_id,
            &self.epoch,
            &self.root_id,
            change_seq,
            &self.identities,
            &self.db_file,
        ))?);
        Ok(Some(UpgradePlan {
            from_version,
            to_version: VERSION,
            library_id: self.library_id.clone(),
            epoch: self.epoch.clone(),
            change_seq,
            digest,
        }))
    }

    /// Read-only; neither ordinary open nor a background job can accept an upgrade.
    pub fn probe_upgrade(root: &Path, media: &Path) -> Result<Option<UpgradePlan>> {
        let (cat, _) = Self::inspect_catalog(root, media)?;
        cat.upgrade_plan(&cat.conn)
    }

    pub fn open(root: &Path, media: &Path) -> Result<Self> {
        Self::open_checked(root, media, None)
    }

    /// Confirm the upgrade after warning that older builds cannot open this catalog.
    /// The recovery point covers the index only; keep the originals separately.
    pub fn open_upgrading(root: &Path, media: &Path, digest: &str) -> Result<Self> {
        Self::open_checked(root, media, Some(digest))
    }

    fn open_checked(root: &Path, media: &Path, consent: Option<&str>) -> Result<Self> {
        let (mut cat, last_path) = Self::inspect_catalog(root, media)?;
        let plan = cat.upgrade_plan(&cat.conn)?;
        let prefix = if let Some(ref upgrade) = plan {
            ensure!(
                consent == Some(&upgrade.digest),
                "旧版图库需要确认升级。请先运行 probe-upgrade，再使用返回的摘要运行 upgrade。旧版无法打开升级后的图库，请另存原片备份"
            );
            let prefix = format!("migration-v{}-{}", upgrade.from_version, id());
            let path = cat.root.join(format!("{prefix}-before.sqlite"));
            db_backup(&cat.conn, &path)?;
            // Reopen the standalone rollback copy independently before granting write access.
            let copy = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            copy.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON;")?;
            integrity(&copy)?;
            ensure!(
                cat.upgrade_plan(&copy)? == plan,
                "迁移前恢复点身份或修订不匹配"
            );
            Some(prefix)
        } else {
            ensure!(consent.is_none(), "升级计划已失效，请重新打开");
            None
        };
        cat.check_roots()?;
        cat.conn = connect(&cat.root, false)?;
        cat.check_roots()?;
        ensure!(
            cat.upgrade_plan(&cat.conn)? == plan,
            "图库已变化，请重新确认升级"
        );
        if let Some(prefix) = prefix {
            migrate(&mut cat.conn, &cat.root, false, Some(&prefix))?;
        }
        cat.conn.pragma_update(None, "journal_mode", "WAL")?;
        let tx = cat.conn.transaction()?;
        review::validate(&tx)?;
        review::revoke_session(&tx)?;
        tx.commit()?;
        if Path::new(&last_path) != cat.media {
            let keys=cat.conn.prepare("SELECT file_id FROM locations WHERE health='healthy' ORDER BY file_id LIMIT 16")?
                .query_map([],|r|r.get::<_,String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
            for key in keys {
                cat.verify_file(&key)?;
            }
            cat.conn
                .execute("UPDATE library SET last_path=?", [cat.media.to_str()])?;
        }
        cat.recover_imports()?;
        cat.recover_protection()?;
        cat.recover_publications()?;
        Ok(cat)
    }

    pub fn library_id(&self) -> &str {
        &self.library_id
    }
    pub fn epoch(&self) -> &str {
        &self.epoch
    }
    pub fn root_id(&self) -> &str {
        &self.root_id
    }
    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn media(&self) -> &Path {
        &self.media
    }
    pub fn change_seq(&self) -> Result<i64> {
        seq(&self.conn)
    }

    pub fn check_roots(&self) -> Result<()> {
        ensure!(
            identity(&safe_path(&self.root, DATABASE)?)? == self.db_file,
            "数据库已被替换"
        );
        for (i, dir) in [&self.root, &self.media].into_iter().enumerate() {
            ensure!(
                is_direct_path(dir) && identity(dir)? == self.identities[i],
                "图库或原片盘已离线或换卷"
            );
            ensure!(
                same_file(&self._leases[i], &safe_path(dir, MARKER)?)?,
                "根锁文件已被替换"
            );
            let m = marker(&self._leases[i])?;
            ensure!(
                m.library_id == self.library_id
                    && m.epoch == self.epoch
                    && m.root_id == self.root_id
                    && m.kind == if i == 0 { "index" } else { "media" },
                "图库标记不匹配"
            );
        }
        for dir in ["Originals", ".staging"] {
            ensure!(safe_path(&self.media, dir)?.is_dir(), "受管目录丢失");
        }
        Ok(())
    }
    fn locate(&self, file_id: &str, verify: bool, allow_unverified: bool) -> Result<PathBuf> {
        self.check_roots()?;
        let (rel,bytes,hash):(String,u64,String)=self.conn.query_row(
            "SELECT l.relpath,f.bytes,f.sha256 FROM files f JOIN locations l USING(file_id) WHERE f.file_id=? AND l.root_id=? AND (? OR l.health='healthy')",
            params![file_id,self.root_id,allow_unverified],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
        ensure!(rel.starts_with("Originals/"), "受管位置越界");
        let p = safe_path(&self.media, &rel)?;
        let meta = fs::symlink_metadata(&p)?;
        ensure!(meta.is_file() && meta.len() == bytes, "原件丢失或长度变化");
        if verify {
            ensure!(hex::encode(hash_path(&p)?) == hash, "原件摘要不符");
        }
        Ok(p)
    }
    pub fn file_path(&self, file_id: &str) -> Result<PathBuf> {
        self.locate(file_id, false, false)
    }
    /// Expected SHA-256 for verifying a caller-owned file handle outside the
    /// catalog lock. Resolve its healthy managed location with file_path.
    pub fn file_digest(&self, file_id: &str) -> Result<String> {
        Ok(self.conn.query_row(
            "SELECT sha256 FROM files WHERE file_id=?",
            [file_id],
            |row| row.get(0),
        )?)
    }
    pub fn verify_file(&self, file_id: &str) -> Result<PathBuf> {
        self.locate(file_id, true, false)
    }
    pub(crate) fn recheck_file(&self, file_id: &str) -> Result<PathBuf> {
        self.locate(file_id, true, true)
    }
}
/// Check the source before SQLite's pager can discard logs belonging to an
/// empty database. A cold rollback journal has a zero first byte (or no bytes).
fn probe_has_wal(root: &Path, path: &Path) -> Result<bool> {
    use std::io::Read;
    let mut main = File::open(path)?;
    let size = main.metadata()?.len();
    let mut header = [0; 18];
    main.read_exact(&mut header)
        .context("图库索引文件为空或已截断")?;
    let page_size = match u16::from_be_bytes([header[16], header[17]]) {
        1 => 65536,
        value => u64::from(value),
    };
    ensure!(
        &header[..16] == b"SQLite format 3\0"
            && page_size >= 512
            && page_size.is_power_of_two()
            && size >= page_size,
        "图库索引文件损坏，请保留日志和原文件"
    );
    let journal = root.join(format!("{DATABASE}-journal"));
    if journal.try_exists()? {
        let mut first = [0];
        ensure!(
            File::open(journal)?.read(&mut first)? == 0 || first[0] == 0,
            "图库包含待恢复的回滚日志，请保留现场"
        );
    }
    let wal = root.join(format!("{DATABASE}-wal"));
    Ok(wal.try_exists()? && fs::metadata(wal)?.len() > 0)
}

fn connect(root: &Path, read_only: bool) -> Result<Connection> {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        safe_path(root, &format!("{DATABASE}{suffix}"))?;
    }
    let path = root.join(DATABASE);
    let conn = if read_only {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        // In WAL mode even a normal read-only connection may create sidecars.
        // Both directory leases exclude writers. Keep a crash WAL's index
        // private in memory; immutable alone would silently ignore its commits.
        let uri = path
            .to_str()
            .context("数据库路径无效")?
            .replace('%', "%25")
            .replace('?', "%3f")
            .replace('#', "%23");
        #[cfg(windows)]
        let uri = format!("/{}", uri.replace('\\', "/"));
        let mode = if probe_has_wal(root, &path)? {
            if cfg!(windows) {
                "vfs=win32-none"
            } else {
                "vfs=unix-none"
            }
        } else {
            "immutable=1"
        };
        let source = Connection::open_with_flags(
            format!("file:{uri}?{mode}"),
            flags | OpenFlags::SQLITE_OPEN_URI,
        )?;
        // With a private WAL index the pager can obtain an exclusive lock
        // even on a read-only connection. Never checkpoint or unlink on close.
        source.set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
            true,
        )?;
        source.execute_batch("PRAGMA locking_mode=EXCLUSIVE; PRAGMA query_only=ON;")?;
        source
    } else {
        Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?
    };
    conn.busy_timeout(Duration::from_secs(2))?;
    // A dense chronological scan probes several unrelated UUID indexes.
    // Let their working set grow on demand, without changing the database
    // or increasing the budget of short-lived read-only probes.
    if !read_only {
        conn.pragma_update(None, "cache_size", -32768)?;
    }
    conn.execute_batch(
        "PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL;",
    )?;
    Ok(conn)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    #[test]
    fn reopen_checked_locks_epoch_and_aliases() -> Result<()> {
        let index = tempdir()?;
        let originals = tempdir()?;
        let other = tempdir()?;
        let c = Catalog::create(index.path(), originals.path())?;
        let epoch = c.epoch.clone();
        c.check_roots()?;
        assert!(Catalog::open(index.path(), originals.path()).is_err());
        assert!(Catalog::open(other.path(), originals.path()).is_err());
        assert!(
            c.conn
                .pragma_query_value(None, "foreign_keys", |r| r.get::<_, bool>(0))?
        );
        for rel in [
            "../escape",
            "/absolute",
            "AUX.jpg",
            "D:/temp",
            "photos:stream",
            "x\\a",
            "x/..",
            "x/.",
        ] {
            assert!(safe_path(c.media(), rel).is_err(), "{rel}");
        }
        drop(c);
        let mut reopened = Catalog::open(index.path(), originals.path())?;
        assert_eq!(epoch, reopened.epoch());
        let tx = reopened.conn.transaction()?;
        bump(&tx)?;
        save_receipt(&tx, "test", "a", &1, &"complete")?;
        tx.commit()?;
        assert_eq!(reopened.change_seq()?, 1);
        assert_eq!(
            receipt::<String>(&reopened.conn, "test", "a", &1)?.unwrap(),
            "complete"
        );
        assert!(receipt::<String>(&reopened.conn, "test", "a", &2).is_err());
        Ok(())
    }
    #[test]
    fn header_only_upgrade_installs_the_whole_schema() -> Result<()> {
        let root = tempdir()?;
        let mut db = Connection::open_in_memory()?;
        db.execute_batch(HEADER)?;
        db.execute(
            "INSERT INTO library VALUES(1,'id','epoch',5,'root','media','index','')",
            [],
        )?;
        migrate(&mut db, root.path(), false, Some("v1"))?;
        assert_eq!(version(&db)?, 4);
        assert_eq!(review::watermarks(&db)?, (0, 0));
        assert_eq!(seq(&db)?, 5);
        for table in [
            "assets",
            "decisions",
            "analysis_groups",
            "publish_targets",
            "ai_trials",
            "ai_requests",
        ] {
            assert!(!db.prepare(&format!("SELECT 1 FROM {table}"))?.exists([])?);
        }
        Ok(())
    }

    #[test]
    fn migration_failure_preserves_evidence_and_future_database_is_rejected() -> Result<()> {
        let a = tempdir()?;
        let b = tempdir()?;
        let c = Catalog::create(a.path(), b.path())?;
        c.conn.pragma_update(None, "user_version", 1)?;
        drop(c);
        assert!(Catalog::open(a.path(), b.path()).is_err());
        let plan = Catalog::probe_upgrade(a.path(), b.path())?.unwrap();
        assert!(Catalog::open_upgrading(a.path(), b.path(), &plan.digest).is_err());
        assert_eq!(
            fs::read_dir(a.path())?
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with("migration-"))
                .count(),
            2
        );
        let conn = Connection::open(a.path().join(DATABASE))?;
        assert_eq!(
            conn.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))?,
            1
        );
        conn.pragma_update(None, "journal_mode", "DELETE")?;
        conn.pragma_update(None, "user_version", VERSION + 1)?;
        drop(conn);
        assert!(Catalog::open(a.path(), b.path()).is_err());
        let conn = Connection::open(a.path().join(DATABASE))?;
        assert_eq!(
            conn.pragma_query_value(None, "journal_mode", |r| r.get::<_, String>(0))?,
            "delete"
        );
        Ok(())
    }
    #[cfg(unix)]
    #[test]
    fn replaced_lease_disables_old_session() -> Result<()> {
        let a = tempdir()?;
        let b = tempdir()?;
        let c = Catalog::create(a.path(), b.path())?;
        let path = b.path().join(MARKER);
        let saved = b.path().join("saved");
        fs::rename(&path, &saved)?;
        fs::copy(saved, path)?;
        assert!(c.check_roots().is_err());
        Ok(())
    }
}
