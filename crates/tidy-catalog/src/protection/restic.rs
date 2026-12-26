//! Process adapter. Child environments are constructed from scratch. Never
//! serialize credentials, command output, or paths from tool diagnostics.
use super::{Destination, RecoveryCard, Settings};
use crate::{Catalog, checked_root, digest, empty, identity, link, recovery::Snapshot, safe_path};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File},
    io::{BufRead, BufReader, Seek, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use tidy_core::{
    paths::{independent, is_direct_path},
    staging::hash_path,
};

pub const RESTIC_VERSION: &str = "0.20.0";
const KEY: &str = "muffin-index.json";
const MANIFEST: &str = "library.jsonl";
const BOOT: &str = "bootstrap.json";
const OFFLINE: &str = "recovery.json";

// These values are provided by the trusted native credential provider only.
pub struct Restic {
    executable: PathBuf,
    hash: [u8; 32],
    password: String,
    credentials: Option<(String, String)>,
    #[cfg(test)]
    pub(super) test_ca: Option<PathBuf>,
}
fn valid_value(v: &str) -> bool {
    !v.trim().is_empty() && !v.chars().any(char::is_control)
}
pub(super) fn hex_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}
impl Destination {
    pub(super) fn location(&self) -> Result<String> {
        match self {
            Destination::Disk(dir) => {
                ensure!(
                    dir.is_absolute() && is_direct_path(dir) && dir.is_dir(),
                    "备份磁盘离线或已重定向"
                );
                Ok(dir.to_str().context("仓库路径无效")?.into())
            }
            Destination::Rest(endpoint) => {
                // Explicit HTTPS origin with a conservative ASCII path.
                // No userinfo, query, fragments or escaped backend arguments.
                let url = endpoint
                    .strip_prefix("https://")
                    .context("仅支持 HTTPS Restic 服务")?;
                let (authority, path) = url.split_once('/').unwrap_or((url, ""));
                let host = match authority.split_once(':') {
                    Some((host, port)) => {
                        ensure!(port.parse::<u16>().is_ok_and(|n| n > 0), "端口无效");
                        host
                    }
                    None => authority,
                };
                ensure!(
                    host.len() <= 253
                        && host.split('.').all(|s| !s.is_empty()
                            && s.len() <= 63
                            && !s.starts_with('-')
                            && !s.ends_with('-')
                            && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
                        && path.len() <= 2048
                        && path
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"._-/".contains(&b))
                        && !path.split('/').any(|s| matches!(s, "." | ".."))
                        && !path.starts_with('/')
                        && !path.contains("//"),
                    "仓库地址不应包含凭据、转义或多义路径"
                );
                Ok(format!("rest:{endpoint}"))
            }
        }
    }
    fn unrelated(&self, path: &Path) -> Result<()> {
        if let Self::Disk(d) = self {
            ensure!(independent(d, path), "恢复目录与仓库重叠");
        }
        Ok(())
    }
}
impl Restic {
    pub fn new(executable: &Path, version: &str, password: String) -> Result<Self> {
        ensure!(version == RESTIC_VERSION, "Restic 版本与锁定版本不符");
        ensure!(valid_value(&password), "仓库密码为空或包含控制字符");
        let executable = dunce::canonicalize(executable)?;
        let hash = hash_path(&executable)?;
        let tool = Self {
            executable,
            hash,
            password,
            credentials: None,
            #[cfg(test)]
            test_ca: None,
        };
        let mut cmd = tool.command()?;
        let info: Value = serde_json::from_reader(run(
            cmd.args(["version", "--json"]),
            Duration::from_secs(20),
        )?)?;
        ensure!(
            info["message_type"] == "version" && info["version"] == RESTIC_VERSION,
            "Restic 版本核验失败"
        );
        Ok(tool)
    }

    pub fn with_rest_credentials(mut self, username: String, password: String) -> Result<Self> {
        ensure!(
            valid_value(&username) && valid_value(&password) && !username.contains(':'),
            "远端凭据无效"
        );
        self.credentials = Some((username, password));
        Ok(self)
    }

    fn command(&self) -> Result<Command> {
        ensure!(
            is_direct_path(&self.executable) && hash_path(&self.executable)? == self.hash,
            "Restic 工具被替换"
        );
        let mut cmd = Command::new(&self.executable);
        cmd.env_clear();
        for key in ["SYSTEMROOT", "WINDIR", "TEMP", "TMP", "TMPDIR"] {
            if let Some(val) = std::env::var_os(key) {
                cmd.env(key, val);
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x08000000);
        }
        Ok(cmd)
    }

    /// Run outside the writer before requesting a database cut. A second
    /// identity check immediately before backup fences unplug/replacement.
    pub fn check_target(&self, status: &super::TargetStatus) -> Result<()> {
        self.repository(&status.destination, &status.settings)?
            .matches(&status.repo_id)
    }

    pub(super) fn repository<'a>(
        &'a self,
        destination: &'a Destination,
        settings: &Settings,
    ) -> Result<Repository<'a>> {
        let stamp = match destination {
            Destination::Disk(path) => Some(identity(path)?),
            Destination::Rest(_) => None,
        };
        Ok(Repository {
            tool: self,
            destination,
            stamp,
            location: destination.location()?,
            upload: settings.upload_kib,
            download: settings.download_kib,
        })
    }
}

// Redirect output to an anonymous temporary file. A slow child cannot fill an
// unread pipe, and a large snapshot listing need not be materialized in RAM.
fn run(cmd: &mut Command, budget: Duration) -> Result<File> {
    let mut file = tempfile::tempfile()?;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(file.try_clone()?)
        .stderr(Stdio::null())
        .spawn()
        .context("Restic 无法启动")?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                ensure!(
                    status.success(),
                    "Restic 未完整执行，退出码 {:?}",
                    status.code()
                );
                file.rewind()?;
                return Ok(file);
            }
            Ok(None) if start.elapsed() < budget => thread::sleep(Duration::from_millis(30)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                bail!("Restic 等待超时或进程中断");
            }
        }
    }
}

pub(super) struct Repository<'a> {
    tool: &'a Restic,
    destination: &'a Destination,
    stamp: Option<String>,
    location: String,
    upload: u32,
    download: u32,
}

type Listing = BTreeMap<String, u64>;
fn inventory(dir: &Path, index: bool) -> Result<Listing> {
    let mut rows = BTreeMap::new();
    let required = if index {
        [KEY, MANIFEST, BOOT]
    } else {
        [crate::DATABASE, MANIFEST, BOOT]
    };
    for name in required {
        let path = safe_path(dir, name)?;
        let meta = fs::symlink_metadata(path)?;
        ensure!(meta.is_file(), "索引文件不可用");
        rows.insert(name.to_owned(), meta.len());
    }
    if !index {
        let mut todo = Vec::new();
        if safe_path(dir, "Originals")?.try_exists()? {
            todo.push("Originals".to_owned());
        }
        while let Some(sub) = todo.pop() {
            for e in fs::read_dir(safe_path(dir, &sub)?)? {
                let e = e?;
                let rel = format!("{sub}/{}", e.file_name().to_str().context("无效的原件名")?);
                let path = safe_path(dir, &rel)?;
                let meta = fs::symlink_metadata(path)?;
                if meta.is_dir() {
                    todo.push(rel);
                } else {
                    ensure!(meta.is_file(), "快照含特殊文件");
                    rows.insert(rel, meta.len());
                }
            }
        }
    }
    Ok(rows)
}

impl Repository<'_> {
    fn call(&self, args: &[&str], working: Option<&Path>, readonly: bool) -> Result<File> {
        if let (Destination::Disk(p), Some(stamp)) = (self.destination, &self.stamp) {
            ensure!(
                is_direct_path(p) && identity(p)? == *stamp,
                "仓库目录已变化"
            );
        }
        let mut cmd = self.tool.command()?;
        cmd.env("RESTIC_REPOSITORY", &self.location)
            .env("RESTIC_PASSWORD", &self.tool.password);
        if matches!(self.destination, Destination::Rest(_)) {
            #[cfg(test)]
            if let Some(path) = &self.tool.test_ca {
                cmd.arg("--cacert").arg(path);
            }
            if let Some((user, password)) = &self.tool.credentials {
                cmd.env("RESTIC_REST_USERNAME", user)
                    .env("RESTIC_REST_PASSWORD", password);
            }
        }
        if let Some(dir) = working {
            cmd.current_dir(dir);
        }
        if readonly {
            cmd.arg("--no-lock");
        }
        cmd.args([
            "--no-cache",
            "--json",
            "--limit-upload",
            &self.upload.to_string(),
            "--limit-download",
            &self.download.to_string(),
        ]);
        let limit = if matches!(args[0], "init" | "cat" | "snapshots") {
            Duration::from_secs(90)
        } else {
            Duration::from_secs(24 * 3600)
        };
        run(cmd.args(args), limit)
    }
    pub(super) fn id(&self, initialize: bool) -> Result<String> {
        if initialize {
            if let Destination::Disk(dir) = self.destination {
                empty(dir)?;
            }
            self.call(&["init"], None, false)?;
        }
        let cfg: Value = serde_json::from_reader(self.call(&["cat", "config"], None, true)?)?;
        let id = cfg["id"]
            .as_str()
            .filter(|s| hex_id(s))
            .context("无法读取仓库标识")?;
        Ok(id.into())
    }
    pub(super) fn matches(&self, expected: &str) -> Result<()> {
        ensure!(self.id(false)? == expected, "仓库身份不符，需新建绑定");
        Ok(())
    }
    pub(super) fn snapshot(&self, dir: &Path, tag: &str, index: bool) -> Result<String> {
        let rows = inventory(dir, index)?;
        let mut list = tempfile::NamedTempFile::new()?;
        for rel in rows.keys() {
            list.write_all(rel.as_bytes())?;
            list.write_all(&[0])?;
        }
        list.flush()?;
        let path = list.path().to_str().context("清单文件名无效")?;
        let out = self.call(
            &[
                "backup",
                "--force",
                "--host",
                "muffin-library",
                "--tag",
                tag,
                "--files-from-raw",
                path,
            ],
            Some(dir),
            false,
        )?;
        let mut id = None;
        for line in BufReader::new(out).lines() {
            let m: Value = serde_json::from_str(&line?)?;
            if m["message_type"] == "summary" {
                ensure!(
                    id.is_none() && m["total_files_processed"] == rows.len() as u64,
                    "工具报告数量不符"
                );
                id = m["snapshot_id"]
                    .as_str()
                    .filter(|s| hex_id(s))
                    .map(str::to_owned);
            }
            ensure!(m["message_type"] != "error", "备份不完整");
        }
        id.context("工具未返回完整快照 ID")
    }
    pub(super) fn inspect(&self, id: &str, index: bool, expected: Option<&Path>) -> Result<()> {
        ensure!(hex_id(id), "需要完整 Restic 快照 ID");
        let mut listing = Listing::new();
        let mut seen = HashSet::new();
        let mut header = false;
        let input = self.call(&["ls", id], None, true)?;
        for line in BufReader::new(input).lines() {
            let v: Value = serde_json::from_str(&line?)?;
            if v["message_type"] == "snapshot" {
                ensure!(!header && v["id"] == id, "快照 ID 不一致");
                header = true;
                continue;
            }
            ensure!(v["message_type"] == "node", "无法识别快照项目");
            let rel = v["path"]
                .as_str()
                .and_then(|s| s.strip_prefix('/'))
                .context("无效的快照路径")?;
            for c in rel.split('/') {
                crate::component(c)?;
            }
            ensure!(seen.insert(rel.to_lowercase()), "重复快照路径");
            let under = rel.starts_with("Originals/");
            match v["type"].as_str() {
                Some("dir") if !index && (under || rel == "Originals") => continue,
                Some("file")
                    if matches!(rel, MANIFEST | BOOT)
                        || (index && rel == KEY)
                        || (!index && (rel == crate::DATABASE || under)) => {}
                _ => bail!("快照包含清单范围外的项目"),
            }
            listing.insert(rel.to_owned(), v["size"].as_u64().context("缺少文件长度")?);
        }
        ensure!(header && listing.len() >= 3, "快照清单不完整");
        if let Some(dir) = expected {
            ensure!(listing == inventory(dir, index)?, "目标列表与封代清单不符");
        }
        Ok(())
    }
    /// A positively missing snapshot is specific to its generation. An
    /// unreadable listing is not proof of absence. In that case the caller
    /// must account for possible shared data or tree-pack damage.
    pub(super) fn confirmed_absent(&self, id: &str) -> bool {
        #[derive(Deserialize)]
        struct SnapshotRef {
            id: String,
        }
        let list = || -> Result<Vec<SnapshotRef>> {
            Ok(serde_json::from_reader(self.call(
                &["snapshots"],
                None,
                true,
            )?)?)
        };
        list().is_ok_and(|rows| rows.iter().all(|r| hex_id(&r.id) && r.id != id))
    }
    pub(super) fn restore(&self, id: &str, dir: &Path) -> Result<()> {
        ensure!(hex_id(id) && is_direct_path(dir), "恢复参数无效");
        empty(dir)?;
        let target = dir.to_str().context("还原目录无效")?;
        self.call(
            &[
                "restore",
                id,
                "--target",
                target,
                "--verify",
                "--overwrite",
                "never",
            ],
            None,
            true,
        )?;
        Ok(())
    }
}

/// Only the recovery description and repository references are detached.
/// Library paths, file listings and asset state remain in encrypted snapshots.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Detached {
    card: RecoveryCard,
    offline_repo_id: String,
    offline_index_id: String,
}

impl RecoveryCard {
    pub(super) fn write_index(&mut self, dir: &Path) -> Result<()> {
        let raw = self.index_bytes()?;
        let mut file = File::create_new(safe_path(dir, KEY)?)?;
        file.write_all(&raw)?;
        file.sync_all()?;
        self.index_digest = digest(&raw);
        Ok(())
    }
    fn index_bytes(&self) -> Result<Vec<u8>> {
        let mut original = self.clone();
        original.index_id.clear();
        original.index_digest.clear();
        Ok(serde_json::to_vec(&original)?)
    }
    pub(super) fn validate(&self) -> Result<()> {
        ensure!(
            match (self.schema_version, self.exposure_seq, self.charge_seq) {
                (1, None, None) => true,
                (2, Some(exposures), Some(charges)) => exposures >= 0 && charges >= 0,
                _ => false,
            } && self.tool_version == RESTIC_VERSION
                && self.through_seq >= 0
                && [
                    self.repo_id.as_str(),
                    &self.snapshot_id,
                    &self.index_id,
                    &self.digest,
                    &self.index_digest
                ]
                .into_iter()
                .all(hex_id)
                && self.snapshot_id != self.index_id
                && digest(&self.index_bytes()?) == self.index_digest,
            "恢复引导信息不完整或已变化"
        );
        Ok(())
    }
    pub(super) fn readback(&self, dir: &Path) -> Result<Snapshot> {
        let snapshot = Catalog::verify_snapshot(dir, &self.digest)?;
        ensure!(
            snapshot.generation_id == self.generation_id
                && snapshot.through_seq == self.through_seq
                && snapshot.exposure_seq == self.exposure_seq.unwrap_or_default()
                && snapshot.charge_seq == self.charge_seq.unwrap_or_default()
                && snapshot.files as u64 == self.files,
            "恢复的代次与回执不符"
        );
        Ok(snapshot)
    }
}

impl Repository<'_> {
    pub(super) fn read_index(&self, id: &str, card: &RecoveryCard, scratch: &Path) -> Result<()> {
        card.validate()?;
        self.inspect(id, true, None)?;
        self.restore(id, scratch)?;
        ensure!(
            hex::encode(hash_path(&safe_path(scratch, KEY)?)?) == card.index_digest,
            "加密索引内容不符"
        );
        let boot = fs::read(safe_path(scratch, BOOT)?)?;
        ensure!(digest(&boot) == card.digest, "索引引导文件摘要错误");
        let header: Value = serde_json::from_slice(&boot)?;
        let h = &header["header"];
        ensure!(
            header["jsonl_sha256"] == hex::encode(hash_path(&safe_path(scratch, MANIFEST)?)?)
                && h["library_id"] == card.library_id
                && h["instance_epoch"] == card.instance_epoch
                && h["generation_id"] == card.generation_id
                && h["through_seq"] == card.through_seq
                && h["exposure_seq"] == serde_json::to_value(card.exposure_seq)?
                && h["charge_seq"] == serde_json::to_value(card.charge_seq)?
                && h["files"] == card.files,
            "加密清单或库身份不符"
        );
        Ok(())
    }
}

impl Restic {
    /// Retain the returned digest separately from the export. The independent
    /// index repository intentionally uses a new repository ID.
    pub fn export_index(
        &self,
        destination: &Destination,
        card: &RecoveryCard,
        empty_dir: &Path,
    ) -> Result<String> {
        card.validate()?;
        let dir = checked_root(empty_dir)?;
        destination.unrelated(&dir)?;
        crate::empty_destination(&dir)?;
        let repo = self.repository(destination, &Settings::default())?;
        repo.matches(&card.repo_id)?;
        let src = tempfile::tempdir()?;
        repo.read_index(&card.index_id, card, &checked_root(src.path())?)?;
        let path = safe_path(&dir, "restic-index")?;
        fs::create_dir(&path)?;
        let independent = Destination::Disk(path);
        let copy = self.repository(&independent, &Settings::default())?;
        let offline_repo_id = copy.id(true)?;
        ensure!(
            offline_repo_id != card.repo_id,
            "独立索引仓库与主要目标相同"
        );
        let offline_index_id = copy.snapshot(
            &checked_root(src.path())?,
            &format!("index-{}", card.generation_id),
            true,
        )?;
        let back = tempfile::tempdir()?;
        copy.read_index(&offline_index_id, card, &checked_root(back.path())?)?;
        let packet = Detached {
            card: card.clone(),
            offline_repo_id,
            offline_index_id,
        };
        let raw = serde_json::to_vec_pretty(&packet)?;
        let mut file = File::create_new(safe_path(&dir, OFFLINE)?)?;
        file.write_all(&raw)?;
        file.sync_all()?;
        let stamp = digest(&raw);
        Self::read_card(&dir, &stamp)?;
        Ok(stamp)
    }
    fn read_packet(dir: &Path, expected: &str) -> Result<Detached> {
        let path = safe_path(&checked_root(dir)?, OFFLINE)?;
        let meta = fs::symlink_metadata(&path)?;
        ensure!(
            meta.is_file() && !link(&meta) && meta.len() <= 65536,
            "离线引导文件无效"
        );
        let raw = fs::read(path)?;
        ensure!(digest(&raw) == expected, "请使用独立保存的引导摘要");
        let packet: Detached = serde_json::from_slice(&raw)?;
        packet.card.validate()?;
        ensure!(
            hex_id(&packet.offline_repo_id) && hex_id(&packet.offline_index_id),
            "独立索引引导无效"
        );
        Ok(packet)
    }
    pub fn read_card(dir: &Path, digest: &str) -> Result<RecoveryCard> {
        Ok(Self::read_packet(dir, digest)?.card)
    }
    pub fn verify_index(&self, dir: &Path, digest: &str) -> Result<RecoveryCard> {
        let detached = Self::read_packet(dir, digest)?;
        let dest = Destination::Disk(safe_path(&checked_root(dir)?, "restic-index")?);
        let copy = self.repository(&dest, &Settings::default())?;
        copy.matches(&detached.offline_repo_id)?;
        let stage = tempfile::tempdir()?;
        copy.read_index(
            &detached.offline_index_id,
            &detached.card,
            &checked_root(stage.path())?,
        )?;
        Ok(detached.card)
    }
    /// An independently exported index remains valid even when the remote
    /// index snapshot has disappeared. All data files are still read back.
    pub fn extract_with_index(
        &self,
        destination: &Destination,
        index: &Path,
        digest: &str,
        empty_dir: &Path,
    ) -> Result<Snapshot> {
        let index = checked_root(index)?;
        destination.unrelated(&index)?;
        ensure!(
            independent(&index, &checked_root(empty_dir)?),
            "恢复目录与索引重叠"
        );
        let card = self.verify_index(&index, digest)?;
        self.extract_verified(destination, &card, empty_dir, false)
    }

    pub fn extract(
        &self,
        destination: &Destination,
        card: &RecoveryCard,
        empty_dir: &Path,
    ) -> Result<Snapshot> {
        self.extract_verified(destination, card, empty_dir, true)
    }

    fn extract_verified(
        &self,
        destination: &Destination,
        card: &RecoveryCard,
        empty_dir: &Path,
        verify_repository_index: bool,
    ) -> Result<Snapshot> {
        card.validate()?;
        let dir = checked_root(empty_dir)?;
        destination.unrelated(&dir)?;
        crate::empty_destination(&dir)?;
        let repo = self.repository(destination, &Settings::default())?;
        repo.matches(&card.repo_id)?;
        if verify_repository_index {
            let index = tempfile::tempdir()?;
            repo.read_index(&card.index_id, card, &checked_root(index.path())?)?;
        }
        repo.inspect(&card.snapshot_id, false, None)?;
        repo.restore(&card.snapshot_id, &dir)?;
        card.readback(&dir)
    }
}
