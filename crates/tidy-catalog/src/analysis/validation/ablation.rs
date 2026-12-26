//! V16 fixed-membership study. One row per neutral reference group. In
//! contrast to the end-to-end trial, neither regrouping nor replacing one
//! of the submitted candidates is allowed in any arm.
use super::*;
use crate::{analysis::fusion, review::evaluation as review};

pub struct Sample {
    pub observation: review::Sample,
    /// IDs in the stable local tie-break order with [0,1] scores, including
    /// None for every unscored candidate. Neither vector may omit a member.
    pub local: Vec<(String, Option<f64>)>,
    pub personal: Vec<(String, Option<f64>)>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Ablation {
    /// L, D and P on all reference groups, including fallbacks and misses.
    pub local: Metrics,
    pub cloud: Metrics,
    pub personal: Metrics,
    pub cloud_vs_local: Interval,
    pub personal_vs_local: Interval,
    /// H and H(P) are limited to k=3,4. Paired comparators are restricted
    /// to those same groups, including missing scores and failed requests.
    pub fused: Metrics,
    pub personal_fused: Metrics,
    pub fused_vs_local: Interval,
    pub fused_vs_personal: Interval,
    pub pairs: usize,
    pub pair_disagreements: usize,
    pub unscored: usize,
    pub missing_personal: usize,
    pub requests: usize,
    pub images: usize,
    pub not_submitted: usize,
    pub abstained: usize,
    pub invalid: usize,
    pub swaps_compared: usize,
    pub flips: usize,
}

fn top(items: &[(String, Option<f64>)], ids: &[String]) -> Result<Option<String>> {
    ensure!(
        items.len() == ids.len() && ids.iter().all(|id| items.iter().any(|(x, _)| x == id)),
        "固定候选的打分名单不匹配"
    );
    let mut best = None;
    let mut high = -1.0;
    for (id, value) in items {
        if let Some(value) = *value {
            ensure!((0.0..=1.0).contains(&value), "候选分数无效");
            if value > high {
                high = value;
                best = Some(id.clone());
            }
        }
    }
    Ok(best)
}

fn apply(local: &Prediction, answer: Option<String>) -> Prediction {
    let mut p = local.clone();
    p.fallback = answer.is_none();
    if answer.is_some() {
        p.winner.clone_from(&answer);
        p.cloud_winner = answer;
    }
    p
}

/// Only primary blind permutations contribute to outcomes. The reversed
/// permutation measures position bias. A missing personal feature triggers
/// the local fallback for this entire frozen set, never a zero-vector rank.
pub fn compare(refs: &[ReferenceGroup], rows: Vec<Sample>) -> Result<Ablation> {
    ensure!(refs.len() == rows.len(), "每个真实组必须有且仅有一个观测");
    let mut local = Vec::new();
    let mut cloud = Vec::new();
    let mut personal = Vec::new();
    let mut observations = Vec::new();
    let mut fusion_refs = Vec::new();
    let mut fusion_local = Vec::new();
    let mut fusion_personal = Vec::new();
    let mut hybrids = Vec::new();
    let mut personal_hybrids = Vec::new();
    let (mut pairs, mut pair_disagreements, mut unscored, mut missing_personal) = (0, 0, 0, 0);
    for (r, row) in refs.iter().zip(rows) {
        let p = &row.observation.local;
        ensure!(
            p.group_id == r.group_id
                && p.members.len() == r.members.len()
                && r.members.iter().all(|id| p.members.contains(id)),
            "真实组与对照名单不一致"
        );
        let k = p.candidates.len();
        ensure!(
            k <= 4 && p.winner == top(&row.local, &p.candidates)?,
            "本地首选与冻结分数不符"
        );
        let mut individual = p.clone();
        let winner = top(&row.personal, &p.candidates)?;
        let missing_l = row.local.iter().any(|(_, s)| s.is_none());
        let missing_p = row.personal.iter().any(|(_, s)| s.is_none());
        unscored += usize::from(missing_l);
        missing_personal += usize::from(missing_p);
        individual.fallback = missing_p;
        if !missing_p {
            individual.winner = winner;
        }
        let primary = row.observation.primary.as_ref();
        let advice = |items: &[_]| {
            fusion::compare(
                items,
                primary.map_or(&[], |o| o.mapping.as_slice()),
                primary.and_then(|o| o.result.as_ref()),
            )
        };
        let result = advice(&row.local);
        cloud.push(apply(p, result.cloud));
        if k == 2 {
            pairs += 1;
            pair_disagreements += usize::from(result.disagreement);
        } else if k >= 3 {
            fusion_refs.push(r.clone());
            fusion_local.push(p.clone());
            fusion_personal.push(individual.clone());
            hybrids.push(apply(p, result.fused));
            let h = if missing_l {
                None
            } else {
                advice(&row.personal).fused
            };
            personal_hybrids.push(apply(&individual, h));
        }
        local.push(p.clone());
        personal.push(individual);
        observations.push(row.observation);
    }
    // V12 revalidates every exact label set, evidence, swap and cloud-free
    // baseline. Nothing is returned if even one observation is misaligned.
    let study = review::compare(refs, &observations)?;
    let local = Arm::measure(refs, &local)?;
    let cloud = Arm::measure(refs, &cloud)?;
    ensure!(cloud.metrics == study.reviewed, "复评对照结果不一致");
    let personal = Arm::local(refs, &personal)?;
    let l = Arm::measure(&fusion_refs, &fusion_local)?;
    let p = Arm::measure(&fusion_refs, &fusion_personal)?;
    let h = Arm::measure(&fusion_refs, &hybrids)?;
    let hp = Arm::measure(&fusion_refs, &personal_hybrids)?;
    Ok(Ablation {
        cloud_vs_local: paired(refs, &local, &cloud, false),
        personal_vs_local: paired(refs, &local, &personal, false),
        fused_vs_local: paired(&fusion_refs, &l, &h, false),
        fused_vs_personal: paired(&fusion_refs, &p, &hp, false),
        local: local.metrics,
        cloud: cloud.metrics,
        personal: personal.metrics,
        fused: h.metrics,
        personal_fused: hp.metrics,
        pairs,
        pair_disagreements,
        unscored,
        missing_personal,
        requests: study.requests,
        images: study.images,
        not_submitted: study.not_submitted,
        abstained: study.abstained,
        invalid: study.invalid,
        swaps_compared: study.swaps_compared,
        flips: study.flips,
    })
}
