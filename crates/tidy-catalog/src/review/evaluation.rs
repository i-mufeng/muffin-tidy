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

fn winner(row: &Observation, items: &[String], mask: u8) -> Result<Option<String>> {
    let n = items.len();
    ensure!(
        (2..=4).contains(&n)
            && row.mapping.len() == n
            && row.mapping.iter().collect::<BTreeSet<_>>() == items.iter().collect::<BTreeSet<_>>(),
        "复评候选与冻结清单不同"
    );
    if let Some(result) = &row.result {
        result.validate_views(&[mask; 4][..n])?;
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
        let first = winner(primary, &p.candidates, 0)?;
        if let Some(swap) = &row.swapped {
            ensure!(
                primary.mapping.iter().rev().eq(&swap.mapping),
                "位置对照必须使用同一候选的逆序"
            );
            let other = winner(swap, &p.candidates, 0)?;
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

/// Paired development observations, never a source of trainable preferences.
/// Timing entries are ordered by the same anonymous labels as both requests.
pub struct MotionSample {
    pub local: Prediction,
    pub cover: Option<Observation>,
    pub motion: Option<Observation>,
    /// (duration, first and second actual presentation time) in 100 ns.
    pub timings: Vec<(i64, [i64; 2])>,
}
#[derive(Serialize, Debug, Default)]
pub struct Arm {
    pub metrics: Metrics,
    pub requests: usize,
    pub images: usize,
    pub reserved_micros: i64,
    pub abstained: usize,
    pub invalid: usize,
    pub not_submitted: usize,
}
#[derive(Serialize, Debug)]
pub struct MotionComparison {
    pub events: usize,
    pub cover: Arm,
    pub motion: Arm,
    pub paired_winners: usize,
    pub changed_winners: usize,
    pub measured_frames: usize,
    pub max_pts_error_100ns: i64,
}

/// Frozen cover and full (two extra frames per member) arms. Missing, invalid
/// or abstained comparisons keep the local fallback in the denominator.
pub fn compare_motion(
    references: &[ReferenceGroup],
    rows: &[MotionSample],
) -> Result<MotionComparison> {
    // Both arms can overwrite the winner. Validate the original baseline first.
    evaluate(
        references,
        &rows.iter().map(|r| r.local.clone()).collect::<Vec<_>>(),
    )?;
    let mut report = MotionComparison {
        events: references
            .iter()
            .map(|r| &r.event_id)
            .collect::<BTreeSet<_>>()
            .len(),
        cover: Arm::default(),
        motion: Arm::default(),
        paired_winners: 0,
        changed_winners: 0,
        measured_frames: 0,
        max_pts_error_100ns: 0,
    };
    let mut covers = Vec::new();
    let mut clips = Vec::new();
    for row in rows {
        let p = &row.local;
        let count = p.candidates.len();
        // A split or decode failure can leave fewer than two candidates.
        // Keep the local fallback in both arms. Any submitted observation
        // still has to pass the 2–4 item gate in winner().
        ensure!(p.cloud_winner.is_none() && !p.fallback, "动态对照基线无效");
        if let (Some(a), Some(b)) = (&row.cover, &row.motion) {
            ensure!(a.mapping == b.mapping, "附帧对照必须固定排列");
        }
        ensure!(
            row.timings.len() == if row.motion.is_some() { count } else { 0 },
            "动态样本时间未对齐"
        );
        for &(duration, [a, b]) in &row.timings {
            ensure!(
                (1..=100_000_000).contains(&duration) && 0 <= a && a < b && b <= duration,
                "动态时间异常"
            );
            report.measured_frames += 2;
            report.max_pts_error_100ns = report
                .max_pts_error_100ns
                .max((a - duration / 4).abs())
                .max((b - 3 * duration / 4).abs());
        }
        for (arm, observed, mask, out) in [
            (&mut report.cover, &row.cover, 0, &mut covers),
            (&mut report.motion, &row.motion, 3, &mut clips),
        ] {
            let mut prediction = p.clone();
            prediction.fallback = true;
            if let Some(obs) = observed {
                let images = if mask == 0 { count } else { count * 3 };
                arm.requests += 1;
                arm.images += images;
                arm.reserved_micros += super::estimate(images)?;
                if let Some(id) = winner(obs, &p.candidates, mask)? {
                    prediction.winner = Some(id.clone());
                    prediction.cloud_winner = Some(id);
                    prediction.fallback = false;
                } else if obs.result.is_none() {
                    arm.invalid += 1;
                } else {
                    arm.abstained += 1;
                }
            } else {
                arm.not_submitted += 1;
            }
            out.push(prediction);
        }
    }
    report.cover.metrics = evaluate(references, &covers)?;
    report.motion.metrics = evaluate(references, &clips)?;
    for (a, b) in covers.iter().zip(&clips) {
        if let (Some(x), Some(y)) = (&a.cloud_winner, &b.cloud_winner) {
            report.paired_winners += 1;
            report.changed_winners += usize::from(x != y);
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::{Evidence, Reason, Tag};

    #[test]
    fn unreviewable_motion_groups_keep_misses_without_billing() -> Result<()> {
        let reference = ReferenceGroup {
            event_id: "event".into(),
            group_id: "truth".into(),
            members: vec!["a".into(), "b".into()],
            first: Some("a".into()),
            acceptable: vec!["a".into()],
            ..Default::default()
        };
        for candidates in [vec![], vec![String::from("b")]] {
            let mut row = MotionSample {
                local: Prediction {
                    group_id: "group".into(),
                    members: reference.members.clone(),
                    unscored: 2 - candidates.len(),
                    winner: candidates.first().cloned(),
                    candidates,
                    ..Default::default()
                },
                cover: None,
                motion: None,
                timings: vec![],
            };
            let refs = std::slice::from_ref(&reference);
            let report = compare_motion(refs, std::slice::from_ref(&row))?;
            for arm in [report.cover, report.motion] {
                assert_eq!(
                    (arm.requests, arm.reserved_micros, arm.not_submitted),
                    (0, 0, 1)
                );
                assert_eq!(arm.metrics.end_to_end_top1.total, 1);
                assert_eq!(arm.metrics.end_to_end_top1.hits, 0);
                assert_eq!(arm.metrics.fallbacks, 1);
            }
            row.cover = Some(Observation {
                mapping: row.local.candidates.clone(),
                result: None,
            });
            assert!(compare_motion(refs, &[row]).is_err());
        }
        Ok(())
    }

    #[test]
    fn thirty_independent_synthetic_motion_events_keep_both_denominators() -> Result<()> {
        let mut refs = Vec::new();
        let mut rows = Vec::new();
        for i in 0..30 {
            let group_id = format!("g{i}");
            let ids = vec![format!("still{i}"), format!("motion{i}")];
            refs.push(ReferenceGroup {
                event_id: format!("e{i}"),
                group_id: group_id.clone(),
                members: ids.clone(),
                first: Some(ids[1].clone()),
                acceptable: vec![ids[1].clone()],
                ..Default::default()
            });
            let mut clip = rank();
            if let Verdict::Rank { evidence, .. } = &mut clip {
                evidence[0].view = "f2".into();
            }
            let mut cover = rank();
            if let Verdict::Rank { order, .. } = &mut cover {
                order.reverse();
            }
            rows.push(MotionSample {
                local: Prediction {
                    group_id,
                    members: ids.clone(),
                    candidates: ids.clone(),
                    winner: Some(ids[0].clone()),
                    ..Default::default()
                },
                cover: Some(Observation {
                    mapping: ids.clone(),
                    result: Some(if i < 5 {
                        Verdict::Abstain {
                            v: 1,
                            reason: Reason::TooSimilar,
                        }
                    } else {
                        cover
                    }),
                }),
                motion: Some(Observation {
                    mapping: ids,
                    result: (i != 29).then_some(clip),
                }),
                timings: vec![
                    (20_000_000, [5_000_000, 15_000_000]),
                    (20_000_000, [3_750_000, 13_750_000]),
                ],
            });
        }
        let r = compare_motion(&refs, &rows)?;
        assert_eq!(
            (r.events, r.paired_winners, r.changed_winners),
            (30, 24, 24)
        );
        assert_eq!(
            (r.cover.images, r.motion.images, r.measured_frames),
            (60, 180, 120)
        );
        assert_eq!(
            (r.cover.abstained, r.motion.invalid, r.max_pts_error_100ns),
            (5, 1, 1_250_000)
        );
        assert_eq!(r.cover.reserved_micros, 30 * 17_204);
        assert_eq!(r.motion.reserved_micros, 30 * 27_034);
        assert_eq!(r.motion.metrics.end_to_end_top1.hits, 29);
        assert_eq!(r.cover.metrics.end_to_end_top1.total, 30);
        rows[6].local.winner = Some("not-in-group".into());
        assert!(compare_motion(&refs, &rows).is_err());
        rows[6].local.winner = Some("still6".into());
        rows[0].motion.as_mut().unwrap().mapping.reverse();
        assert!(compare_motion(&refs, &rows).is_err());
        rows[0].motion.as_mut().unwrap().mapping.reverse();
        rows[0].timings[0].1 = [20, 20];
        assert!(compare_motion(&refs, &rows).is_err());
        Ok(())
    }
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
