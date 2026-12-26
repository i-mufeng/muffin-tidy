use super::*;
use crate::review::{Evidence, Reason, Tag};

fn scored(ids: &str) -> Vec<(String, Option<f64>)> {
    ids.chars()
        .enumerate()
        .map(|(i, id)| (id.to_string(), Some(1. - i as f64 / 10.)))
        .collect()
}

fn ids(s: &str) -> Vec<String> {
    s.chars().map(|c| c.to_string()).collect()
}

fn vote(order: &str) -> Verdict {
    Verdict::Rank {
        v: 1,
        order: ids(order),
        evidence: order
            .chars()
            .map(|id| Evidence {
                id: id.to_string(),
                view: "cover".into(),
                tags: vec![Tag::Framing],
            })
            .collect(),
    }
}

#[test]
fn frozen_permutation_not_candidate_positions() {
    // Local a,b,c,d; provider chose b,d,c,a in anonymous label order.
    let advice = compare(&scored("abcd"), &ids("dacb"), Some(&vote("DACB")));
    assert_eq!(advice.reason, "shadow");
    assert_eq!(advice.local.as_deref(), Some("a"));
    assert_eq!(advice.cloud.as_deref(), Some("b"));
    assert_eq!(advice.fused.as_deref(), Some("b"));
    assert!(advice.disagreement);
    assert_eq!(advice.order, ids("bacd"));
    assert!((advice.scores[0] - 47. / 60.).abs() < 1e-12);
    assert_eq!(advice.scores[1], 0.65);
}

#[test]
fn pair_only_reports_disagreement_even_at_tie() {
    let mut scores = scored("ab");
    for value in [0.9, 1.] {
        scores[1].1 = Some(value);
        let result = compare(&scores, &ids("ab"), Some(&vote("BA")));
        assert_eq!(result.reason, "pair");
        assert!(result.disagreement);
        assert_eq!(result.local.as_deref(), Some("a"));
        assert_eq!(result.cloud.as_deref(), Some("b"));
        assert_eq!(result.fused, None);
        assert!(result.order.is_empty() && result.scores.is_empty());
    }
}

#[test]
fn average_ties_on_either_side_and_stable_local_order() {
    let mut l = scored("cab");
    let mut c = scored("abc");
    l[1].1 = l[0].1;
    let result = shadow(&l, &c);
    assert_eq!(result.fused.as_deref(), Some("a"));
    assert_eq!(result.scores[0], 0.8375);
    c.iter_mut().for_each(|item| item.1 = Some(0.));
    l[2].1 = l[0].1;
    let tied = shadow(&l, &c);
    assert_eq!(tied.order, ids("cab"));
    assert_eq!(tied.scores, vec![0.5; 3]);
}

#[test]
fn missing_invalid_and_abstained_are_distinct() {
    let mut l = scored("abc");
    let mapping = ids("abc");
    let abstain = Verdict::Abstain {
        v: 1,
        reason: Reason::InsufficientDetail,
    };
    assert_eq!(compare(&l, &mapping, None).reason, "unavailable");
    assert_eq!(compare(&l, &mapping, Some(&abstain)).reason, "abstain");
    for value in [
        None,
        Some(f64::NAN),
        Some(f64::INFINITY),
        Some(-0.1),
        Some(1.01),
    ] {
        l[0].1 = value;
        let advice = compare(&l, &mapping, Some(&vote("ABC")));
        assert_eq!(advice.reason, "unscored");
        assert_eq!(advice.local.as_deref(), Some("b"));
        assert_eq!(advice.cloud.as_deref(), Some("a"));
        assert_eq!(advice.fused, None);
    }
}

#[test]
fn stale_sets_duplicate_labels_and_dynamic_evidence_fail_closed() {
    let local = scored("abc");
    for bad in ["ab", "abcz", "abcde", "abd", "aac"] {
        let result = compare(&local, &ids(bad), Some(&vote("ABC")));
        assert_eq!(result.reason, "invalid");
        assert!(result.cloud.is_none() && result.fused.is_none());
    }
    let mut motion = vote("ABC");
    if let Verdict::Rank { evidence, .. } = &mut motion {
        evidence[0].view = "f1".into();
    }
    for bad in [vote("AAC"), vote("AB"), vote("A?B"), motion] {
        assert_eq!(compare(&local, &ids("abc"), Some(&bad)).reason, "invalid");
    }
    for invalid in ["a", "aa", "abcde", "a "] {
        assert_eq!(
            compare(&scored(invalid), &ids(invalid), None).reason,
            "invalid"
        );
    }
    assert_eq!(shadow(&local, &scored("aba")).reason, "invalid");
}
