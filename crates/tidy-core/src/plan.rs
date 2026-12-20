//! Read-only group placement. Advance the in-memory directory view only
//! after a successful operation, including a completed dry-run group.
use crate::{MediaType, Policy, format::detect_media_type, paths::path_key, staging::hash_path};
use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Local};
use std::{
    collections::{BTreeSet, HashMap, HashSet, hash_map::Entry},
    fs,
    path::{Path, PathBuf},
};

const MAX_SEQ: u32 = 9999;

#[derive(Debug, Clone, Copy)]
pub struct Member<'a> {
    pub src: &'a Path,
    pub hash: [u8; 32],
    pub bytes: u64,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct Placement {
    pub dst: PathBuf,
    pub existing: bool,
}

#[derive(Debug, Clone, Copy)]
pub enum Naming<'a> {
    Archive(&'a MediaType, &'a DateTime<Local>),
    Flat,
}

#[derive(Debug, Clone, Copy)]
pub struct Options<'a> {
    pub policy: Policy,
    pub naming: Naming<'a>,
    pub compare: bool,
}

fn stem(path: &Path) -> String {
    path.file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .to_lowercase()
}

struct Series {
    base: String,
    extension: String,
    archive: bool,
}

impl Series {
    fn new(src: &Path, naming: Naming<'_>) -> Result<Self> {
        let ext = src
            .extension()
            .and_then(|s| s.to_str())
            .context("无效扩展名")?;
        let (base, extension, archive) = match naming {
            Naming::Archive(kind, time) => (
                format!("{}-{}", kind.prefix(), time.format("%Y%m%d%H%M%S")),
                ext.to_lowercase(),
                true,
            ),
            Naming::Flat => (
                src.file_stem()
                    .and_then(|s| s.to_str())
                    .context("无效文件名")?
                    .to_owned(),
                ext.into(),
                false,
            ),
        };
        Ok(Self {
            base,
            extension,
            archive,
        })
    }

    fn path(&self, root: &Path, seq: u32) -> PathBuf {
        if seq == 1 && !self.archive {
            root.join(format!("{}.{}", self.base, self.extension))
        } else {
            root.join(format!("{}-{seq:02}.{}", self.base, self.extension))
        }
    }
}

#[derive(Default)]
struct Index {
    stale: bool,
    names: HashMap<String, Vec<PathBuf>>,
    numbers: HashMap<String, BTreeSet<u32>>,
    // Desktop groups reserve the stem, CLI groups become comparable slots.
    reserved: HashSet<String>,
    planned: HashMap<PathBuf, [u8; 32]>,
    next: HashMap<Vec<String>, u32>,
}

fn slot(name: String, policy: Policy) -> String {
    // Legacy CLI treats even an unpadded "-1" as occupying sequence 01.
    if policy == Policy::Cli017 {
        if let Some((prefix, seq)) = name.rsplit_once('-') {
            if let Ok(number) = seq.parse::<u32>() {
                return format!("{prefix}-{number:02}");
            }
        }
    }
    name
}

impl Index {
    fn insert(&mut self, path: PathBuf, policy: Policy) {
        let name = slot(stem(&path), policy);
        if let Some((base, seq)) = name.rsplit_once('-') {
            if let Ok(n) = seq.parse::<u32>() {
                if policy == Policy::Cli017 || (1..=MAX_SEQ).contains(&n) {
                    self.numbers.entry(base.into()).or_default().insert(n);
                }
            }
        }
        self.names.entry(name).or_default().push(path);
    }

    fn read(dir: &Path, policy: Policy) -> Result<Self> {
        let mut index = Self::default();
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(index),
            Err(e) => return Err(e.into()),
        };
        for entry in entries {
            index.insert(entry?.path(), policy);
        }
        Ok(index)
    }

    fn candidate(
        &mut self,
        mut paths: Vec<PathBuf>,
        members: &[Member<'_>],
        compare: bool,
        policy: Policy,
    ) -> Result<Option<Vec<Placement>>> {
        let mut existing = vec![false; paths.len()];
        let mut visited = HashSet::new();
        for i in 0..paths.len() {
            let key = stem(&paths[i]);
            if self.reserved.contains(&key) {
                return Ok(None);
            }
            if !visited.insert(key.clone()) {
                continue;
            }
            if let Some(taken) = self.names.get(&key) {
                if !compare {
                    return Ok(None);
                }
                let mut media = false;
                for p in taken.iter().filter(|p| detect_media_type(p).is_some()) {
                    media = true;
                    let Some(idx) = paths.iter().position(|dst| {
                        dst == p || (cfg!(windows) && path_key(dst) == path_key(p))
                    }) else {
                        return Ok(None);
                    };
                    if existing[idx] {
                        return Ok(None);
                    }
                    let m = &members[idx];
                    let matches = if let Some(hash) = self.planned.get(p) {
                        *hash == m.hash
                    } else {
                        let meta = fs::symlink_metadata(p)?;
                        if !meta.is_file() || meta.len() != m.bytes {
                            return Ok(None);
                        }
                        let digest = hash_path(p)?;
                        // This is a planning hint only. Commit re-reads reused
                        // targets and a failed commit invalidates the index.
                        if policy == Policy::Cli017 {
                            self.planned.insert(p.clone(), digest);
                        }
                        digest == m.hash
                    };
                    if !matches {
                        return Ok(None);
                    }
                    if policy == Policy::Cli017 {
                        paths[idx].clone_from(p);
                    }
                    existing[idx] = true;
                }
                if !media {
                    return Ok(None);
                }
            }
        }
        // Re-probe exact paths absent from the initial directory snapshot.
        for (p, already) in paths.iter().zip(&existing) {
            if !already {
                match fs::symlink_metadata(p) {
                    Ok(_) => return Ok(None),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        Ok(Some(
            paths
                .into_iter()
                .zip(existing)
                .map(|(dst, existing)| Placement { dst, existing })
                .collect(),
        ))
    }
}

#[derive(Default)]
pub struct Planner {
    policy: Option<Policy>,
    dirs: HashMap<PathBuf, Index>,
}

impl Planner {
    /// Return a plan without touching the filesystem or consuming a free
    /// sequence. The caller serializes plan -> commit -> record for each group.
    pub fn plan_copy(
        &mut self,
        dir: &Path,
        members: &[Member<'_>],
        options: Options<'_>,
    ) -> Result<Vec<Placement>> {
        let Options {
            policy,
            naming,
            compare,
        } = options;
        ensure!(policy != Policy::Catalog1, "图库导出需要单独的策略");
        ensure!(
            *self.policy.get_or_insert(policy) == policy,
            "同一批次不能切换导出策略"
        );
        ensure!(
            (1..=2).contains(&members.len()) && members.iter().all(|m| m.bytes > 0),
            "成员为空或数量异常"
        );
        let series = members
            .iter()
            .map(|m| Series::new(m.src, naming))
            .collect::<Result<Vec<_>>>()?;
        let paths = |seq| series.iter().map(|s| s.path(dir, seq)).collect::<Vec<_>>();
        let first = paths(1);
        if let [a, b] = first.as_slice() {
            ensure!(path_key(a) != path_key(b), "组内目标重名");
        }
        let index = match self.dirs.entry(dir.to_owned()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(Index::read(dir, policy)?),
        };
        if index.stale {
            // Reservations belong to completed workspace groups, not the
            // directory snapshot. A standalone photo must never acquire a
            // different group's movie after an unrelated write failed.
            let mut fresh = Index::read(dir, policy)?;
            fresh.reserved = std::mem::take(&mut index.reserved);
            *index = fresh;
        }
        if compare {
            let mut numbers = BTreeSet::new();
            for (path, item) in first.iter().zip(&series) {
                if index.names.contains_key(&stem(path)) {
                    numbers.insert(1);
                }
                if let Some(used) = index.numbers.get(&item.base.to_lowercase()) {
                    numbers.extend(used.iter().copied());
                }
            }
            let mut partial = None;
            for seq in numbers {
                if let Some(group) = index.candidate(paths(seq), members, true, policy)? {
                    if group.iter().all(|p| p.existing) {
                        return Ok(group);
                    }
                    if partial.is_none() && group.iter().any(|p| p.existing) {
                        partial = Some(group);
                    }
                }
            }
            if let Some(group) = partial {
                return Ok(group);
            }
        }
        let key = first.iter().map(|p| stem(p)).collect::<Vec<_>>();
        let start = index.next.get(&key).copied().unwrap_or(1);
        for n in start..=MAX_SEQ {
            if let Some(plan) = index.candidate(paths(n), members, false, policy)? {
                // Skip only previously occupied numbers. The candidate itself
                // stays free until record() succeeds.
                index.next.insert(key, n);
                return Ok(plan);
            }
        }
        bail!("同一时间戳序号已用尽")
    }

    pub fn record(&mut self, members: &[Member<'_>], plan: &[Placement]) -> Result<()> {
        let policy = self.policy.context("缺少导出策略")?;
        let dir = plan
            .first()
            .and_then(|p| p.dst.parent())
            .context("缺少输出目录")?;
        ensure!(
            members.len() == plan.len() && plan.iter().all(|p| p.dst.parent() == Some(dir)),
            "计划与成员不匹配"
        );
        let index = self.dirs.get_mut(dir).context("缺少导出目录索引")?;
        for (member, placement) in members.iter().zip(plan) {
            if policy == Policy::Workspace023 {
                index.reserved.insert(stem(&placement.dst));
            } else if !placement.existing {
                index.insert(placement.dst.clone(), policy);
                index.planned.insert(placement.dst.clone(), member.hash);
            }
        }
        Ok(())
    }

    /// Reload actual files after a partial write or an intervening writer.
    pub fn invalidate(&mut self, dir: &Path) {
        if let Some(index) = self.dirs.get_mut(dir) {
            index.stale = true;
        }
    }
}
