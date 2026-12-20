//! V12. Compare L and D on precisely the same frozen candidate memberships.
//! Accept offline observations only. There is no catalogue/test-set accessor,
//! transport or implicit permission to repeat an observation here.
use super::Verdict;
use crate::analysis::evaluation::{Metrics, Prediction, ReferenceGroup, evaluate};
use anyhow::{Result, ensure};
use serde::Serialize;
use std::collections::BTreeSet;

pub struct Observation {
    /// Content-class IDs in anonymous A..D order, not human labels.
    pub mapping: Vec<String>,
    /// None denotes a failed/invalid delivered response, never an abstention.
    pub result: Option<Verdict>,
}
pub struct Sample {
    pub local: Prediction,
    /// None means not submitted (including privacy exclusion).
    pub primary: Option<Observation>,
    pub swapped: Option<Observation>,
}

#[derive(Serialize, Debug)]
pub struct Comparison {
    pub local: Metrics,
    pub reviewed: Metrics,
    pub requests: usize,
    pub images: usize,
    pub not_submitted: usize,
    pub abstained: usize,
    pub invalid: usize,
    pub swaps_compared: usize,
    pub flips: usize,
}

fn winner(row: &Observation, items: &[String]) -> Result<Option<String>> {
    let n = items.len();
    ensure!(
        (2..=4).contains(&n)
            && row.mapping.len() == n
            && row.mapping.iter().collect::<BTreeSet<_>>() == items.iter().collect::<BTreeSet<_>>(),
        "复评候选与冻结清单不同"
    );
    if let Some(result) = &row.result {
        result.validate(n)?;
        if let Verdict::Rank { order, .. } = result {
            let index = (order[0].as_bytes()[0] - b'A') as usize;
            return Ok(Some(row.mapping[index].clone()));
        }
    }
    Ok(None)
}
/// The swapped run is a bias probe only. It never replaces the primary answer.
pub fn compare(references: &[ReferenceGroup], rows: &[Sample]) -> Result<Comparison> {
    let local = rows.iter().map(|r| r.local.clone()).collect::<Vec<_>>();
    let base = evaluate(references, &local)?;
    let mut report = Comparison {
        local: base,
        reviewed: Metrics::default(),
        requests: 0,
        images: 0,
        not_submitted: 0,
        abstained: 0,
        invalid: 0,
        swaps_compared: 0,
        flips: 0,
    };
    let mut predictions = local;
    for (p, row) in predictions.iter_mut().zip(rows) {
        ensure!(
            p.cloud_winner.is_none() && !p.fallback,
            "本地基线混入复评结果"
        );
        p.fallback = true;
        let Some(primary) = &row.primary else {
            ensure!(row.swapped.is_none(), "缺少原排列");
            report.not_submitted += 1;
            continue;
        };
        let first = winner(primary, &p.candidates)?;
        if let Some(swap) = &row.swapped {
            ensure!(
                primary.mapping.iter().rev().eq(&swap.mapping),
                "位置对照必须使用同一候选的逆序"
            );
            let other = winner(swap, &p.candidates)?;
            if let (Some(a), Some(b)) = (&first, &other) {
                report.swaps_compared += 1;
                report.flips += usize::from(a != b);
            }
        }
        for observed in [Some(primary), row.swapped.as_ref()].into_iter().flatten() {
            report.requests += 1;
            report.images += observed.mapping.len();
            match observed.result {
                None => report.invalid += 1,
                Some(Verdict::Abstain { .. }) => report.abstained += 1,
                _ => {}
            }
        }
        if first.is_some() {
            p.winner.clone_from(&first);
            p.cloud_winner = first;
            p.fallback = false;
        }
    }
    report.reviewed = evaluate(references, &predictions)?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::{Evidence, Reason, Tag};
    fn rank() -> Verdict {
        Verdict::Rank {
            v: 1,
            order: vec!["B".into(), "A".into()],
            evidence: ["B", "A"]
                .into_iter()
                .map(|x| Evidence {
                    id: x.into(),
                    view: "cover".into(),
                    tags: vec![Tag::Framing],
                })
                .collect(),
        }
    }
    #[test]
    fn synthetic_hundred_groups_keeps_misses_and_counts_position_flips() -> Result<()> {
        let mut refs = vec![];
        let mut rows = vec![];
        for i in 0..100 {
            let a = format!("a{i}");
            let b = format!("b{i}");
            let group_id = format!("g{i}");
            let items = vec![a.clone(), b.clone()];
            refs.push(ReferenceGroup {
                event_id: format!("event{i}"),
                group_id: group_id.clone(),
                acceptable: vec![b.clone()],
                first: Some(b),
                members: items.clone(),
                ..Default::default()
            });
            rows.push(Sample {
                local: Prediction {
                    group_id,
                    members: items.clone(),
                    candidates: items.clone(),
                    winner: Some(a),
                    ..Default::default()
                },
                primary: (i < 90).then(|| Observation {
                    mapping: items.clone(),
                    result: match i {
                        0..=69 => Some(rank()),
                        70..=79 => Some(Verdict::Abstain {
                            v: 1,
                            reason: Reason::TooSimilar,
                        }),
                        _ => None,
                    },
                }),
                swapped: (i < 20).then(|| Observation {
                    mapping: items.into_iter().rev().collect(),
                    result: Some(rank()),
                }),
            });
        }
        let out = compare(&refs, &rows)?;
        assert_eq!(
            (out.requests, out.images, out.not_submitted),
            (110, 220, 10)
        );
        assert_eq!(
            (out.flips, out.swaps_compared, out.abstained, out.invalid),
            (20, 20, 10, 10)
        );
        assert_eq!(out.local.end_to_end_top1.hits, 0);
        assert_eq!(out.reviewed.conditional_top1.total, 70);
        assert_eq!(out.reviewed.end_to_end_top1.total, 100);
        assert_eq!(out.reviewed.end_to_end_top1.hits, 70);
        assert_eq!(out.reviewed.fallbacks, 30);
        assert_eq!(out.local.hit_at_four, out.reviewed.hit_at_four);
        rows[1].swapped.as_mut().unwrap().mapping.reverse();
        assert!(compare(&refs, &rows).is_err());
        rows[1].swapped = None;
        rows[1].primary.as_mut().unwrap().mapping[0] = "alien".into();
        assert!(compare(&refs, &rows).is_err());
        Ok(())
    }
}
