//! Version-bound, offline, no-clobber export of a query snapshot.
use crate::{
    Catalog, checked_root,
    decisions::{Asset, Query, Revision},
    digest, id, identity, receipt, safe_path, save_receipt,
};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
};
use tidy_core::{
    delivery::{self, Part},
    paths::independent,
    staging::{StagedFile, hash_path, stage},
};

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ExportRequest {
    pub query: Query,
    pub scope: String,
    #[serde(default)]
    pub checked: Vec<Revision>,
    pub representation: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Entry {
    pub asset_id: String,
    pub role: String,
    pub name: String,
    pub relative_target: String,
    pub existing: bool,
    pub file_id: String,
    pub sha256: String,
    pub bytes: u64,
}
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Preview {
    pub plan_id: String,
    pub digest: String,
    pub assets: usize,
    pub files: usize,
    pub existing: usize,
    pub entries: Vec<Entry>,
}
#[derive(Serialize, Deserialize, Default, Debug)]
pub struct Report {
    pub copied: u64,
    pub existing: u64,
    pub errors: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct Frozen {
    library: String,
    epoch: String,
    target: PathBuf,
    identity: String,
    groups: Vec<Group>,
}
#[derive(Serialize, Deserialize)]
struct Group {
    version: Revision,
    signature: String,
    dir: String,
    stem: String,
    entries: Vec<Entry>,
}

fn select(c: &Catalog, req: &ExportRequest) -> Result<Vec<Asset>> {
    let tx = c.conn.unchecked_transaction()?;
    let assets = match req.scope.as_str() {
        "checked" => {
            let mut seen = HashSet::new();
            let mut rows = Vec::new();
            for v in &req.checked {
                ensure!(seen.insert(&v.asset_id), "重复勾选");
                let a = c.asset(&v.asset_id)?;
                ensure!(
                    a.asset_rev == v.asset_rev && a.decision_rev == v.decision_rev,
                    "勾选版本已变化，请重新确认"
                );
                rows.push(a);
            }
            rows
        }
        "all" | "selected" => c
            .matching(&req.query)?
            .into_iter()
            .filter(|a| a.decision != "reject" && (req.scope == "all" || a.decision == "select"))
            .collect(),
        _ => bail!("无效的导出范围"),
    };
    tx.commit()?;
    ensure!(!assets.is_empty(), "当前范围没有可导出的资产");
    ensure!(
        assets
            .iter()
            .all(|a| a.state == "complete" && a.decision != "reject"),
        "勾选包含已剔除、缺件或待确认的资产，请先处理或缩小范围"
    );
    Ok(assets)
}

struct Present {
    name: String,
    // A planning hint for this preview only. Delivery always re-hashes the
    // chosen files, including when a different asset populated this cache.
    digest: Option<String>,
}
type Occupied = BTreeMap<String, Vec<Present>>;

fn visit_names(
    root: &Path,
    dir: &str,
    mut visit: impl FnMut(&str, &str) -> Result<()>,
) -> Result<()> {
    let folder = safe_path(root, dir)?;
    crate::outside_libraries(&folder)?;
    if !folder.try_exists()? {
        return Ok(());
    }
    for entry in fs::read_dir(folder)? {
        let name = entry?
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("目标包含无法解析的文件名"))?;
        let stem = name.split('.').next().unwrap();
        // Extra members use a -role-NN suffix, but reserve their entire group.
        let base = stem
            .match_indices('-')
            .nth(2)
            .map_or(stem, |(i, _)| &stem[..i]);
        visit(base, &name)?;
    }
    Ok(())
}

fn occupied(root: &Path, dir: &str) -> Result<Occupied> {
    let mut result = Occupied::new();
    visit_names(root, dir, |base, name| {
        result
            .entry(base.to_lowercase())
            .or_default()
            .push(Present {
                name: name.into(),
                digest: None,
            });
        Ok(())
    })?;
    Ok(result)
}

fn reused(
    root: &Path,
    folder: &str,
    names: &[String],
    entries: &[Entry],
    present: &mut [Present],
) -> Result<Option<Vec<bool>>> {
    let mut found = vec![false; entries.len()];
    for file in present {
        let Some(i) = names.iter().position(|n| n == &file.name) else {
            return Ok(None);
        };
        if file.digest.is_none() {
            let p = safe_path(root, &format!("{folder}/{}", file.name))?;
            if !p.is_file() || fs::metadata(&p)?.len() != entries[i].bytes {
                return Ok(None);
            }
            file.digest = Some(hex::encode(hash_path(&p)?));
        }
        if file.digest.as_ref() != Some(&entries[i].sha256) {
            return Ok(None);
        }
        found[i] = true;
    }
    // A lone sidecar cannot identify the intended photograph.
    if !entries
        .iter()
        .zip(&found)
        .any(|(e, b)| *b && e.role != "sidecar")
    {
        return Ok(None);
    }
    Ok(Some(found))
}

fn freeze_group(
    c: &Catalog,
    root: &Path,
    asset: Asset,
    primary: bool,
    dirs: &mut HashMap<String, Occupied>,
    used: &mut HashSet<String>,
    cursor: &mut HashMap<String, u32>,
) -> Result<Group> {
    let signature = digest(&serde_json::to_vec(&asset)?);
    let mut selected = asset.members.iter().collect::<Vec<_>>();
    if primary {
        let main = selected
            .iter()
            .copied()
            .min_by_key(|m| match m.role.as_str() {
                "photo" | "still" | "embedded" => 0,
                "raw" | "video" => 1,
                _ => 2,
            })
            .context("缺少主文件")?;
        ensure!(
            !matches!(main.role.as_str(), "sidecar" | "motion" | "other"),
            "没有可以独立交付的主文件"
        );
        selected = vec![main];
    }
    let parts = selected
        .iter()
        .map(|m| Part {
            role: &m.role,
            ext: &m.ext,
            owner_ext: &m.owner_ext,
        })
        .collect::<Vec<_>>();
    let (dir, base) = delivery::series(&asset.capture_time, &parts)?;
    let occupied = match dirs.entry(dir.clone()) {
        std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
        std::collections::hash_map::Entry::Vacant(e) => e.insert(occupied(root, &dir)?),
    };
    let mut entries = Vec::new();
    for m in &selected {
        let p = c.verify_file(&m.file_id)?;
        let sha256 = c.conn.query_row(
            "SELECT sha256 FROM files WHERE file_id=?",
            [&m.file_id],
            |r| r.get(0),
        )?;
        entries.push(Entry {
            asset_id: asset.asset_id.clone(),
            role: m.role.clone(),
            name: m.name.clone(),
            file_id: m.file_id.clone(),
            sha256,
            bytes: fs::metadata(p)?.len(),
            relative_target: String::new(),
            existing: false,
        });
    }
    let prefix = format!("{}-", base.to_lowercase());
    let mut choice = None;
    let mut best = 0;
    for (stem, present) in occupied
        .range_mut(prefix.clone()..)
        .take_while(|(k, _)| k.starts_with(&prefix))
    {
        let Ok(n @ 1..=999999) = stem[prefix.len()..].parse::<u32>() else {
            continue;
        };
        let key = format!("{dir}/{stem}");
        if used.contains(&key) {
            continue;
        }
        let names = delivery::filenames(&base, n, &parts)?;
        if let Some(found) = reused(root, &dir, &names, &entries, present)? {
            let score = found.iter().filter(|b| **b).count();
            if score > best {
                best = score;
                choice = Some((stem.clone(), names, found));
            }
            if score == entries.len() {
                break;
            }
        }
    }
    if choice.is_none() {
        let next = cursor.entry(format!("{dir}/{prefix}")).or_insert(1);
        for n in *next..=999999 {
            let stem = format!("{prefix}{n:02}");
            if !occupied.contains_key(&stem) && !used.contains(&format!("{dir}/{stem}")) {
                *next = n + 1;
                choice = Some((
                    stem,
                    delivery::filenames(&base, n, &parts)?,
                    vec![false; entries.len()],
                ));
                break;
            }
        }
    }
    let (stem, names, found) = choice.context("导出序号不足")?;
    used.insert(format!("{dir}/{stem}"));
    for ((entry, name), present) in entries.iter_mut().zip(names).zip(found) {
        entry.relative_target = format!("{dir}/{name}");
        safe_path(root, &entry.relative_target)?;
        entry.existing = present;
    }
    Ok(Group {
        version: Revision {
            asset_id: asset.asset_id,
            asset_rev: asset.asset_rev,
            decision_rev: asset.decision_rev,
        },
        dir,
        stem,
        signature,
        entries,
    })
}

#[test]
fn repository_boundaries_apply_before_source_registration() -> Result<()> {
    use crate::protection::Destination;
    let root = tempfile::tempdir()?;
    let media = tempfile::tempdir()?;
    let parent = tempfile::tempdir()?;
    let mut cat = Catalog::create(root.path(), media.path())?;
    let base = dunce::canonicalize(parent.path())?;
    let repo = base.join("repo");
    let nested = repo.join("files");
    std::fs::create_dir_all(&nested)?;
    cat.conn.execute("INSERT INTO protection_targets(target_id,instance_epoch,repo_id,destination,stamp,settings,tool_version,next_due,state)
        VALUES('target',?,'repo',?,'stamp','{}','0.20.0',0,'ready')",rusqlite::params![cat.epoch, serde_json::to_string(&Destination::Disk(repo.clone()))?])?;
    for path in [&base, &repo, &nested] {
        assert!(cat.destination(path).is_err());
        assert!(cat.inbox(path).is_err());
        assert!(
            cat.inventory_source(&crate::id(), path, &Default::default())
                .is_err()
        );
    }
    assert!(cat.batches()?.is_empty());
    let sibling = base.join("inbox");
    std::fs::create_dir(&sibling)?;
    assert!(cat.inbox(&sibling)?.rows.is_empty());
    Ok(())
}

impl Catalog {
    pub(crate) fn outside_repositories(&self, path: &Path) -> Result<()> {
        let mut stmt = self
            .conn
            .prepare("SELECT destination FROM protection_targets")?;
        for row in stmt.query_map([], |r| r.get::<_, String>(0))? {
            if let crate::protection::Destination::Disk(repo) = serde_json::from_str(&row?)? {
                ensure!(independent(path, &repo), "所选目录与已登记的备份仓库重叠");
            }
        }
        Ok(())
    }

    pub fn destination(&self, target: &Path) -> Result<PathBuf> {
        self.check_roots()?;
        let target = checked_root(target)?;
        self.outside_repositories(&target)?;
        ensure!(
            independent(&target, &self.root) && independent(&target, &self.media),
            "目标与图库重叠"
        );
        let mut stmt = self
            .conn
            .prepare("SELECT source_ref FROM imports UNION SELECT target FROM generations")?;
        for original in stmt.query_map([], |r| r.get::<_, String>(0))? {
            let original = PathBuf::from(original?);
            ensure!(
                independent(&original, &target),
                "目标与导入来源或已登记的快照重叠"
            );
        }
        crate::outside_libraries(&target)?;
        Ok(target)
    }

    pub fn plan_export(
        &mut self,
        op: &str,
        target: &Path,
        request: &ExportRequest,
    ) -> Result<Preview> {
        let target = self.destination(target)?;
        let input = (&target, request);
        if let Some(old) = receipt(&self.conn, "plan_export", op, &input)? {
            return Ok(old);
        }
        ensure!(
            matches!(request.representation.as_str(), "primary" | "originals"),
            "导出表示无效"
        );
        let rows = select(self, request)?;
        let mut dirs = HashMap::new();
        let mut used = HashSet::new();
        let mut groups = Vec::new();
        let mut cursor = HashMap::new();
        let identity = identity(&target)?;
        for row in rows {
            groups.push(freeze_group(
                self,
                &target,
                row,
                request.representation == "primary",
                &mut dirs,
                &mut used,
                &mut cursor,
            )?);
        }
        let entries: Vec<_> = groups
            .iter()
            .flat_map(|g| g.entries.iter().cloned())
            .collect();
        let frozen = Frozen {
            library: self.library_id.clone(),
            epoch: self.epoch.clone(),
            identity,
            target: target.clone(),
            groups,
        };
        let json = serde_json::to_string(&frozen)?;
        let preview = Preview {
            plan_id: id(),
            digest: digest(json.as_bytes()),
            assets: frozen.groups.len(),
            files: entries.len(),
            existing: entries.iter().filter(|e| e.existing).count(),
            entries,
        };
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO export_plans VALUES(?,?,?,?,'planned')",
            params![preview.plan_id, self.epoch, preview.digest, json],
        )?;
        save_receipt(&tx, "plan_export", op, &input, &preview)?;
        tx.commit()?;
        Ok(preview)
    }

    pub fn commit_export(&mut self, op: &str, plan_id: &str, expected: &str) -> Result<Report> {
        self.check_roots()?;
        let request = (plan_id, expected);
        if let Some(old) = receipt(&self.conn, "commit_export", op, &request)? {
            return Ok(old);
        }
        let (json, state): (String, String) = self.conn.query_row(
            "SELECT plan,state FROM export_plans WHERE plan_id=? AND instance_epoch=? AND digest=?",
            params![plan_id, self.epoch, expected],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        ensure!(
            state == "planned" && digest(json.as_bytes()) == expected,
            "计划已执行或失效，请重新预演"
        );
        let frozen: Frozen = serde_json::from_str(&json)?;
        ensure!(
            frozen.library == self.library_id && frozen.epoch == self.epoch,
            "图库实例已变化"
        );
        self.destination(&frozen.target)?;
        ensure!(identity(&frozen.target)? == frozen.identity, "目标盘已变化");
        self.conn.execute(
            "UPDATE export_plans SET state='running' WHERE plan_id=?",
            [plan_id],
        )?;
        let mut report = Report::default();
        for group in &frozen.groups {
            if let Err(error) = self.deliver(&frozen, group, &mut report) {
                report.errors.push(format!(
                    "{}：{error:#}。请核对后重新预演",
                    group.version.asset_id
                ));
            }
        }
        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE export_plans SET state='finished' WHERE plan_id=?",
            [plan_id],
        )?;
        save_receipt(&tx, "commit_export", op, &request, &report)?;
        tx.commit()?;
        Ok(report)
    }

    fn deliver(&self, frozen: &Frozen, g: &Group, out: &mut Report) -> Result<()> {
        let root = &frozen.target;
        let validate = || -> Result<()> {
            self.check_roots()?;
            ensure!(identity(root)? == frozen.identity, "导出根目录已变化");
            let now = self.asset(&g.version.asset_id)?;
            ensure!(
                digest(&serde_json::to_vec(&now)?) == g.signature,
                "资产版本或决定已变化"
            );
            // Keep both fresh directory checks, but never rebuild an
            // index for every unrelated file in the same month.
            visit_names(root, &g.dir, |base, name| {
                if base.eq_ignore_ascii_case(&g.stem) {
                    let relative = format!("{}/{name}", g.dir);
                    ensure!(
                        g.entries
                            .iter()
                            .any(|e| e.existing && e.relative_target == relative),
                        "同组目标已变化"
                    );
                }
                Ok(())
            })?;
            for e in &g.entries {
                let p = safe_path(root, &e.relative_target)?;
                if e.existing {
                    ensure!(hex::encode(hash_path(&p)?) == e.sha256, "已有副本已变化");
                } else {
                    ensure!(!p.try_exists()?, "预演后的空位已被占用");
                }
            }
            Ok(())
        };
        validate()?;
        let mut sources = Vec::new();
        for e in &g.entries {
            sources.push(self.verify_file(&e.file_id)?);
        }
        let mut stage_files = Vec::new();
        let dir = safe_path(root, &g.dir)?;
        if g.entries.iter().any(|e| !e.existing) {
            fs::create_dir_all(&dir)?;
            safe_path(root, &g.dir)?;
        }
        for (e, src) in g.entries.iter().zip(sources) {
            if !e.existing {
                let hash: [u8; 32] = hex::decode(&e.sha256)?
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("无效摘要"))?;
                let file = if e.bytes == 0 {
                    ensure!(e.role == "sidecar" && e.sha256 == digest(&[]), "空媒体");
                    let mut empty = StagedFile::new(&dir)?;
                    empty.as_file_mut().sync_all()?;
                    empty
                } else {
                    stage(&src, &dir, e.bytes, &hash)?
                };
                stage_files.push((e, file));
            }
        }
        validate()?;
        for (e, f) in stage_files {
            f.persist_noclobber(&safe_path(root, &e.relative_target)?)?;
            out.copied += 1;
        }
        out.existing += g.entries.iter().filter(|e| e.existing).count() as u64;
        Ok(())
    }
}

#[test]
fn suffixed_conflicts_reserve_the_entire_group() -> Result<()> {
    let root = tempfile::tempdir()?;
    let dir = root.path().join("Undated");
    fs::create_dir(&dir)?;
    for name in [
        "Img-Undated-01.jpg",
        "Img-Undated-01-sidecar-03.xmp",
        "Img-Undated-02-photo-01.jpg",
    ] {
        fs::write(dir.join(name), b"x")?;
    }
    let index = occupied(&checked_root(root.path())?, "Undated")?;
    assert_eq!(index["img-undated-01"].len(), 2);
    assert_eq!(index["img-undated-02"].len(), 1);
    Ok(())
}
