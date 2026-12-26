//! Grouping is a separate view. Keep the catalog's query order outside groups
//! even when a representative changes or scores are unavailable.
use super::*;
use chrono::NaiveDateTime;
use std::collections::VecDeque;
use visual::Visual;

mod bulk;
#[cfg(test)]
mod tests;

pub(super) struct Scene {
    pub device: String,
    pub batch: String,
    pub ordinal: i64,
    pub timestamp: Option<i64>,
    pub fallback: bool,
    pub visual: Option<Visual>,
    cached: bool,
}

struct Clock {
    timestamp: Option<i64>,
    fallback: bool,
}

impl Clock {
    fn new(capture_time: &str, source: Option<&str>, offset: Option<i64>) -> Self {
        let timestamp = NaiveDateTime::parse_from_str(capture_time, "%Y-%m-%d %H:%M:%S")
            .ok()
            .and_then(|t| t.and_utc().timestamp().checked_sub(offset.unwrap_or(0)));
        let fallback = timestamp.is_none() || matches!(source, Some("FileModified" | "") | None);
        Self {
            timestamp,
            fallback,
        }
    }
}

type Capture = (Option<String>, Option<i64>, String, String, i64);
pub(super) fn scene(conn: &Connection, asset: &Asset, profile: &Profile) -> Result<Option<Scene>> {
    let Some(file) = primary(asset) else {
        return Ok(None);
    };
    let record: Option<Capture> = conn
        .prepare_cached(
            "SELECT json_extract(p.value,'$.meta.source'),json_extract(p.value,'$.meta.offset'),
                i.source_identity,i.batch_id,t.rowid
         FROM asset_versions v JOIN json_each(v.capture_evidence) p
         JOIN import_items t ON t.file_id=?3 JOIN imports i USING(batch_id)
         WHERE v.asset_id=?1 AND v.asset_rev=?2 AND json_extract(p.value,'$.file_id')=?3
         ORDER BY i.rowid,t.source_relpath LIMIT 1",
        )?
        .query_row(params![asset.asset_id, asset.asset_rev, file], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .optional()?;
    let Some((source, offset, origin, batch, ordinal)) = record else {
        return Ok(None);
    };
    let entry = conn.prepare_cached(
        "SELECT c.features FROM analysis_cache c JOIN files f ON c.file_id=f.file_id AND c.sha256=f.sha256
         WHERE c.file_id=? AND model_id=? AND preprocessing_rev=?")?
        .query_row(params![file,profile.model_id,profile.preprocessing_rev],|r|Ok(Visual::cached(r.get_ref(0)?))).optional()?.flatten();
    Ok(Some(Scene::new(
        Clock::new(&asset.capture_time, source.as_deref(), offset),
        &origin,
        &batch,
        ordinal,
        entry,
    )))
}

impl Scene {
    fn new(
        clock: Clock,
        origin: &str,
        batch: &str,
        ordinal: i64,
        entry: Option<Option<Visual>>,
    ) -> Self {
        let cached = entry.is_some();
        let mut visual = entry.flatten();
        let device = visual
            .as_mut()
            .and_then(|v| v.device.take())
            .unwrap_or_else(|| origin.to_owned());
        Self {
            device,
            batch: batch.to_owned(),
            ordinal,
            timestamp: clock.timestamp,
            fallback: clock.fallback,
            visual,
            cached,
        }
    }

    fn similar(&self, other: &Self) -> bool {
        if self.device != other.device || self.fallback != other.fallback {
            return false;
        }
        if self.fallback && (self.batch != other.batch || self.ordinal.abs_diff(other.ordinal) > 12)
        {
            return false;
        }
        if let (Some(a), Some(b)) = (self.timestamp, other.timestamp) {
            if a.abs_diff(b) > 12 {
                return false;
            }
        }
        self.visual
            .as_ref()
            .zip(other.visual.as_ref())
            .is_some_and(|(a, b)| a.near(b, self.fallback))
    }
    fn sort_key(&self) -> (&str, bool, &str, Option<i64>, i64) {
        (
            &self.device,
            self.fallback,
            if self.fallback { &self.batch } else { "" },
            self.timestamp,
            self.ordinal,
        )
    }

    // In sort_key order, a different device, time quality or fallback batch
    // is a permanent boundary. Don't prune fallback scenes by time. A missing
    // timestamp can still match a valid one if their source paths are close.
    fn expired_before(&self, current: &Self) -> bool {
        self.device != current.device
            || self.fallback != current.fallback
            || if self.fallback {
                self.batch != current.batch
            } else {
                self.timestamp
                    .zip(current.timestamp)
                    .is_some_and(|(a, b)| a.abs_diff(b) > 12)
            }
    }
}

pub(super) struct Row {
    pub card: Suggestion,
    pub scene: Option<Scene>,
}

impl Row {
    pub(super) fn new(
        conn: &Connection,
        asset: Asset,
        profile: &Profile,
        weights: Option<[f64; 3]>,
    ) -> Result<Self> {
        let scene = scene(conn, &asset, profile)?;
        Ok(Self::from_scene(asset, scene, weights))
    }

    fn from_scene(asset: Asset, mut scene: Option<Scene>, weights: Option<[f64; 3]>) -> Self {
        let cached = scene.as_ref().is_some_and(|s| s.cached);
        let visual = scene.as_mut().and_then(|s| s.visual.as_mut());
        let score = visual
            .as_ref()
            .and_then(|v| v.factors)
            .map(|input| ranking::score(input, weights));
        let reason = match visual {
            Some(v) if weights.is_some() && score.is_some() => format!("个人偏好 · {}", v.reason),
            Some(v) => std::mem::take(&mut v.reason),
            None if asset.state != "complete" => "分组待核对或缺件".into(),
            None if primary(&asset).is_none() => "没有可分析的静态主图".into(),
            None if cached => "解码失败，暂不评分".into(),
            None => "尚未分析".into(),
        };
        Self {
            card: Suggestion {
                asset,
                cached,
                score,
                reason,
            },
            scene,
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct Group {
    key: Option<String>,
    pub pin: Option<String>,
    pub indices: Vec<usize>,
}
impl Group {
    fn automatic(i: usize) -> Self {
        Self {
            indices: vec![i],
            ..Self::default()
        }
    }
    pub fn identity(&self, rows: &[Row]) -> Result<String> {
        if let Some(key) = &self.key {
            return Ok(key.clone());
        }
        let mut versions = self
            .indices
            .iter()
            .map(|&i| (&rows[i].card.asset.asset_id, rows[i].card.asset.asset_rev))
            .collect::<Vec<_>>();
        versions.sort_unstable();
        Ok(digest(&serde_json::to_vec(&versions)?))
    }
    pub fn assemble(self, rows: &[Row]) -> Result<SimilarityGroup> {
        let manual = self.key.is_some();
        let key = self.identity(rows)?;
        let id = |i: usize| &rows[i].card.asset.asset_id;
        let mut indices = self.indices;
        let anchor = indices[0];
        indices.sort_by(|&a, &b| {
            let x = &rows[a].card;
            let y = &rows[b].card;
            // Deterministic tie-break independent of the incoming sort direction.
            y.score
                .partial_cmp(&x.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| x.asset.capture_time.cmp(&y.asset.capture_time))
                .then_with(|| id(a).cmp(id(b)))
        });
        let representative = if manual {
            self.pin
                .filter(|p| indices.iter().any(|&i| id(i) == p))
                .unwrap_or_else(|| id(indices[0]).clone())
        } else {
            // The ranking winner is representative only if every member would
            // have passed the same test against it as against the original anchor.
            let winner = indices
                .iter()
                .copied()
                .find(|&i| i == anchor || indices.iter().all(|&j| i == j || similar(rows, i, j)))
                .unwrap_or(anchor);
            id(winner).clone()
        };
        let members = indices.into_iter().map(|i| rows[i].card.clone()).collect();
        Ok(SimilarityGroup {
            group_id: key,
            manual,
            representative,
            members,
        })
    }
}

fn similar(rows: &[Row], a: usize, b: usize) -> bool {
    rows[a]
        .scene
        .as_ref()
        .zip(rows[b].scene.as_ref())
        .is_some_and(|(a, b)| a.similar(b))
}

// Filesystem enumeration order varies by volume and OS. Use rowid only as a
// lookup key, never as evidence for adjacency or a tie-break in a burst.
// Rank the *entire* batch so filtering out intervening frames cannot invent
// neighbors. The unique (batch_id, source_relpath) index gives a stable walk.
fn rank_paths(conn: &Connection, rows: &mut [Row]) -> Result<()> {
    let mut positions = HashMap::new();
    let mut batches = HashSet::new();
    let mut query =
        conn.prepare("SELECT rowid FROM import_items WHERE batch_id=? ORDER BY source_relpath")?;
    for row in rows.iter().filter(|r| r.card.score.is_some()) {
        let Some(scene) = &row.scene else { continue };
        if batches.insert(scene.batch.as_str()) {
            let items = query.query_map([&scene.batch], |r| r.get::<_, i64>(0))?;
            for (rank, rowid) in items.enumerate() {
                positions.insert(rowid?, rank as i64);
            }
        }
    }
    for row in rows.iter_mut().filter(|r| r.card.score.is_some()) {
        if let Some(scene) = &mut row.scene {
            scene.ordinal = *positions.get(&scene.ordinal).context("缺少接收记录")?;
        }
    }
    Ok(())
}

type Registrations = HashMap<usize, (String, Option<String>)>;

fn groups(rows: &[Row], registered: Registrations) -> Vec<Group> {
    let keys = rows
        .iter()
        .map(|r| {
            (
                r.card.asset.asset_id.as_str(),
                r.scene.as_ref().filter(|_| r.card.score.is_some()),
            )
        })
        .collect::<Vec<_>>();
    partition(&keys, registered)
}

// The full projection and the lightweight first page share one partitioner.
// A missing or unscored scene can only join a manually registered group.
fn partition(rows: &[(&str, Option<&Scene>)], mut registered: Registrations) -> Vec<Group> {
    let mut result = Vec::<Group>::new();
    let mut manual: HashMap<String, usize> = HashMap::new();
    let mut candidates = Vec::new();
    for (i, &(_, scene)) in rows.iter().enumerate() {
        if let Some((key, pin)) = registered.remove(&i) {
            let index = manual.entry(key.clone()).or_insert_with(|| {
                result.push(Group {
                    key: Some(key),
                    pin,
                    indices: vec![],
                });
                result.len() - 1
            });
            result[*index].indices.push(i);
        } else if let Some(scene) = scene {
            candidates.push((i, scene));
        } else {
            result.push(Group::automatic(i));
        }
    }
    candidates.sort_by(|(a, x), (b, y)| {
        x.sort_key()
            .cmp(&y.sort_key())
            .then_with(|| rows[*a].0.cmp(rows[*b].0))
    });
    let mut recent = VecDeque::<usize>::new();
    for (i, scene) in candidates {
        while let Some(&g) = recent.front() {
            let first = rows[result[g].indices[0]].1.unwrap();
            if !first.expired_before(scene) {
                break;
            }
            recent.pop_front();
        }
        let found = recent.iter().rev().find(|&&g| {
            let indices = &result[g].indices;
            indices.len() < 32
                && rows[indices[0]].1.unwrap().similar(scene)
                && (indices.len() == 1 || rows[*indices.last().unwrap()].1.unwrap().similar(scene))
        });
        if let Some(&g) = found {
            result[g].indices.push(i);
        } else {
            recent.push_back(result.len());
            result.push(Group::automatic(i));
            if recent.len() > 64 {
                recent.pop_front();
            }
        }
    }
    result.sort_by_key(|g| *g.indices.iter().min().unwrap());
    result
}

pub(super) struct Membership {
    pub groups: Vec<Group>,
    pub members: Vec<(String, Option<i64>)>,
    pub analyzed: usize,
}

/// Load identity, chronological position and the primary file only. Details
/// for the requested groups are read on the very same SQLite snapshot.
pub(super) fn membership(
    db: &Connection,
    q: &Query,
    profile: &Profile,
) -> Result<Option<Membership>> {
    let Some(keys) = crate::decisions::grouping_keys(db, q)? else {
        return Ok(None);
    };
    if !bulk::worth_scan(db, keys.len())? {
        return Ok(None);
    }
    let sources = keys
        .iter()
        .map(|a| bulk::Source {
            id: &a.asset_id,
            revision: a.asset_rev,
            capture_time: &a.capture_time,
            file: a.primary.as_deref(),
        })
        .collect::<Vec<_>>();
    let Some((scenes, registered)) = bulk::load_scenes(db, &sources, profile, true)? else {
        return Ok(None);
    };
    drop(sources);
    let rows = keys
        .iter()
        .zip(&scenes)
        .map(|(key, scene)| {
            let scored = scene
                .as_ref()
                .filter(|s| s.visual.as_ref().is_some_and(|v| v.factors.is_some()));
            (key.asset_id.as_str(), scored)
        })
        .collect::<Vec<_>>();
    let analyzed = rows.iter().filter(|(_, scene)| scene.is_some()).count();
    let groups = partition(&rows, registered);
    drop(rows);
    let members = keys
        .into_iter()
        .zip(scenes)
        .map(|(a, s)| (a.asset_id, s.map(|v| v.ordinal)))
        .collect();
    Ok(Some(Membership {
        groups,
        members,
        analyzed,
    }))
}

fn indexed(
    conn: &Connection,
    assets: Vec<Asset>,
    profile: &Profile,
    weights: Option<[f64; 3]>,
    use_manual: bool,
) -> Result<(Vec<Row>, Registrations)> {
    let mut rows = Vec::with_capacity(assets.len());
    let mut registered = Registrations::new();
    let mut stmt=conn.prepare(
        "SELECT m.group_id,g.representative FROM analysis_members m JOIN analysis_groups g USING(group_id)
         WHERE asset_id=? AND asset_rev=?")?;
    for asset in assets {
        if use_manual {
            if let Some(prior) = stmt
                .query_row(params![asset.asset_id, asset.asset_rev], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .optional()?
            {
                registered.insert(rows.len(), prior);
            }
        }
        rows.push(Row::new(conn, asset, profile, weights)?);
    }
    rank_paths(conn, &mut rows)?;
    Ok((rows, registered))
}

/// Group once using the existing rules. An independent trial must not consume
/// human merges or pins, even if the reviewer edited these before labelling.
pub(super) fn group_rows(
    conn: &Connection,
    assets: Vec<Asset>,
    profile: &Profile,
    weights: Option<[f64; 3]>,
    use_manual: bool,
) -> Result<(Vec<Row>, Vec<Group>)> {
    let (rows, registered) = if bulk::worth_scan(conn, assets.len())? {
        bulk::load(conn, assets, profile, weights, use_manual)?
    } else {
        indexed(conn, assets, profile, weights, use_manual)?
    };
    let groups = groups(&rows, registered);
    Ok((rows, groups))
}

impl Catalog {
    /// Apply the global filter before grouping; pagination counts groups, never
    /// splitting one across pages. This leaves the standard gallery untouched.
    pub fn suggestions(&self, query: &Query, profile: &Profile) -> Result<Suggestions> {
        self.check_roots()?;
        profile.validate()?;
        ensure!((1..=256).contains(&query.limit), "页长应为 1–256");
        let tx = self.conn.unchecked_transaction()?;
        let (mut evaluation, weights) = ranking::model(&tx, profile)?;
        let (mut rows, groups) = group_rows(&tx, self.matching(query)?, profile, weights, true)?;
        evaluation.personal_active |= preference::apply_active(&tx, profile, &mut rows, &groups)?;
        let analyzed = rows.iter().filter(|r| r.card.score.is_some()).count();
        let total = groups.len();
        let groups = groups
            .into_iter()
            .skip(query.offset)
            .take(query.limit)
            .map(|g| g.assemble(&rows))
            .collect::<Result<_>>()?;
        let result = Suggestions {
            seq: seq(&tx)?,
            total,
            analyzed,
            unavailable: rows.len() - analyzed,
            paused: settings(&tx)?.0,
            groups,
            evaluation,
        };
        trials::reveal(
            &tx,
            result
                .groups
                .iter()
                .flat_map(|g| g.members.iter().map(|m| &m.asset)),
        )?;
        tx.commit()?;
        Ok(result)
    }
}
