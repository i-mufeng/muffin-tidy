//! Hand calculations and hostile input cases for the offline baseline.
use anyhow::Result;
use serde::Deserialize;
use tidy_catalog::analysis::evaluation::{Prediction, ReferenceGroup, evaluate};

#[derive(Deserialize)]
struct Sample {
    references: Vec<ReferenceGroup>,
    predictions: Vec<Prediction>,
}

fn sample() -> Sample {
    serde_json::from_str(include_str!(
        "../../../tests/fixtures/vision-v1/baseline.json"
    ))
    .unwrap()
}

#[test]
fn hand_worked_five_events_and_a_separate_assisted_comparison() -> Result<()> {
    let Sample {
        mut references,
        mut predictions,
    } = sample();
    let m = evaluate(&references, &predictions)?;
    assert_eq!((m.groups, m.events, m.fallbacks), (5, 5, 1));
    assert_eq!((m.hit_at_four.hits, m.hit_at_four.total), (4, 5));
    assert_eq!(m.hit_at_four, m.compressed_hit_at_four);
    assert_eq!((m.conditional_top1.hits, m.conditional_top1.total), (2, 3));
    assert_eq!((m.end_to_end_top1.hits, m.end_to_end_top1.total), (3, 5));
    assert_eq!(m.end_to_end_top1.event_mean, Some(0.6));
    assert_eq!((m.required_missed, m.all_required_missed), (1, 1));
    references[1].event_id = references[0].event_id.clone();
    let merged = evaluate(&references, &predictions)?;
    assert_eq!(
        (merged.end_to_end_top1.hits, merged.end_to_end_top1.total),
        (3, 5)
    );
    assert_eq!(
        (
            merged.end_to_end_top1.event_count,
            merged.end_to_end_top1.event_mean
        ),
        (4, Some(0.5))
    );
    predictions[4].candidates[3] = "E".into();
    let assisted = evaluate(&references, &predictions)?;
    assert_eq!((merged.hit_at_four.hits, assisted.hit_at_four.hits), (4, 5));
    Ok(())
}

#[test]
fn membership_projection_is_independent_of_gold_choice_and_prediction_order() -> Result<()> {
    let Sample {
        mut references,
        mut predictions,
    } = sample();
    // Move A to B's predicted group. A still maps to its other four members.
    predictions[0].members.remove(0);
    predictions[0].candidates.remove(0);
    predictions[0].cloud_winner = None;
    predictions[0].winner = None;
    predictions[1].members.push("A".into());
    predictions[1].candidates[3] = "A".into();
    // C is undecodable, D completely missing, E originally fifth.
    predictions[2].unscored = 1;
    predictions[2].candidates.remove(0);
    predictions.remove(3);
    references[2].acceptable.push("C2".into());
    references[4].required = references[4].members.clone();
    let m = evaluate(&references, &predictions)?;
    assert_eq!(
        (m.split, m.merged, m.missing, m.missing_members),
        (1, 1, 1, 5)
    );
    assert_eq!(
        (
            m.unscored,
            m.unavailable,
            m.over_limit,
            m.unavoidable_required_misses
        ),
        (1, 2, 1, 1)
    );
    assert_eq!(
        (
            m.compressed_hit_at_four.hits,
            m.compressed_hit_at_four.total
        ),
        (1, 5)
    );
    assert_eq!(
        (m.required, m.required_missed, m.all_required_missed),
        (9, 4, 3)
    );
    assert_eq!(m.acceptable_top1.hits, 2);
    assert_eq!(m.details.len(), references.len());
    let a = &m.details[0];
    assert_eq!(
        (
            a.reference,
            a.algorithm,
            a.size,
            a.algorithm_size,
            a.overlap
        ),
        (1, Some(1), 5, 4, 4)
    );
    assert!(a.split && !a.merged);
    assert_eq!((a.hit, a.required_missed), (Some(false), 1));
    let b = &m.details[1];
    assert!(b.merged && !b.split);
    assert_eq!((b.algorithm_size, b.overlap, b.hit), (6, 5, Some(true)));
    let missing = &m.details[3];
    assert_eq!(
        (
            missing.algorithm,
            missing.algorithm_size,
            missing.overlap,
            missing.hit
        ),
        (None, 0, 0, Some(false))
    );
    predictions.reverse();
    assert_eq!(m, evaluate(&references, &predictions)?);
    Ok(())
}

#[test]
fn skips_and_no_qualified_items_are_separate_from_misses() -> Result<()> {
    let Sample {
        mut references,
        predictions,
    } = sample();
    for (i, r) in references.iter_mut().enumerate() {
        r.skip = i < 3;
        r.first = None;
        r.acceptable.clear();
        r.required.clear();
    }
    let m = evaluate(&references, &predictions)?;
    assert_eq!((m.skipped, m.no_qualified, m.false_pushes), (3, 2, 2));
    assert_eq!(m.false_push_rate.event_mean, Some(1.));
    assert_eq!(m.compressed_hit_at_four.event_mean, None);
    assert_eq!(m.conditional_top1.event_mean, None);
    assert_eq!(m.end_to_end_top1.total, 0);
    assert_eq!(m.details.len(), 5);
    assert!(
        m.details
            .iter()
            .all(|d| d.hit.is_none() && d.overlap == 5 && d.required_missed == 0)
    );
    assert!(!serde_json::to_string(&m.details)?.contains("event-"));
    Ok(())
}

#[test]
fn pure_local_conditioning_requires_a_valid_local_choice() -> Result<()> {
    let Sample {
        references,
        mut predictions,
    } = sample();
    for p in &mut predictions {
        p.cloud_winner = None;
        p.fallback = false;
    }
    predictions[3].winner = None;
    let m = evaluate(&references, &predictions)?;
    assert_eq!((m.conditional_top1.hits, m.conditional_top1.total), (2, 3));
    assert_eq!((m.end_to_end_top1.hits, m.end_to_end_top1.total), (2, 5));
    Ok(())
}

#[test]
fn foreign_members_and_unrelated_predictions_are_rejected_even_if_unscored() {
    let Sample {
        references,
        mut predictions,
    } = sample();
    predictions[0].members.push("extra".into());
    predictions[0].unscored = 1;
    assert!(evaluate(&references, &predictions).is_err());
    predictions[0].members.pop();
    predictions[0].unscored = 0;
    predictions.push(Prediction {
        group_id: "unrelated".into(),
        members: vec!["extra".into()],
        unscored: 1,
        ..Prediction::default()
    });
    assert!(evaluate(&references, &predictions).is_err());
    assert!(evaluate(&[], &predictions).is_err());
    assert!(evaluate(&references, &[]).is_ok());
}

#[test]
fn malformed_and_duplicate_content_classes_cannot_inflate_metrics() {
    let Sample {
        mut references,
        mut predictions,
    } = sample();
    predictions[0].candidates.push("A5".into());
    assert!(evaluate(&references, &predictions).is_err());
    predictions[0].candidates.pop();
    predictions[0].candidates[1] = "A".into();
    assert!(evaluate(&references, &predictions).is_err());
    predictions[0].candidates[1] = "A2".into();
    predictions[0].winner = Some("A5".into());
    assert!(evaluate(&references, &predictions).is_err());
    predictions[0].winner = None;
    predictions[0].members.push("B".into());
    assert!(evaluate(&references, &predictions).is_err());
    predictions[0].members.pop();
    references[0].members.push("B".into());
    assert!(evaluate(&references, &predictions).is_err());
    references[0].members.pop();
    references[0].required.push("B".into());
    assert!(evaluate(&references, &predictions).is_err());
    references[0].required.pop();
    references[0].skip = true;
    assert!(evaluate(&references, &predictions).is_err());
}
