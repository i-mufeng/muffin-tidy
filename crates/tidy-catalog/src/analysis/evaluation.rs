//! Offline comparison of two independently frozen partitions. Member IDs are
//! *content classes* (primary still and motion set), resolved by the caller.
//! Never pass human edits of the candidates as the algorithmic prediction.
use super::*;
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ReferenceGroup {
    pub event_id: String,
    pub group_id: String,
    pub members: Vec<String>,
    /// None means no qualified item unless the reviewer skipped this group.
    pub first: Option<String>,
    pub acceptable: Vec<String>,
    pub required: Vec<String>,
    pub skip: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Prediction {
    pub group_id: String,
    pub members: Vec<String>,
    pub candidates: Vec<String>,
    /// Actual result, including the local winner after any fallback.
    pub winner: Option<String>,
    pub cloud_winner: Option<String>,
    pub fallback: bool,
    #[serde(default)]
    pub unscored: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Rate {
    pub hits: usize,
    pub total: usize,
    pub event_count: usize,
    pub event_mean: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct GroupDetail {
    /// One-based position in the frozen reference list.
    pub reference: usize,
    /// One-based rank by stable algorithm group ID. No asset or event IDs
    /// are included in this explanation, even for skipped references.
    pub algorithm: Option<usize>,
    pub size: usize,
    pub overlap: usize,
    pub algorithm_size: usize,
    pub split: bool,
    pub merged: bool,
    /// Inclusion of the first choice in the original shortlist.
    pub hit: Option<bool>,
    // P12 diagnostics are omitted on older v1 frozen reports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub none_shortlisted: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub all_required_missed: Option<bool>,
    pub required_missed: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Metrics {
    #[serde(default)]
    pub details: Vec<GroupDetail>,
    pub groups: usize,
    pub events: usize,
    pub skipped: usize,
    pub no_qualified: usize,
    /// No end-to-end answer for a group with an explicit first choice.
    pub unavailable: usize,
    /// Reference groups touching multiple predictions.
    pub split: usize,
    /// Predictions touching multiple reference groups.
    pub merged: usize,
    /// Reference groups with no prediction at all.
    pub missing: usize,
    pub missing_members: usize,
    pub unscored: usize,
    pub required: usize,
    pub required_missed: usize,
    pub all_required_missed: usize,
    pub over_limit: usize,
    pub unavoidable_required_misses: usize,
    pub fallbacks: usize,
    pub false_pushes: usize,
    pub hit_at_four: Rate,
    pub compressed_hit_at_four: Rate,
    /// Local-only batches use a valid local result. A batch with any simulated
    /// review or fallback requires an actual review result for this metric.
    pub conditional_top1: Rate,
    pub end_to_end_top1: Rate,
    pub acceptable_top1: Rate,
    pub required_miss_rate: Rate,
    pub false_push_rate: Rate,
    pub unavailable_rate: Rate,
    pub fallback_rate: Rate,
}

/// Sum within each event first. Empty denominators are unknown, never zero.
#[derive(Default)]
struct Counts<'a>(BTreeMap<&'a str, (usize, usize)>);

impl<'a> Counts<'a> {
    fn add(&mut self, event: &'a str, hit: bool) {
        let (hits, total) = self.0.entry(event).or_default();
        *hits += usize::from(hit);
        *total += 1;
    }

    fn finish(self) -> Rate {
        let event_count = self.0.len();
        let mut rate = Rate {
            event_count,
            ..Rate::default()
        };
        let mut sum = 0.;
        for (hits, total) in self.0.into_values() {
            rate.hits += hits;
            rate.total += total;
            sum += hits as f64 / total as f64;
        }
        rate.event_mean = (event_count != 0).then(|| sum / event_count as f64);
        rate
    }
}

fn unique(ids: &[String]) -> bool {
    let mut seen = HashSet::new();
    ids.iter()
        .all(|id| !id.trim().is_empty() && seen.insert(id))
}

fn validate(reference: &ReferenceGroup) -> Result<()> {
    let valid_set =
        |ids: &[String]| unique(ids) && ids.iter().all(|id| reference.members.contains(id));
    ensure!(
        !reference.event_id.trim().is_empty()
            && !reference.group_id.trim().is_empty()
            && !reference.members.is_empty()
            && valid_set(&reference.acceptable)
            && valid_set(&reference.required),
        "真实组或人工选择无效"
    );
    if let Some(first) = &reference.first {
        ensure!(
            !reference.skip && reference.acceptable.contains(first),
            "首选应为可接受项"
        );
    } else {
        ensure!(
            reference.acceptable.is_empty() && reference.required.is_empty(),
            "跳过或无合格项不得含选择"
        );
    }
    Ok(())
}

fn validate_prediction(p: &Prediction) -> Result<()> {
    ensure!(
        !p.group_id.trim().is_empty()
            && !p.members.is_empty()
            && p.unscored <= p.members.len()
            && p.candidates.len() <= 4
            && unique(&p.candidates)
            && p.candidates.iter().all(|id| p.members.contains(id))
            && [&p.winner, &p.cloud_winner]
                .into_iter()
                .flatten()
                .all(|id| p.candidates.contains(id))
            && (!p.fallback || p.cloud_winner.is_none()),
        "算法组、候选或复评结果无效"
    );
    Ok(())
}

/// Match the group with the largest original membership overlap, then smallest
/// stable algorithm group ID. Never combine split lists or choose with a label.
/// Missing groups, undecodable frames, and abstentions stay in the denominator.
pub fn evaluate(references: &[ReferenceGroup], predictions: &[Prediction]) -> Result<Metrics> {
    let mut report = Metrics {
        groups: references.len(),
        ..Metrics::default()
    };
    let mut owners = HashMap::new();
    let mut predictions = predictions.iter().collect::<Vec<_>>();
    predictions.sort_unstable_by_key(|p| &p.group_id);
    for (index, p) in predictions.iter().enumerate() {
        validate_prediction(p)?;
        ensure!(
            index == 0 || predictions[index - 1].group_id != p.group_id,
            "算法组重复"
        );
        for id in &p.members {
            ensure!(
                !id.trim().is_empty() && owners.insert(id, index).is_none(),
                "算法成员为空或重复"
            );
        }
        report.unscored += p.unscored;
    }
    let mut seen = HashSet::new();
    let mut groups = HashSet::new();
    let mut events = HashSet::new();
    let mut uses = vec![0usize; predictions.len()];
    let mut hit = Counts::default();
    let mut compressed = Counts::default();
    let mut conditional = Counts::default();
    let mut actual = Counts::default();
    let mut acceptable = Counts::default();
    let mut missed = Counts::default();
    let mut pushes = Counts::default();
    let mut unavailable = Counts::default();
    let mut fallback = Counts::default();
    let local_only = predictions
        .iter()
        .all(|p| p.cloud_winner.is_none() && !p.fallback);
    for (index, r) in references.iter().enumerate() {
        validate(r)?;
        ensure!(groups.insert(&r.group_id), "真实组重复");
        let event = r.event_id.as_str();
        events.insert(event);
        let mut overlap = HashMap::<usize, usize>::new();
        for id in &r.members {
            ensure!(
                !id.trim().is_empty() && seen.insert(id),
                "真实组成员为空或重复"
            );
            if let Some(&index) = owners.get(id) {
                *overlap.entry(index).or_default() += 1;
            } else {
                report.missing_members += 1;
            }
        }
        for &index in overlap.keys() {
            uses[index] += 1;
        }
        let split = overlap.len() > 1;
        report.split += usize::from(split);
        let matched = overlap
            .into_iter()
            .max_by(|(a, x), (b, y)| x.cmp(y).then_with(|| b.cmp(a)));
        let prediction = matched.map(|(i, _)| predictions[i]);
        report.missing += usize::from(matched.is_none());
        let selected = |id: &String| prediction.is_some_and(|p| p.candidates.contains(id));
        let shortlisted = r.first.as_ref().map(selected);
        report.details.push(GroupDetail {
            reference: index + 1,
            algorithm: matched.map(|(i, _)| i + 1),
            size: r.members.len(),
            overlap: matched.map_or(0, |(_, n)| n),
            algorithm_size: prediction.map_or(0, |p| p.members.len()),
            split,
            merged: false, // Filled after counting overlaps with every reference.
            hit: shortlisted,
            none_shortlisted: None,
            all_required_missed: None,
            required_missed: r.required.iter().filter(|id| !selected(id)).count(),
        });
        if r.skip {
            report.skipped += 1;
            continue;
        }
        let winner = prediction.and_then(|p| p.winner.as_ref());
        let (Some(first), Some(shortlisted)) = (r.first.as_ref(), shortlisted) else {
            report.no_qualified += 1;
            pushes.add(event, winner.is_some());
            continue;
        };
        hit.add(event, shortlisted);
        if r.members.len() > 4 {
            compressed.add(event, shortlisted);
        }
        let answer = if local_only {
            winner
        } else {
            prediction.and_then(|p| p.cloud_winner.as_ref())
        };
        if let Some(answer) = answer.filter(|_| shortlisted) {
            conditional.add(event, answer == first);
        }
        actual.add(event, winner == Some(first));
        acceptable.add(event, winner.is_some_and(|id| r.acceptable.contains(id)));
        unavailable.add(event, winner.is_none());
        fallback.add(event, prediction.is_some_and(|p| p.fallback));
        if !r.required.is_empty() {
            let mut all_missed = true;
            for id in &r.required {
                let absent = !selected(id);
                missed.add(event, absent);
                all_missed &= absent;
            }
            report.all_required_missed += usize::from(all_missed);
            report.over_limit += usize::from(r.required.len() > 4);
            report.unavoidable_required_misses += r.required.len().saturating_sub(4);
        }
    }
    ensure!(
        owners.keys().all(|id| seen.contains(id)),
        "算法组包含真实组之外的成员"
    );
    for row in &mut report.details {
        row.merged = row.algorithm.is_some_and(|n| uses[n - 1] > 1);
    }
    report.events = events.len();
    report.merged = uses.iter().filter(|&&n| n > 1).count();
    report.hit_at_four = hit.finish();
    report.compressed_hit_at_four = compressed.finish();
    report.conditional_top1 = conditional.finish();
    report.end_to_end_top1 = actual.finish();
    report.acceptable_top1 = acceptable.finish();
    report.required_miss_rate = missed.finish();
    report.false_push_rate = pushes.finish();
    report.unavailable_rate = unavailable.finish();
    report.fallback_rate = fallback.finish();
    report.unavailable = report.unavailable_rate.hits;
    report.false_pushes = report.false_push_rate.hits;
    report.required = report.required_miss_rate.total;
    report.required_missed = report.required_miss_rate.hits;
    report.fallbacks = report.fallback_rate.hits;
    Ok(report)
}
