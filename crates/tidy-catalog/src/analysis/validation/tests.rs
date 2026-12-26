use super::*;
use crate::review::{Evidence, Tag, Verdict, evaluation as review};

#[test]
fn one_local_fallback_does_not_erase_the_other_conditional_results() -> Result<()> {
    let (refs, base, mut model) = batch(3);
    model[0].fallback = true;
    model[0].winner = base[0].winner.clone();
    let report = compare(&refs, &base, &base, &model)?;
    assert_eq!(report.personal.fallbacks, 1);
    assert_eq!(report.personal.conditional_top1.total, 2);
    assert_eq!(report.personal.conditional_top1.hits, 2);
    assert_eq!(report.personal.end_to_end_top1.total, 3);
    Ok(())
}

fn batch(n: usize) -> (Vec<ReferenceGroup>, Vec<Prediction>, Vec<Prediction>) {
    let mut refs = vec![];
    let mut base = vec![];
    let mut model = vec![];
    for i in 0..n {
        let ids: Vec<_> = (0..5).map(|k| format!("{i}-{k}")).collect();
        let p = Prediction {
            group_id: format!("group{i}"),
            members: ids.clone(),
            candidates: ids[..4].to_vec(),
            winner: Some(ids[0].clone()),
            ..Prediction::default()
        };
        refs.push(ReferenceGroup {
            group_id: p.group_id.clone(),
            event_id: format!("event{i}"),
            first: Some(ids[1].clone()),
            acceptable: vec![ids[1].clone()],
            required: vec![ids[2].clone()],
            members: ids.clone(),
            ..ReferenceGroup::default()
        });
        model.push(Prediction {
            winner: Some(ids[1].clone()),
            ..p.clone()
        });
        base.push(p);
    }
    (refs, base, model)
}

#[test]
fn only_frozen_primary_can_establish_gain_and_semantic_shortlist_needs_its_own_gain() -> Result<()>
{
    let (refs, rules, mut model) = batch(100);
    model.reverse();
    let report = compare(&refs, &rules, &rules, &model)?;
    assert!(report.eligible && report.reasons.is_empty());
    assert!(!report.semantic_shortlist_eligible);
    assert_eq!(report.paired.lower, Some(1.0));
    let already_good = compare(&refs, &rules, &model, &model)?;
    assert_eq!(already_good.vs_fixed.gain, Some(1.));
    assert_eq!(already_good.paired.gain, Some(0.));
    assert!(!already_good.eligible);
    let mut current = rules.clone();
    for p in &mut current[..20] {
        p.candidates[1] = p.members[4].clone();
    }
    let report = compare(&refs, &rules, &current, &model)?;
    assert!(report.eligible && report.semantic_shortlist_eligible);
    assert_eq!(report.coverage.gain, Some(0.2));
    Ok(())
}

#[test]
fn compressed_reference_count_is_before_decode_and_ignores_small_groups() -> Result<()> {
    let (mut refs, mut rules, mut model) = batch(100);
    for row in [&mut rules[0], &mut model[0]] {
        row.members.pop();
    }
    refs[0].members.pop();
    for (i, r) in refs.iter_mut().enumerate() {
        r.event_id = format!("e{}", i % 29);
    }
    model[1].members.pop(); // fifth member missing after decode
    model[2].unscored = 1;
    let report = compare(&refs, &rules, &rules, &model)?;
    assert!(!report.eligible);
    assert_eq!(report.missing_events, 1);
    assert_eq!(report.missing_groups, 0);
    assert_eq!(report.missing_compressed_groups, 1);
    assert_eq!(report.missing_compressed_events, 1);
    assert_eq!(report.personal.missing_members, 1);
    assert_eq!(report.personal.unscored, 1);
    refs[2].first = None;
    refs[2].acceptable.clear();
    refs[2].required.clear();
    let report = compare(&refs, &rules, &rules, &model)?;
    assert_eq!(report.missing_groups, 1);
    assert_eq!(report.missing_compressed_groups, 2);
    Ok(())
}

#[test]
fn no_positive_ci_from_only_one_different_event_and_exact_five_points_qualify() -> Result<()> {
    let (mut refs, base, mut model) = batch(100);
    model[5..].clone_from_slice(&base[5..]);
    let exact = compare(&refs, &base, &base, &model)?;
    assert_eq!(exact.paired.gain, Some(0.05));
    assert!(exact.eligible);
    model[4] = base[4].clone();
    assert!(!compare(&refs, &base, &base, &model)?.eligible);
    // A single large event cannot substitute for many independently improved ones.
    for (i, r) in refs.iter_mut().enumerate() {
        r.event_id = if i < 4 {
            "one".into()
        } else {
            format!("e{}", i % 30)
        };
    }
    let report = compare(&refs, &base, &base, &model)?;
    assert_eq!(report.paired.gain, Some(1. / 31.));
    assert_eq!(report.paired.lower, Some(0.));
    assert_eq!(report, compare(&refs, &base, &base, &model)?);
    Ok(())
}

#[test]
fn missing_groups_required_omissions_and_coverage_regression_block_activation() -> Result<()> {
    let (refs, base, mut model) = batch(100);
    model[0].candidates[2] = model[0].members[4].clone();
    let omitted = compare(&refs, &base, &base, &model)?;
    assert_eq!(omitted.personal.required_missed, 1);
    assert!(!omitted.eligible);
    let regression = compare(&refs, &base, &base, &model[1..])?;
    assert_eq!(regression.personal.missing, 1);
    assert_eq!(regression.personal.compressed_hit_at_four.total, 100);
    assert_eq!(regression.coverage_vs_fixed.gain, Some(-0.01));
    assert!(!regression.eligible);
    assert!(!compare(&refs, &base, &base, &model[4..])?.eligible);
    let empty = compare(&[], &[], &[], &[])?;
    assert_eq!(empty.paired.gain, None);
    assert!(!empty.eligible);
    model[0].cloud_winner = model[0].winner.clone();
    assert!(compare(&refs, &base, &base, &model).is_err());
    Ok(())
}

fn study_row(mut p: Prediction, n: usize) -> ablation::Sample {
    p.candidates.truncate(n);
    let order = ["B", "A", "C", "D"][..n]
        .iter()
        .map(|id| id.to_string())
        .collect::<Vec<_>>();
    let labels = p.candidates.clone();
    let local = labels
        .iter()
        .enumerate()
        .map(|(i, id)| (id.clone(), Some(1. - 0.1 * i as f64)))
        .collect::<Vec<_>>();
    let mut personal = local.clone();
    personal[0].1 = Some(0.2);
    let primary = review::Observation {
        mapping: labels,
        result: Some(Verdict::Rank {
            v: 1,
            evidence: order
                .iter()
                .map(|id| Evidence {
                    id: id.clone(),
                    view: "cover".into(),
                    tags: vec![Tag::Framing],
                })
                .collect(),
            order,
        }),
    };
    ablation::Sample {
        observation: review::Sample {
            local: p,
            primary: Some(primary),
            swapped: None,
        },
        local,
        personal,
    }
}

#[test]
fn shadow_excludes_pairs_but_keeps_abstention_timeout_and_missing_score_in_denominator()
-> Result<()> {
    let (refs, base, _) = batch(5);
    let mut rows = base
        .into_iter()
        .enumerate()
        .map(|(i, p)| study_row(p, [2, 3, 4, 3, 4][i]))
        .collect::<Vec<_>>();
    rows[1].observation.primary.as_mut().unwrap().result = None;
    rows[2].observation.primary.as_mut().unwrap().result = Some(Verdict::Abstain {
        v: 1,
        reason: crate::review::Reason::TooSimilar,
    });
    rows[3].local[2].1 = None;
    let report = ablation::compare(&refs, rows)?;
    assert_eq!(report.pairs, 1);
    assert_eq!(report.pair_disagreements, 1);
    assert_eq!(report.cloud.end_to_end_top1.hits, 3);
    assert_eq!(report.personal.end_to_end_top1.hits, 5);
    assert_eq!(report.fused.end_to_end_top1.total, 4);
    assert_eq!(report.fused.conditional_top1.total, 1);
    assert_eq!(report.fused.fallbacks, 3);
    assert_eq!(report.fused_vs_local.events, 4);
    assert_eq!(report.personal_fused.fallbacks, 3);
    assert_eq!((report.invalid, report.abstained), (1, 1));
    Ok(())
}

#[test]
fn reject_cross_group_candidate_and_strengthened_shadow_baseline() {
    let (refs, base, _) = batch(1);
    let mut row = study_row(base[0].clone(), 3);
    row.personal[0].0 = "replacement".into();
    assert!(ablation::compare(&refs, vec![row]).is_err());
    let mut row = study_row(base[0].clone(), 3);
    row.observation.local.winner = refs[0].first.clone();
    assert!(ablation::compare(&refs, vec![row]).is_err());
    let mut row = study_row(base[0].clone(), 3);
    row.observation.primary.as_mut().unwrap().mapping.reverse();
    row.observation.primary.as_mut().unwrap().mapping.pop();
    assert!(ablation::compare(&refs, vec![row]).is_err());
}

fn events(n: usize) -> Vec<timing::Event> {
    use timing::Arm::{Hybrid, Local, Manual};
    let mut rows = vec![];
    for (arm, active_ms) in [(Manual, 1000), (Local, 900), (Hybrid, 850)] {
        for i in 0..n {
            rows.push(timing::Event {
                event_id: format!("{arm:?}-{i}"),
                stratum: format!("d{}", i % 2),
                arm,
                photos: 50,
                active_ms,
                wall_ms: 1100,
                wrong_decisions: 0,
                operations: 40,
                preview_wait_ms: 20,
                network_wait_ms: 0,
                interrupted_ms: 5,
                preview_ms: (1..=20).collect(),
                requests: 0,
                estimated_micros: 0,
                peak_ram_bytes: 2048,
                peak_vram_bytes: 0,
            });
        }
    }
    rows
}

#[test]
fn timing_requires_independent_matched_events_and_reports_waits() -> Result<()> {
    let mut rows = events(30);
    let s = timing::compare(&rows)?;
    assert!(s.meets_target);
    assert_eq!(s.manual.median_active_ms_per_100, Some(2000.));
    assert_eq!(s.hybrid.preview_p95_ms, Some(19));
    assert_eq!(s.lower, s.saving);
    assert_eq!(s.upper, s.saving);
    assert!(!timing::compare(&events(29))?.meets_target);
    rows[0].stratum = "extra".into();
    let unmatched = timing::compare(&rows)?;
    assert!(!unmatched.matched_strata && !unmatched.meets_target);
    assert_eq!(unmatched.saving, None);
    rows[0].event_id = rows[89].event_id.clone();
    assert!(timing::compare(&rows).is_err());
    Ok(())
}

#[test]
fn timing_bootstrap_preserves_each_arm_and_difficulty() -> Result<()> {
    let mut rows = events(30);
    for (i, row) in rows.iter_mut().enumerate() {
        if i % 2 == 0 {
            row.active_ms /= 2;
        }
    }
    let fixed = timing::compare(&rows)?;
    assert_eq!(fixed.lower, fixed.upper);
    rows[0].active_ms = 250;
    rows[1].active_ms = 850;
    let varied = timing::compare(&rows)?;
    rows.reverse();
    assert_eq!(varied, timing::compare(&rows)?);
    rows[0].active_ms = 0;
    assert!(timing::compare(&rows).is_err());
    Ok(())
}
