//! Local, event-balanced pairwise preference learning. A training example must
//! come from a sealed explicit comparison. Neither legacy feedback nor a gold
//! group is turned into training pairs.
use super::*;
use semantic::{Embedding, Features};
use std::collections::BTreeMap;

mod solver;
pub use solver::Model;
pub(super) use solver::fit;
#[cfg(test)]
mod tests;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Stats {
    pub events: usize,
    pub pairs: usize,
    pub missing_pairs: usize,
    pub need_events: usize,
    pub need_pairs: usize,
}

impl Stats {
    fn counts(semantic: bool, events: usize, pairs: usize, missing_pairs: usize) -> Self {
        let (min_events, min_pairs): (usize, usize) = if semantic { (100, 500) } else { (30, 100) };
        Self {
            events,
            pairs,
            missing_pairs,
            need_events: min_events.saturating_sub(events),
            need_pairs: min_pairs.saturating_sub(pairs),
        }
    }
}

#[derive(Clone)]
struct Pair {
    event: String,
    delta: Vec<f64>,
}

#[derive(Clone)]
pub(super) struct Dataset {
    pub stats: Stats,
    /// Only trials contributing scored examples are dependencies. Additional
    /// independent trials should not implicitly retire a model.
    pub dependencies: BTreeMap<String, i64>,
    pub digest: String,
    contract: Option<String>,
    pairs: Vec<Pair>,
}

/// Remove only the semantic dimensions. Preserve the exact event, pair and
/// developer masks so the control measures the value of the extra features.
pub(super) fn control(
    data: &Dataset,
    dev: &[DevGroup],
    cancelled: &impl Fn() -> bool,
) -> Result<Option<Model>> {
    if data.contract.is_none() {
        return Ok(None);
    }
    let mut data = data.clone();
    data.contract = None;
    data.digest = digest(&serde_json::to_vec(&(
        "technical-control-v1",
        &data.digest,
    ))?);
    for pair in &mut data.pairs {
        pair.delta.truncate(3);
    }
    let mut dev = dev.to_vec();
    for member in dev.iter_mut().flat_map(|g| g.members.iter_mut().flatten()) {
        member.contract = None;
        member.values.truncate(3);
    }
    Ok(Some(fit(&data, &dev, cancelled)?))
}

/// A missing descriptor is different from a vector of zeros.
#[derive(Clone, Serialize)]
pub struct Input {
    contract: Option<String>,
    values: Vec<f64>,
}

impl Input {
    pub fn new(factors: [f64; 3], embedding: Option<&Embedding>) -> Option<Self> {
        if !factors.iter().all(|x| (0.0..=1.0).contains(x)) {
            return None;
        }
        let mut values = factors.to_vec();
        let contract = embedding.map(|e| {
            values.extend(e.values().iter().map(|&x| f64::from(x)));
            e.contract().to_owned()
        });
        Some(Self { contract, values })
    }
}

#[derive(Clone, Serialize)]
pub struct DevGroup {
    pub event: String,
    pub winner: usize,
    pub members: Vec<Option<Input>>,
}

#[derive(Serialize)]
struct Example {
    trial: String,
    seal: i64,
    membership: String,
    event: String,
    group: String,
    choice_seq: i64,
    first: Revision,
    second: Revision,
    chose_first: bool,
}

fn examples(conn: &Connection, graph: &trials::Events) -> Result<Vec<Example>> {
    let mut trials = conn.prepare(
        "SELECT trial_id,change_seq,membership_digest FROM ai_trials
         WHERE state='sealed' AND split='train' ORDER BY trial_id",
    )?;
    let mut rows = trials.query([])?;
    let mut choice = conn.prepare(
        "SELECT winner,change_seq FROM ai_choices
         WHERE trial_id=? AND group_id=? AND first_id=? AND first_rev=?
               AND second_id=? AND second_rev=? AND winner IS NOT NULL",
    )?;
    let mut result = vec![];
    while let Some(row) = rows.next()? {
        let key: String = row.get(0)?;
        let seal: i64 = row.get(1)?;
        let t = trials::read_membership(conn, &key, graph, false)?;
        if t.state != "sealed" || t.motion {
            continue;
        }
        for group in t.groups {
            let [a, b] = &group.members[..] else {
                bail!("训练组需要恰好两个不同版本");
            };
            ensure!(
                !group.blocked && a.asset_id != b.asset_id,
                "训练组无法可靠比较"
            );
            let (a, b) = if a.asset_id < b.asset_id {
                (a, b)
            } else {
                (b, a)
            };
            let answer: Option<(String, i64)> = choice
                .query_row(
                    params![
                        key,
                        group.group_id,
                        a.asset_id,
                        a.asset_rev,
                        b.asset_id,
                        b.asset_rev
                    ],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((winner, choice_seq)) = answer else {
                continue;
            };
            ensure!(
                choice_seq <= seal && (winner == a.asset_id || winner == b.asset_id),
                "训练标注已失效"
            );
            result.push(Example {
                trial: key.clone(),
                seal,
                membership: row.get(2)?,
                event: group.event_id,
                group: group.group_id,
                choice_seq,
                first: a.clone(),
                second: b.clone(),
                chose_first: winner == a.asset_id,
            });
        }
    }
    result.sort_by(|a, b| {
        (&a.event, &a.first.asset_id, &a.second.asset_id).cmp(&(
            &b.event,
            &b.first.asset_id,
            &b.second.asset_id,
        ))
    });
    Ok(result)
}

/// Use this same eligibility path for work planning; never request descriptors
/// for skipped pairs, withdrawn trials or held-out labels.
pub(super) fn training_assets(conn: &Connection, graph: &trials::Events) -> Result<Vec<Asset>> {
    let mut assets = BTreeMap::new();
    for pair in examples(conn, graph)? {
        for r in [pair.first, pair.second] {
            if let std::collections::btree_map::Entry::Vacant(slot) = assets.entry(r.asset_id) {
                let asset = current_asset(conn, slot.key())?;
                slot.insert(asset);
            }
        }
    }
    Ok(assets.into_values().collect())
}

fn input(
    conn: &Connection,
    asset: &Asset,
    profile: &Profile,
    features: Option<&Features>,
) -> Result<Option<Input>> {
    let Some(file) = primary(asset) else {
        return Ok(None);
    };
    let embedding = match features {
        Some(map) => match map.get(file) {
            Some(e) => Some(e),
            None => return Ok(None),
        },
        None => None,
    };
    Ok(grouping::scene(conn, asset, profile)?
        .and_then(|s| s.visual)
        .and_then(|v| v.factors)
        .and_then(|x| Input::new(x, embedding)))
}

/// Build the graph before calling this function, including unscored members.
/// The digest binds both sides of every contributing pair, their original
/// versions and order-independent preference, as well as the feature contract.
pub(super) fn collect(
    conn: &Connection,
    graph: &trials::Events,
    profile: &Profile,
    features: Option<&Features>,
) -> Result<Dataset> {
    profile.validate()?;
    let mut contract = None;
    if let Some(map) = features {
        for vector in map.values() {
            ensure!(
                contract.get_or_insert(vector.contract()) == &vector.contract(),
                "不可混用不同版本的语义特征"
            );
        }
    }
    let mut inputs = HashMap::new();
    let mut pairs = vec![];
    let mut dependencies = BTreeMap::new();
    let mut manifest = vec![];
    let mut events = HashSet::new();
    let mut missing = 0;
    for pair in examples(conn, graph)? {
        for r in [&pair.first, &pair.second] {
            if !inputs.contains_key(&r.asset_id) {
                // read_membership pinned asset_rev. A subsequent rating or
                // decision change must not erase a sealed preference.
                let asset = current_asset(conn, &r.asset_id)?;
                let file = primary(&asset).context("训练主图已失效")?.to_owned();
                let x = input(conn, &asset, profile, features)?;
                inputs.insert(r.asset_id.clone(), (file, x));
            }
        }
        let (file_a, a) = &inputs[&pair.first.asset_id];
        let (file_b, b) = &inputs[&pair.second.asset_id];
        ensure!(file_a != file_b, "同一主图不能用于训练比较");
        let (Some(a), Some(b)) = (a, b) else {
            missing += 1;
            continue;
        };
        let (winner, loser) = if pair.chose_first { (a, b) } else { (b, a) };
        manifest.push(digest(&serde_json::to_vec(&(&pair, file_a, a, file_b, b))?));
        dependencies.insert(pair.trial, pair.seal);
        events.insert(pair.event.clone());
        pairs.push(Pair {
            event: pair.event,
            delta: winner
                .values
                .iter()
                .zip(&loser.values)
                .map(|(x, y)| x - y)
                .collect(),
        });
    }
    let stats = Stats::counts(features.is_some(), events.len(), pairs.len(), missing);
    let digest = digest(&serde_json::to_vec(&(
        "vision-pairs-v1",
        profile,
        contract,
        &stats,
        manifest,
    ))?);
    Ok(Dataset {
        stats,
        dependencies,
        digest,
        contract: contract.map(str::to_owned),
        pairs,
    })
}

/// Only development groups with an explicit first choice can tune regularization.
/// This path does not compare the winner to every other member as a training label.
pub(super) fn dev_groups(
    conn: &Connection,
    profile: &Profile,
    features: Option<&Features>,
    refs: &[evaluation::ReferenceGroup],
) -> Result<Vec<DevGroup>> {
    let mut check = conn.prepare(
        "SELECT 1 FROM ai_trial_members m JOIN ai_trials t USING(trial_id)
         WHERE m.group_id=? AND m.event_id=? AND t.split='dev'
           AND t.state IN ('sealed','consumed') LIMIT 1",
    )?;
    let mut result = vec![];
    for group in refs {
        ensure!(
            check.exists(params![group.group_id, group.event_id])?,
            "调参只能使用已封存的开发组"
        );
        let Some(first) = group
            .first
            .as_ref()
            .filter(|_| !group.skip && group.members.len() >= 2)
        else {
            continue;
        };
        let mut assets = group
            .members
            .iter()
            .map(|id| current_asset(conn, id))
            .collect::<Result<Vec<_>>>()?;
        // Score ties use the same chronological/id order as local suggestions,
        // never the choice order or the random position shown during labeling.
        assets.sort_by(|a, b| (&a.capture_time, &a.asset_id).cmp(&(&b.capture_time, &b.asset_id)));
        let winner = assets
            .iter()
            .position(|a| &a.asset_id == first)
            .context("开发组首选已失效")?;
        let members = assets
            .iter()
            .map(|a| input(conn, a, profile, features))
            .collect::<Result<Vec<_>>>()?;
        result.push(DevGroup {
            event: group.event_id.clone(),
            winner,
            members,
        });
    }
    Ok(result)
}
