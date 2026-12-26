//! Explicit comparisons only. A blind event never contributes to fitted weights.
use super::*;

const BASELINE: [f64; 3] = [0.60, 0.30, 0.10];
#[derive(Serialize, Deserialize)]
struct Model {
    #[serde(default)]
    evidence: String,
    evaluation: Evaluation,
    weights: [f64; 3],
}

// A model is a disposable cache, never a prerequisite for viewing or editing
// groups. Treat an unreadable payload as absent, but propagate SQL failures.
fn decode_model(key: &str, payload: &[u8]) -> Option<Model> {
    let model: Model = serde_json::from_slice(payload).ok()?;
    let norm = model.weights.iter().map(|v| v.abs()).sum::<f64>();
    (model.evaluation.candidate_id.as_deref() == Some(key)
        && !model.evidence.is_empty()
        && (norm - 1.0).abs() < 1e-9)
        .then_some(model)
}

pub(super) fn score(input: [f64; 3], weights: Option<[f64; 3]>) -> f64 {
    let weights = weights.unwrap_or(BASELINE);
    let sum = weights
        .into_iter()
        .zip(input)
        .map(|(w, x)| w * (x - 0.5))
        .sum::<f64>();
    ((0.5 + sum).clamp(0., 1.) * 1000.).round() / 10.
}

fn stats(conn: &Connection) -> Result<Evaluation> {
    let (preferences, elapsed_ms) = conn.query_row(
        "SELECT count(*),coalesce(sum(elapsed_ms),0) FROM analysis_preferences",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let (false_matches,missed_matches)=conn.query_row(
        "SELECT count(*) FILTER(WHERE kind='false_match'),count(*) FILTER(WHERE kind='missed_match') FROM analysis_feedback",
        [],|r|Ok((r.get(0)?,r.get(1)?)))?;
    Ok(Evaluation {
        personal_active: conn
            .prepare_cached(
                "SELECT 1 FROM ai_model_runs WHERE active=1 AND revocation_reason IS NULL",
            )?
            .exists([])?,
        has_models: conn
            .prepare_cached("SELECT 1 FROM analysis_models WHERE trained_seq>=0 LIMIT 1")?
            .exists([])?,
        preferences,
        elapsed_ms,
        false_matches,
        missed_matches,
        ..Default::default()
    })
}

pub(super) fn model(
    conn: &Connection,
    profile: &Profile,
) -> Result<(Evaluation, Option<[f64; 3]>)> {
    let previous: Option<(String, Vec<u8>, bool, i64)> = conn
        .query_row(
            "SELECT model_key,CAST(payload AS BLOB),active,trained_seq FROM analysis_models
         WHERE model_id=? AND preprocessing_rev=? AND trained_seq>=0 ORDER BY rowid DESC LIMIT 1",
            params![profile.model_id, profile.preprocessing_rev],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let current = stats(conn)?;
    let Some((key, payload, active, trained)) = previous else {
        return Ok((current, None));
    };
    let Some(mut m) = decode_model(&key, &payload) else {
        return Ok((current, None));
    };
    if (active && !m.evaluation.eligible)
        || m.evidence != dataset(conn, &trials::Events::collect(conn, &[])?)?.digest
    {
        return Ok((current, None));
    }
    m.evaluation.false_matches = current.false_matches;
    m.evaluation.missed_matches = current.missed_matches;
    m.evaluation.active = active;
    m.evaluation.has_models = current.has_models;
    m.evaluation.personal_active = current.personal_active;
    if !active && trained != seq(conn)? {
        m.evaluation.eligible = false;
    }
    Ok((m.evaluation, active.then_some(m.weights)))
}

pub(super) fn activate(conn: &Connection, key: &str) -> Result<()> {
    let (payload, trained): (Vec<u8>, i64) = conn.query_row(
        "SELECT CAST(payload AS BLOB),trained_seq FROM analysis_models WHERE model_key=? AND trained_seq>=0",
        [key],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let model = decode_model(key, &payload).context("偏好模型已损坏，请重新评估")?;
    ensure!(
        model.evaluation.eligible
            && trained == seq(conn)?
            && model.evidence == dataset(conn, &trials::Events::collect(conn, &[])?)?.digest,
        "偏好样本不足、没有收益或图库已变化，请重新评估"
    );
    trials::reset_models(conn, false)?;
    conn.execute("UPDATE analysis_models SET active=(model_key=?)", [key])?;
    fence_work(conn)?;
    Ok(())
}

/// Reject late work for an obsolete ranking without dropping already
/// validated image descriptors. This update shares the model transaction.
pub(super) fn fence_work(conn: &Connection) -> Result<()> {
    conn.execute(
        "UPDATE analysis_settings SET fence=fence+1 WHERE singleton=1",
        [],
    )?;
    Ok(())
}

#[derive(Debug, Clone)]
struct Choice {
    event: usize,
    winner: [f64; 3],
    other: [f64; 3],
    blind: bool,
}

#[derive(Serialize)]
struct Pair {
    first: String,
    first_rev: i64,
    second: String,
    second_rev: i64,
    chose_first: bool,
    blind: bool,
    event: usize,
}

struct Dataset {
    pairs: Vec<Pair>,
    digest: String,
}

/// Assign deterministic ordinals after isolation, before dropping undecodable
/// pairs. A bridge between events changes this signature even when no rating
/// or asset revision changes. Adding an unrelated file does not.
fn dataset(conn: &Connection, events: &trials::Events) -> Result<Dataset> {
    let mut stmt=conn.prepare(
        "SELECT p.first_id,p.second_id,p.chose_first,p.blind,p.change_seq,p.first_rev,p.second_rev FROM analysis_preferences p
         JOIN available_assets a ON a.asset_id=p.first_id AND a.current_rev=p.first_rev AND a.state='complete'
         JOIN available_assets b ON b.asset_id=p.second_id AND b.current_rev=p.second_rev AND b.state='complete'
         ORDER BY p.first_id,p.second_id")?;
    let mut rows = stmt.query([])?;
    let mut pairs = vec![];
    let mut ordinals = HashMap::new();
    while let Some(row) = rows.next()? {
        let first: String = row.get(0)?;
        let blind = row.get(3)?;
        if let Some(key) = events.legacy_event(&first, blind, row.get(4)?)? {
            let ordinal = ordinals.len();
            let event = *ordinals.entry(key).or_insert(ordinal);
            pairs.push(Pair {
                first,
                second: row.get(1)?,
                chose_first: row.get(2)?,
                blind,
                event,
                first_rev: row.get(5)?,
                second_rev: row.get(6)?,
            });
        }
    }
    Ok(Dataset {
        digest: digest(&serde_json::to_vec(&pairs)?),
        pairs,
    })
}

pub(super) fn revalidate(conn: &Connection, events: &trials::Events) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT model_key,CAST(payload AS BLOB) FROM analysis_models WHERE trained_seq>=0",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if rows.is_empty() {
        return Ok(());
    }
    let expected = dataset(conn, events)?.digest;
    let mut removed = false;
    for (key, payload) in rows {
        if decode_model(&key, &payload).is_none_or(|m| m.evidence != expected) {
            conn.execute("DELETE FROM analysis_models WHERE model_key=?", [key])?;
            removed = true;
        }
    }
    if removed {
        fence_work(conn)?;
    }
    Ok(())
}

fn choices(conn: &Connection, profile: &Profile, pairs: &[Pair]) -> Result<Vec<Choice>> {
    let mut inputs = HashMap::new();
    let mut choices = vec![];
    for p in pairs {
        for key in [&p.first, &p.second] {
            if !inputs.contains_key(key) {
                let asset = current_asset(conn, key)?;
                let input = grouping::scene(conn, &asset, profile)?
                    .and_then(|s| s.visual)
                    .and_then(|v| v.factors);
                inputs.insert(key, input);
            }
        }
        if let (Some(a), Some(b)) = (inputs[&p.first], inputs[&p.second]) {
            let (winner, other) = if p.chose_first { (a, b) } else { (b, a) };
            choices.push(Choice {
                event: p.event,
                winner,
                other,
                blind: p.blind,
            });
        }
    }
    Ok(choices)
}

/// Pairwise logistic ranking over three interpretable factors. Normalize the
/// gradient by event so a burst of comparisons cannot drown out another trip.
fn fit(choices: &[Choice]) -> [f64; 3] {
    let mut counts = HashMap::<usize, usize>::new();
    for c in choices.iter().filter(|c| !c.blind) {
        *counts.entry(c.event).or_default() += 1;
    }
    let mut w = BASELINE;
    for _ in 0..80 {
        let mut gradient = [0.; 3];
        for c in choices.iter().filter(|c| !c.blind) {
            let diff: [f64; 3] = std::array::from_fn(|i| c.winner[i] - c.other[i]);
            let margin: f64 = diff.iter().zip(w).map(|(x, a)| x * a).sum();
            let factor = 1. / ((1. + margin.exp()) * counts[&c.event] as f64);
            for i in 0..3 {
                gradient[i] += factor * diff[i];
            }
        }
        for i in 0..3 {
            w[i] += 0.4 * (gradient[i] / counts.len().max(1) as f64 - 0.06 * (w[i] - BASELINE[i]));
        }
    }
    let sum: f64 = w.iter().map(|x| x.abs()).sum();
    if sum <= f64::EPSILON {
        return BASELINE;
    }
    w.map(|x| x / sum)
}

fn evaluate(pairs: &[Choice], evaluation: &mut Evaluation) -> [f64; 3] {
    let weights = fit(pairs);
    let mut train = HashSet::new();
    let mut test = HashSet::new();
    for c in pairs {
        if c.blind {
            test.insert(c.event);
            evaluation.comparisons += 1;
            let hit = |w| usize::from(score(c.winner, w) > score(c.other, w));
            evaluation.baseline_hits += hit(None);
            evaluation.model_hits += hit(Some(weights));
        } else {
            train.insert(c.event);
        }
    }
    evaluation.training_events = train.len();
    evaluation.held_out_events = test.len();
    evaluation.eligible =
        train.len() >= 3 && test.len() >= 2 && evaluation.model_hits > evaluation.baseline_hits;
    weights
}

impl Catalog {
    /// Training produces an inactive candidate. Activation requires a separate
    /// current-generation request citing this exact evaluation.
    pub fn train_analysis(
        &mut self,
        op: &str,
        expected: i64,
        profile: &Profile,
    ) -> Result<Evaluation> {
        self.check_roots()?;
        profile.validate()?;
        let request = (expected, profile);
        let tx = self.conn.transaction()?;
        if let Some(saved) = receipt(&tx, "train_analysis", op, &request)? {
            return Ok(saved);
        }
        ensure!(seq(&tx)? == expected, "图库视图已变化，请重新加载");
        ensure!(!settings(&tx)?.0, "分析已暂停");
        let mut evaluation = stats(&tx)?;
        let data = dataset(&tx, &trials::Events::collect(&tx, &[])?)?;
        let weights = evaluate(&choices(&tx, profile, &data.pairs)?, &mut evaluation);
        let candidate = id();
        evaluation.candidate_id = Some(candidate.clone());
        evaluation.has_models = true;
        let model = Model {
            evidence: data.digest,
            weights,
            evaluation,
        };
        tx.execute(
            "DELETE FROM analysis_models WHERE model_id=? AND preprocessing_rev=?",
            params![profile.model_id, profile.preprocessing_rev],
        )?;
        tx.execute(
            "INSERT INTO analysis_models VALUES(?,?,?,?,?,0)",
            params![
                candidate,
                profile.model_id,
                profile.preprocessing_rev,
                expected,
                serde_json::to_string(&model)?
            ],
        )?;
        fence_work(&tx)?;
        save_receipt(&tx, "train_analysis", op, &request, &model.evaluation)?;
        tx.commit()?;
        Ok(model.evaluation)
    }
}
