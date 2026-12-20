//! Explicit comparisons only. A blind event never contributes to fitted weights.
use super::*;

const BASELINE: [f64; 3] = [0.60, 0.30, 0.10];
#[derive(Serialize, Deserialize)]
struct Model {
    evaluation: Evaluation,
    weights: [f64; 3],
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
        has_models: conn
            .prepare_cached("SELECT 1 FROM analysis_models LIMIT 1")?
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
    let previous: Option<(String, bool, i64)> = conn.query_row(
        "SELECT payload,active,trained_seq FROM analysis_models WHERE model_id=? AND preprocessing_rev=? ORDER BY rowid DESC LIMIT 1",
        params![profile.model_id,profile.preprocessing_rev],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
    let current = stats(conn)?;
    let Some((payload, active, trained)) = previous else {
        return Ok((current, None));
    };
    let mut m: Model = serde_json::from_str(&payload)?;
    m.evaluation.false_matches = current.false_matches;
    m.evaluation.missed_matches = current.missed_matches;
    m.evaluation.active = active;
    m.evaluation.has_models = current.has_models;
    if !active && trained != seq(conn)? {
        m.evaluation.eligible = false;
    }
    Ok((m.evaluation, active.then_some(m.weights)))
}

pub(super) fn activate(conn: &Connection, key: &str) -> Result<()> {
    let (payload, trained): (String, i64) = conn.query_row(
        "SELECT payload,trained_seq FROM analysis_models WHERE model_key=?",
        [key],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let model: Model = serde_json::from_str(&payload)?;
    ensure!(
        model.evaluation.eligible && trained == seq(conn)?,
        "偏好样本不足、没有收益或图库已变化，请重新评估"
    );
    conn.execute("UPDATE analysis_models SET active=(model_key=?)", [key])?;
    Ok(())
}

#[derive(Debug, Clone)]
struct Choice {
    event: usize,
    winner: [f64; 3],
    other: [f64; 3],
    blind: bool,
}

/// A comparison may span two files from the same burst, copies from different
/// imports, or files with different camera clocks. Keep all connected evidence
/// together. Misclassifying two trips as one just reduces the available data.
#[derive(Default)]
struct Events {
    parent: Vec<usize>,
    files: HashMap<String, usize>,
    batches: HashMap<String, usize>,
    unknown_time: HashSet<String>,
    by_time: Vec<(i64, usize)>,
}
impl Events {
    fn root(&mut self, mut i: usize) -> usize {
        while self.parent[i] != i {
            self.parent[i] = self.parent[self.parent[i]];
            i = self.parent[i];
        }
        i
    }
    fn join(&mut self, a: usize, b: usize) {
        let a = self.root(a);
        let b = self.root(b);
        self.parent[a.max(b)] = a.min(b);
    }
    fn add(&mut self, file: &str, scene: &grouping::Scene) -> usize {
        let event = self.parent.len();
        self.parent.push(event);
        if let Some(prior) = self.files.insert(file.into(), event) {
            self.join(prior, event);
        }
        if let Some(time) = scene.timestamp.filter(|_| !scene.fallback) {
            self.by_time.push((time, event));
        } else {
            self.unknown_time.insert(scene.batch.clone());
        }
        event
    }
    fn finish(&mut self, records: &[Record]) {
        // Missing EXIF must not put two samples from one import in both splits.
        for r in records {
            if self.unknown_time.contains(&r.batch) {
                if let Some(prior) = self.batches.insert(r.batch.clone(), r.event) {
                    self.join(prior, r.event);
                }
            }
        }
        let mut times = std::mem::take(&mut self.by_time);
        times.sort_unstable();
        for pair in times.windows(2) {
            if pair[0].0.abs_diff(pair[1].0) <= 1800 {
                self.join(pair[0].1, pair[1].1);
            }
        }
    }
}

struct Record {
    batch: String,
    event: usize,
    input: Option<[f64; 3]>,
}
fn choices(conn: &Connection, profile: &Profile) -> Result<Vec<Choice>> {
    let mut stmt=conn.prepare(
        "SELECT p.first_id,p.second_id,p.chose_first,p.blind FROM analysis_preferences p
         JOIN available_assets a ON a.asset_id=p.first_id AND a.current_rev=p.first_rev AND a.state='complete'
         JOIN available_assets b ON b.asset_id=p.second_id AND b.current_rev=p.second_rev AND b.state='complete'
         ORDER BY p.first_id,p.second_id")?;
    let mut rows = stmt.query([])?;
    let mut events = Events::default();
    let mut records = Vec::<Record>::new();
    let mut index = HashMap::new();
    let mut pairs = vec![];
    while let Some(row) = rows.next()? {
        let mut ids = vec![];
        for n in 0..=1 {
            let key: String = row.get(n)?;
            if let Some(&i) = index.get(&key) {
                ids.push(i);
                continue;
            }
            let a = current_asset(conn, &key)?;
            let Some(scene) = grouping::scene(conn, &a, profile)? else {
                continue;
            };
            let Some(file) = primary(&a) else { continue };
            let event = events.add(file, &scene);
            index.insert(key, records.len());
            ids.push(records.len());
            records.push(Record {
                batch: scene.batch,
                event,
                input: scene.visual.and_then(|v| v.factors),
            });
        }
        if let [a, b] = ids.as_slice() {
            let (winner, other) = if row.get::<_, bool>(2)? {
                (*a, *b)
            } else {
                (*b, *a)
            };
            events.join(records[winner].event, records[other].event);
            pairs.push((winner, other, row.get::<_, bool>(3)?));
        }
    }
    events.finish(&records);
    // Even a comparison whose thumbnails failed still reserves the entire event.
    let blind_events = pairs
        .iter()
        .filter(|p| p.2)
        .map(|p| events.root(records[p.0].event))
        .collect::<HashSet<_>>();
    Ok(pairs
        .into_iter()
        .filter_map(|(a, b, blind)| {
            let event = events.root(records[a].event);
            if !blind && blind_events.contains(&event) {
                return None;
            }
            Some(Choice {
                event,
                winner: records[a].input?,
                other: records[b].input?,
                blind,
            })
        })
        .collect())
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
        let weights = evaluate(&choices(&tx, profile)?, &mut evaluation);
        let candidate = id();
        evaluation.candidate_id = Some(candidate.clone());
        evaluation.has_models = true;
        let model = Model {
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
        save_receipt(&tx, "train_analysis", op, &request, &model.evaluation)?;
        tx.commit()?;
        Ok(model.evaluation)
    }
}
