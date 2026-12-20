//! Optional, local semantic descriptors. No vectors are written to the
//! library. A single descriptor contract must cover the whole scored group.
use super::*;
use evaluation::Metrics;
use shortlist::{CandidateGroup, include};

pub const DIMENSIONS: usize = 384;
/// The old Frame/Profile path rejects all control characters. References can
/// safely use the existing disposable v4 cache without a migration, and can
/// never be interpreted as Visual records by an older application.
const REFERENCE: &str = "\u{1f}semantic-ref-v1";
const LIMIT: usize = 4;

/// Key by interned static file_id in the calling catalog, never by path or
/// by the position returned from the worker.
pub type Features = HashMap<String, Embedding>;

/// Only construct from validated final-layer FP32 CLS output. The caller
/// hashes encoder, preprocess, precision, runtime and actual execution provider
/// into one versioned contract. Per-file inputs are part of the cache key.
#[derive(Clone)]
pub struct Embedding {
    contract: String,
    values: Box<[f32; DIMENSIONS]>,
}

fn valid_digest(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit())
}

impl Embedding {
    pub fn new(contract: &str, values: &[f32]) -> Result<Self> {
        ensure!(valid_digest(contract), "语义特征契约摘要无效");
        let vector: &[f32; DIMENSIONS] = values.try_into().context("需要 384 维语义向量")?;
        let squared_norm = vector.iter().map(|x| f64::from(*x).powi(2)).sum::<f64>();
        ensure!(
            (squared_norm - 1.).abs() <= 1e-4,
            "语义向量必须有限且已归一化"
        );
        Ok(Self {
            contract: contract.to_ascii_lowercase(),
            values: Box::new(*vector),
        })
    }
    pub fn contract(&self) -> &str {
        &self.contract
    }
    pub fn values(&self) -> &[f32; DIMENSIONS] {
        &self.values
    }

    fn distance(&self, other: &Self) -> f64 {
        let dot: f64 = self
            .values
            .iter()
            .zip(other.values.iter())
            .map(|(a, b)| f64::from(*a) * f64::from(*b))
            .sum();
        (1. - dot.clamp(-1., 1.)) * 0.5
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Strategy {
    QualityPool,
    /// Dev ablation only. The last free slot probes the full scored group.
    ExploreLast,
}

/// Only reconsider the filler slots of a freshly projected group, including
/// after vision_swap. Returns false without modifying anything for small groups,
/// missing evidence, mixed providers or a full set of explicit priorities.
pub fn diversify(group: &mut CandidateGroup, features: &Features, strategy: Strategy) -> bool {
    let Some(indices) = diverse_indices(group, features, strategy) else {
        return false;
    };
    let mut picks = std::mem::take(&mut group.candidates);
    picks.truncate(group.priority);
    for m in &mut group.members {
        if !picks.contains(&m.asset.asset_id) {
            m.selection = None;
        }
    }
    for index in indices {
        let label = if strategy == Strategy::ExploreLast && picks.len() == LIMIT - 1 {
            "全池差异探索"
        } else {
            "语义多样性补位"
        };
        include(&mut group.members, &mut picks, index, label);
    }
    group.candidates = picks;
    true
}

pub(super) fn still_id(m: &shortlist::CandidateMember) -> Option<&str> {
    m.asset
        .members
        .iter()
        .find(|m| matches!(m.role.as_str(), "photo" | "still" | "embedded"))
        .map(|m| m.file_id.as_str())
}

pub(super) fn compressed(group: &CandidateGroup) -> bool {
    group
        .members
        .iter()
        .filter(|m| m.excluded.is_none() && m.score.is_some())
        .take(LIMIT + 1)
        .count()
        > LIMIT
}

fn diverse_indices(
    group: &CandidateGroup,
    features: &Features,
    strategy: Strategy,
) -> Option<Vec<usize>> {
    if !compressed(group)
        || !(1..LIMIT).contains(&group.priority)
        || group.candidates.len() != LIMIT
    {
        return None;
    }
    let seeds = &group.candidates[..group.priority];
    let mut chosen = Vec::with_capacity(LIMIT);
    let mut vectors = HashMap::new();
    let mut ranked = Vec::new();
    let mut contract = None;
    // P8 members are already sorted by fixed-precision local score, time and
    // asset_id. Keeping that order for ties avoids any dependency on hash order.
    for (i, m) in group.members.iter().enumerate() {
        if m.excluded.is_some() {
            continue;
        }
        let selected = seeds.contains(&m.asset.asset_id);
        if let Some(score) = m.score {
            if !(0.0..=100.0).contains(&score) || !(0.0..=100.0).contains(&m.technical_score?) {
                return None;
            }
            ranked.push((i, score / 100.));
        } else if !selected {
            continue;
        }
        let vector = features.get(still_id(m)?)?;
        if *contract.get_or_insert(vector.contract()) != vector.contract() {
            return None;
        }
        vectors.insert(i, vector);
        if selected {
            chosen.push(i);
        }
    }
    if chosen.len() != group.priority {
        return None;
    }
    let pool = ranked.len().div_ceil(2).max(LIMIT);
    // A learned score may reverse the technical ordering. Restrict by
    // technical quality first, then optimize the local score and diversity.
    // Partition in linear time. The tie-break makes the cutoff unambiguous.
    let mut technical = ranked.iter().map(|&(i, _)| i).collect::<Vec<_>>();
    technical.select_nth_unstable_by(pool, |&i, &j| {
        let (a, b) = (&group.members[i], &group.members[j]);
        b.technical_score
            .partial_cmp(&a.technical_score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.asset.capture_time.cmp(&b.asset.capture_time))
            .then_with(|| a.asset.asset_id.cmp(&b.asset.asset_id))
    });
    let eligible = technical[..pool].iter().copied().collect::<HashSet<_>>();
    while chosen.len() < LIMIT {
        let explore = strategy == Strategy::ExploreLast && chosen.len() == LIMIT - 1;
        let mut best = None;
        for &(i, local) in &ranked {
            if chosen.contains(&i) || (!explore && !eligible.contains(&i)) {
                continue;
            }
            let distance = chosen
                .iter()
                .map(|j| vectors[&i].distance(vectors[j]))
                .fold(1., f64::min);
            let score = if explore {
                distance
            } else {
                0.7 * local + 0.3 * distance
            };
            if best.is_none_or(|(_, s)| score > s) {
                best = Some((i, score));
            }
        }
        let next = best
            .map(|(i, _)| i)
            .or_else(|| ranked.iter().map(|p| p.0).find(|i| !chosen.contains(i)))?;
        chosen.push(next);
    }
    Some(chosen.split_off(group.priority))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Comparison {
    pub protocol: String,
    pub model_key: Option<String>,
    pub current_active: bool,
    pub contracts: Vec<String>,
    pub semantic_groups: usize,
    pub fallback_groups: usize,
    pub baseline: Metrics,
    pub current: Metrics,
    pub quality_pool: Metrics,
    pub explore_last: Metrics,
}

impl Catalog {
    /// Ephemeral work fence, advanced on pause/resume, model switches and clears.
    pub fn analysis_generation(&self) -> Result<(bool, i64)> {
        self.check_roots()?;
        settings(&self.conn)
    }

    /// Persistent cache partition. Unlike the work fence this survives a pause.
    pub fn vision_clear_generation(&self) -> Result<i64> {
        self.check_roots()?;
        Ok(self.conn.query_row(
            "SELECT clear_generation FROM ai_clear_history WHERE singleton=1",
            [],
            |r| r.get(0),
        )?)
    }

    /// The host checks the original bytes against sha256, stages the payload
    /// outside the catalog, then publishes this reference under its session lock.
    pub fn accept_vision_cache(
        &self,
        file_id: &str,
        sha256: &str,
        key: &str,
        payload_digest: &str,
        fence: i64,
        generation: i64,
    ) -> Result<()> {
        self.check_roots()?;
        ensure!(
            [sha256, key, payload_digest].into_iter().all(valid_digest),
            "缓存摘要无效"
        );
        let written = self.conn.execute(
            "INSERT INTO analysis_cache(file_id,sha256,model_id,preprocessing_rev,features)
             SELECT file_id,sha256,?,?,? FROM files CROSS JOIN analysis_settings s CROSS JOIN ai_clear_history h
             WHERE file_id=? AND sha256=? AND s.singleton=1 AND h.singleton=1 AND s.paused=0 AND s.fence=? AND h.clear_generation=?
             ON CONFLICT(file_id,model_id,preprocessing_rev) DO UPDATE SET
               sha256=excluded.sha256,features=excluded.features",
             params![REFERENCE,key,payload_digest,file_id,sha256,fence,generation])?;
        ensure!(written == 1, "语义任务过期或原件版本已变化");
        Ok(())
    }

    /// Load only when the staged bytes actually match this digest. The host
    /// must also rehash the original, even on a size/mtime cache hit.
    pub fn vision_cache_accepted(
        &self,
        file_id: &str,
        sha256: &str,
        key: &str,
        payload_digest: &str,
        generation: i64,
    ) -> Result<bool> {
        self.check_roots()?;
        if ![sha256, key, payload_digest].into_iter().all(valid_digest) {
            return Ok(false);
        }
        Ok(self.conn.prepare_cached(
           "SELECT 1 FROM analysis_cache c JOIN files f USING(file_id,sha256) CROSS JOIN ai_clear_history h
            WHERE c.file_id=? AND c.sha256=? AND c.model_id=? AND c.preprocessing_rev=? AND c.features=? AND h.singleton=1 AND h.clear_generation=?")?
            .exists(params![file_id,sha256,REFERENCE,key,payload_digest,generation])?)
    }
}
