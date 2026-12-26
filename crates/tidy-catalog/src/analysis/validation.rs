//! V17. Paired end-to-end evaluation on a common, already-frozen reference
//! partition. This module has no access to the catalogue, credentials or any
//! held-out labels other than the explicit inputs. Passing a numerical gate
//! alone never authorizes activation.
use super::evaluation::{Metrics, Prediction, ReferenceGroup, evaluate};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub mod ablation;
pub mod timing;

pub const REPLICATES: usize = 2_000;
pub const MIN_EVENTS: usize = 30;
pub const MIN_GROUPS: usize = 100;
pub const PROTOCOL: &str = "static-v1/event-paired-percentile-2000/seed-1701/hit4-97/top1-5";
const EPS: f64 = 1e-12;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Interval {
    pub events: usize,
    /// Candidate minus comparator, expressed as a fraction, not points.
    pub gain: Option<f64>,
    pub lower: Option<f64>,
    pub upper: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub fixed: Metrics,
    pub current: Metrics,
    pub personal: Metrics,
    /// End-to-end Top-1, relative to the frozen primary and fixed rules.
    pub paired: Interval,
    pub vs_fixed: Interval,
    pub vs_technical: Option<Interval>,
    /// Hit@4 on N_ref > 4 only, in the same comparator order.
    pub coverage: Interval,
    pub coverage_vs_fixed: Interval,
    pub missing_groups: usize,
    pub missing_events: usize,
    pub missing_compressed_groups: usize,
    pub missing_compressed_events: usize,
    pub eligible: bool,
    /// Extra coverage gate for changing the default semantic shortlist.
    pub semantic_shortlist_eligible: bool,
    pub reasons: Vec<String>,
}

// Reproducible SplitMix64 draws. Use integer arithmetic for the index so
// the same experiment replays across platforms and word sizes.
struct Draws(u64);

impl Draws {
    fn index(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^= z >> 31;
        ((u128::from(z) * n as u128) >> 64) as usize
    }
}

fn bounds(mut values: Vec<f64>) -> (f64, f64) {
    debug_assert_eq!(values.len(), REPLICATES);
    values.sort_unstable_by(f64::total_cmp);
    // Nearest-rank 2.5th and 97.5th percentiles (one-based 50 and 1950).
    (
        values[REPLICATES / 40 - 1],
        values[39 * REPLICATES / 40 - 1],
    )
}

struct Arm {
    metrics: Metrics,
    top1: Vec<bool>,
}

impl Arm {
    fn local(refs: &[ReferenceGroup], candidates: &[Prediction]) -> Result<Self> {
        let mut arm = Self::measure(refs, candidates)?;
        let mut sorted = candidates.iter().collect::<Vec<_>>();
        sorted.sort_unstable_by_key(|p| &p.group_id);
        for (r, detail) in refs.iter().zip(&mut arm.metrics.details) {
            let prediction = detail.algorithm.map(|n| sorted[n - 1]);
            detail.none_shortlisted = Some(
                prediction.is_none_or(|p| !p.candidates.iter().any(|id| r.members.contains(id))),
            );
            detail.all_required_missed =
                Some(!r.required.is_empty() && detail.required_missed == r.required.len());
        }
        if candidates.iter().any(|p| p.fallback) {
            // V01 treats a fallback as evidence of a cloud arm and then
            // conditions on cloud_winner. Here a fallback means a missing
            // local feature. Exclude only those answers from the conditional
            // rate, preserving their actual outcomes in every other metric.
            let mut direct = candidates.to_owned();
            for p in &mut direct {
                if p.fallback {
                    p.winner = None;
                    p.fallback = false;
                }
            }
            arm.metrics.conditional_top1 = evaluate(refs, &direct)?.conditional_top1;
        }
        Ok(arm)
    }

    fn measure(refs: &[ReferenceGroup], candidates: &[Prediction]) -> Result<Self> {
        let metrics = evaluate(refs, candidates)?;
        let mut sorted = candidates.iter().collect::<Vec<_>>();
        sorted.sort_unstable_by_key(|p| &p.group_id);
        // Reuse the evaluator's actual overlap/tie-break result. A missing
        // group never turns into a missing observation in the bootstrap.
        let top1 = refs
            .iter()
            .zip(&metrics.details)
            .map(|(r, detail)| {
                let prediction = detail.algorithm.map(|n| sorted[n - 1]);
                let winner = prediction.and_then(|p| p.winner.as_ref());
                r.first.is_some() && winner == r.first.as_ref()
            })
            .collect();
        Ok(Self { metrics, top1 })
    }
}

fn paired(refs: &[ReferenceGroup], base: &Arm, arm: &Arm, compressed: bool) -> Interval {
    let mut events = BTreeMap::new();
    for (i, r) in refs.iter().enumerate() {
        if r.first.is_none() || (compressed && r.members.len() <= 4) {
            continue;
        }
        let hit = |a: &Arm| {
            if compressed {
                a.metrics.details[i].hit == Some(true)
            } else {
                a.top1[i]
            }
        };
        let (delta, total) = events.entry(&r.event_id).or_insert((0_i64, 0_usize));
        *delta += i64::from(hit(arm)) - i64::from(hit(base));
        *total += 1;
    }
    let n = events.len();
    if n == 0 {
        return Interval::default();
    }
    let means = events
        .into_values()
        .map(|(delta, total)| delta as f64 / total as f64)
        .collect::<Vec<_>>();
    let gain = means.iter().sum::<f64>() / n as f64;
    let mut rng = Draws(1701);
    let (lower, upper) = if means.iter().all(|&d| d == means[0]) {
        (means[0], means[0])
    } else {
        bounds(
            (0..REPLICATES)
                .map(|_| (0..n).map(|_| means[rng.index(n)]).sum::<f64>() / n as f64)
                .collect(),
        )
    };
    Interval {
        events: n,
        gain: Some(gain),
        lower: Some(lower),
        upper: Some(upper),
    }
}

fn improved(effect: &Interval, minimum: f64) -> bool {
    effect.gain.is_some_and(|x| x + EPS >= minimum) && effect.lower.is_some_and(|x| x > EPS)
}

/// Each arm independently groups and shortlists. The primary is the current
/// user-selected ranking frozen **before** looking at this partition. The
/// caller also enforces provenance, sample eligibility, and one-time use.
pub fn compare(
    refs: &[ReferenceGroup],
    fixed: &[Prediction],
    current: &[Prediction],
    personal: &[Prediction],
) -> Result<Report> {
    ensure!(
        fixed
            .iter()
            .chain(current)
            .chain(personal)
            .all(|p| p.cloud_winner.is_none()),
        "本地独立测试不能混入云端结果"
    );
    let fixed = Arm::local(refs, fixed)?;
    let current = Arm::local(refs, current)?;
    let personal = Arm::local(refs, personal)?;
    let paired_top1 = paired(refs, &current, &personal, false);
    let vs_fixed = paired(refs, &fixed, &personal, false);
    let coverage = paired(refs, &current, &personal, true);
    let coverage_vs_fixed = paired(refs, &fixed, &personal, true);
    let shortlisted = &personal.metrics.compressed_hit_at_four;
    let ranked = &personal.metrics.end_to_end_top1;
    let missing_groups = MIN_GROUPS.saturating_sub(ranked.total);
    let missing_events = MIN_EVENTS.saturating_sub(ranked.event_count);
    let missing_compressed_groups = MIN_GROUPS.saturating_sub(shortlisted.total);
    let missing_compressed_events = MIN_EVENTS.saturating_sub(shortlisted.event_count);
    let mut reasons = vec![];
    if missing_compressed_groups > 0 || missing_compressed_events > 0 {
        reasons.push("有明确首选的压缩组或独立事件不足".into());
    }
    if shortlisted.event_mean.is_none_or(|x| x + EPS < 0.97) {
        reasons.push("压缩组首选入围率未达到 97%".into());
    }
    if coverage_vs_fixed.gain.is_none_or(|x| x < -EPS) {
        reasons.push("压缩组首选入围率未证实不低于固定规则".into());
    }
    let semantic_shortlist_eligible = reasons.is_empty() && improved(&coverage, 0.01);
    if missing_groups > 0 || missing_events > 0 {
        reasons.push("有明确首选的组或独立事件不足".into());
    }
    if !improved(&paired_top1, 0.05) {
        reasons.push("相对预注册对照的首选提升不足 5 个百分点，或差值区间下界未大于零".into());
    }
    // Compare both the raw count and the event-macro rate. The same truth
    // set gives both arms identical denominators even on complete misses.
    if personal.metrics.required_missed > current.metrics.required_missed
        || personal
            .metrics
            .required_miss_rate
            .event_mean
            .unwrap_or_default()
            > current
                .metrics
                .required_miss_rate
                .event_mean
                .unwrap_or_default()
                + EPS
    {
        reasons.push("必留遗漏较预注册对照恶化".into());
    }
    Ok(Report {
        fixed: fixed.metrics,
        current: current.metrics,
        personal: personal.metrics,
        paired: paired_top1,
        vs_fixed,
        vs_technical: None,
        coverage,
        coverage_vs_fixed,
        missing_groups,
        missing_events,
        missing_compressed_groups,
        missing_compressed_events,
        eligible: reasons.is_empty(),
        semantic_shortlist_eligible,
        reasons,
    })
}

#[cfg(test)]
mod tests;
