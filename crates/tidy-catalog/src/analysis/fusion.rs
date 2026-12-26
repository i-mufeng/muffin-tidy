//! V16. Static, fixed-set second opinions. The caller must verify the frozen
//! group revision, review receipt, model version and cache freshness *before*
//! passing a verdict. No result from this module can change a decision.
use crate::review::Verdict;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Advice {
    pub local: Option<String>,
    pub cloud: Option<String>,
    pub fused: Option<String>,
    pub disagreement: bool,
    /// shadow, pair, unscored, abstain, unavailable or invalid.
    pub reason: String,
    /// Parallel arrays, present only for the three/four-item shadow arm.
    pub order: Vec<String>,
    pub scores: Vec<f64>,
}

impl Advice {
    fn only(mut self, reason: &str) -> Self {
        self.reason = reason.to_owned();
        self
    }
}

fn valid(items: &[(String, Option<f64>)]) -> bool {
    (2..=4).contains(&items.len())
        && items.iter().enumerate().all(|(i, (id, _))| {
            !id.trim().is_empty() && !items[..i].iter().any(|(other, _)| other == id)
        })
}

/// Scores are the actual displayed precision converted to [0,1]. The input
/// order breaks ties (capture time, asset id). No fabricated zero for a miss.
fn ranked(items: &[(String, Option<f64>)]) -> Vec<(&str, f64)> {
    let mut ranked: Vec<_> = items
        .iter()
        .filter_map(|(id, score)| {
            score
                .filter(|s| (0.0..=1.0).contains(s))
                .map(|s| (id.as_str(), s))
        })
        .collect();
    ranked.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
    ranked
}

/// Twice the number of ranks below the average rank. Keeping integers until
/// the last division makes the local-order tie-break exact.
fn points(items: &[(&str, f64)], id: &str) -> usize {
    let &(_, score) = items.iter().find(|(other, _)| *other == id).unwrap();
    items
        .iter()
        .map(|&(_, v)| {
            if v < score {
                2
            } else {
                usize::from(v == score)
            }
        })
        .sum::<usize>()
        - 1
}

/// Both inputs must describe the exact same set. The offline study can
/// contain ties on either side. The live v1 protocol only accepts a complete
/// permutation, translated by [compare] rather than any model confidence.
pub fn shadow(local: &[(String, Option<f64>)], cloud: &[(String, Option<f64>)]) -> Advice {
    if !valid(local) {
        return Advice::default().only("invalid");
    }
    let n = local.len();
    let l = ranked(local);
    let mut result = Advice {
        local: l.first().map(|(id, _)| id.to_string()),
        ..Advice::default()
    };
    let c = ranked(cloud);
    if cloud.len() != n
        || !valid(cloud)
        || c.len() != n
        || !local
            .iter()
            .all(|(id, _)| c.iter().any(|(other, _)| other == id))
    {
        return result.only("invalid");
    }
    result.cloud = Some(c[0].0.to_string());
    result.disagreement = result.local.is_some() && result.local != result.cloud;
    if l.len() != n {
        return result.only("unscored");
    }
    if n == 2 {
        return result.only("pair");
    }
    let mut blended: Vec<_> = l
        .iter()
        .map(|&(id, _)| (id, 65 * points(&l, id) + 35 * points(&c, id)))
        .collect();
    blended.sort_by_key(|&(_, value)| std::cmp::Reverse(value));
    for (id, numerator) in blended {
        result.order.push(id.to_string());
        result
            .scores
            .push(numerator as f64 / (200 * (n - 1)) as f64);
    }
    result.fused = result.order.first().cloned();
    result.only("shadow")
}

/// A..D mapping is the immutable request order, not the local score order.
pub fn compare(
    local: &[(String, Option<f64>)],
    mapping: &[String],
    verdict: Option<&Verdict>,
) -> Advice {
    if !valid(local) {
        return Advice::default().only("invalid");
    }
    let base = Advice {
        local: ranked(local).first().map(|(id, _)| id.to_string()),
        ..Advice::default()
    };
    let Some(verdict) = verdict else {
        return base.only("unavailable");
    };
    let n = local.len();
    if mapping.len() != n
        || !local.iter().all(|(id, _)| mapping.contains(id))
        || verdict.validate(n).is_err()
    {
        return base.only("invalid");
    }
    let Verdict::Rank { order, .. } = verdict else {
        return base.only("abstain");
    };
    let cloud: Vec<_> = order
        .iter()
        .enumerate()
        .map(|(i, label)| {
            // validate(n) accepts each in-range ASCII label exactly once.
            let id = &mapping[usize::from(label.as_bytes()[0] - b'A')];
            (id.clone(), Some((n - 1 - i) as f64 / (n - 1) as f64))
        })
        .collect();
    shadow(local, &cloud)
}

#[cfg(test)]
mod tests;
