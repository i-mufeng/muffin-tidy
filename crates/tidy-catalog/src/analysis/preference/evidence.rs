//! Nonportable weights, exact evidence lifetimes and test-set consumption.
use super::*;

pub(super) fn partition(db: &Connection, graph: &Events, split: &str) -> Result<Vec<Trial>> {
    let mut stmt = db.prepare(
        "SELECT trial_id FROM ai_trials WHERE protocol=? AND split=? AND
        (state='sealed' OR (split='dev' AND state='consumed')) ORDER BY trial_id",
    )?;
    let mut result = vec![];
    for key in stmt.query_map(params![trials::PROTOCOL, split], |r| r.get::<_, String>(0))? {
        let trial = trials::sealed_evidence(db, &key?, graph)?;
        if matches!(trial.state.as_str(), "sealed" | "consumed") {
            result.push(trial);
        }
    }
    Ok(result)
}

pub(super) fn registered(db: &Connection, graph: &Events) -> Result<BTreeMap<String, i64>> {
    let mut seals = BTreeMap::new();
    for trial in partition(db, graph, "test")? {
        let seal = db.query_row(
            "SELECT change_seq FROM ai_trials WHERE trial_id=?",
            [&trial.trial_id],
            |r| r.get(0),
        )?;
        seals.insert(trial.trial_id, seal);
    }
    Ok(seals)
}

pub(super) fn counts(db: &Connection, trials: &[Trial]) -> Result<(usize, usize, usize, usize)> {
    let mut all = 0;
    let mut compressed = 0;
    let mut events = HashSet::new();
    let mut large = HashSet::new();
    let mut stmt = db.prepare_cached(
        "SELECT 1 FROM ai_gold WHERE trial_id=? AND group_id=? AND status='choose'",
    )?;
    for t in trials {
        for g in &t.groups {
            if stmt.exists(params![t.trial_id, g.group_id])? {
                events.insert(&g.event_id);
                all += 1;
                if g.members.len() > 4 {
                    large.insert(&g.event_id);
                    compressed += 1;
                }
            }
        }
    }
    Ok((all, events.len(), compressed, large.len()))
}

pub(super) fn references(
    db: &Connection,
    trials: &[Trial],
    deps: &mut BTreeMap<String, i64>,
) -> Result<Vec<evaluation::ReferenceGroup>> {
    let mut refs = vec![];
    for t in trials {
        let seal = db.query_row(
            "SELECT change_seq FROM ai_trials WHERE trial_id=?",
            [&t.trial_id],
            |r| r.get(0),
        )?;
        ensure!(
            deps.insert(t.trial_id.clone(), seal).is_none(),
            "试验用途交叉"
        );
        refs.extend(trials::references(db, t)?);
    }
    Ok(refs)
}

pub(super) fn generation(db: &Connection) -> Result<i64> {
    Ok(db.query_row(
        "SELECT rank_generation FROM ai_policy WHERE singleton=1",
        [],
        |r| r.get(0),
    )?)
}

pub(super) struct Baseline {
    pub key: String,
    pub active: Option<(Artifact, String)>,
    pub weights: Option<[f64; 3]>,
}
impl Baseline {
    pub fn name(&self) -> &'static str {
        if let Some((a, _)) = &self.active {
            a.branch()
        } else if self.key == "other-s03" {
            "other_s03"
        } else if self.weights.is_some() {
            "s03"
        } else {
            "fixed"
        }
    }
}
pub(super) fn baseline(db: &Connection, graph: &Events) -> Result<Baseline> {
    let active = load(db, graph, true)?;
    if let Some((a, hash)) = &active {
        return Ok(Baseline {
            key: format!("{}:{hash}", a.key),
            active,
            weights: None,
        });
    }
    let (e, weights) = ranking::model(db, &Profile::default())?;
    let key = if weights.is_none()
        && db
            .prepare("SELECT 1 FROM analysis_models WHERE active=1 AND trained_seq>=0")?
            .exists([])?
    {
        "other-s03".into()
    } else if weights.is_some() {
        digest(&serde_json::to_vec(&("s03", e.candidate_id, weights))?)
    } else {
        "fixed".into()
    };
    Ok(Baseline {
        key,
        active: None,
        weights,
    })
}

pub(super) fn load(
    db: &Connection,
    graph: &Events,
    active: bool,
) -> Result<Option<(Artifact, String)>> {
    let row=db.query_row("SELECT r.model_key,r.dataset_digest,r.report_digest,a.payload,l.instance_epoch
        FROM ai_model_runs r JOIN preference_artifacts a USING(model_key) CROSS JOIN library l
        WHERE r.active=? AND r.revocation_reason IS NULL AND r.contract_rev=? ORDER BY r.rowid DESC LIMIT 1",
        params![active,VERSION],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,Vec<u8>>(3)?,r.get::<_,String>(4)?))).optional()?;
    let Some((key, data, hash, bytes, epoch)) = row else {
        return Ok(None);
    };
    let Ok(a) = serde_json::from_slice::<Artifact>(&bytes) else {
        return Ok(None);
    };
    if a.key != key
        || a.epoch != epoch
        || a.protocol != validation::PROTOCOL
        || data != a.model.data_digest
        || digest(&bytes) != hash
        || !a.model.valid()
        || a.model.contract.is_some() != a.control.is_some()
        || a.control
            .as_ref()
            .is_some_and(|m| !m.valid() || m.contract.is_some())
        || (active && !a.eligible())
    {
        return Ok(None);
    }
    let mut stmt=db.prepare_cached("SELECT 1 FROM ai_trials WHERE trial_id=? AND change_seq=? AND protocol=? AND
        ((split='train' AND state='sealed') OR (split='dev' AND state IN ('sealed','consumed')) OR (split='test' AND state='consumed'))")?;
    for (trial, seal) in &a.deps {
        if !stmt.exists(params![trial, seal, trials::PROTOCOL])?
            || !matches!(
                trials::sealed_evidence(db, trial, graph)?.state.as_str(),
                "sealed" | "consumed"
            )
        {
            return Ok(None);
        }
    }
    if !a.holdout.is_empty() {
        let now = registered(db, graph)?;
        if a.holdout.iter().any(|(k, v)| now.get(k) != Some(v)) {
            return Ok(None);
        }
    }
    Ok(Some((a, hash)))
}

pub(super) fn checked(
    db: &Connection,
    graph: &Events,
    gate: &Gate,
    active: bool,
) -> Result<Artifact> {
    ensure!(seq(db)? == gate.seq, "请刷新过期视图");
    let (a, hash) = load(db, graph, active)?.context("偏好证据已变化，请重新评估")?;
    ensure!(
        a.key == gate.model_key && gate.report_digest == hash,
        "候选或报告已更换"
    );
    if !active {
        ensure!(!settings(db)?.0, "分析已暂停");
        ensure!(
            a.rank_generation == generation(db)? && a.comparator == baseline(db, graph)?.key,
            "主对照已变更，请重新拟合"
        );
    }
    Ok(a)
}

/// Replace only the inactive candidate. Aggregate historical evidence travels
/// in snapshots. Payloads, individual details and activation authority do not.
pub(super) fn store(db: &Connection, a: &Artifact) -> Result<()> {
    let bytes = serde_json::to_vec(a)?;
    let hash = digest(&bytes);
    db.execute("DELETE FROM ai_model_runs WHERE active=0", [])?;
    db.execute(
        "INSERT INTO ai_model_runs VALUES(?,?,?,?,0,NULL)",
        params![a.key, VERSION, a.model.data_digest, hash],
    )?;
    db.execute(
        "INSERT INTO preference_artifacts VALUES(?,?)",
        params![a.key, bytes],
    )?;
    let r = a.test.as_ref().unwrap_or(&a.dev);
    let summary = serde_json::json!({"protocol":a.protocol,"algorithm":a.model.algorithm,
        "branch":a.branch(),"baseline":a.source,"training":a.stats,"lambda":a.model.lambda,
        "test":a.test.is_some(),"groups":r.personal.groups,"events":r.personal.events,
        "hit4":r.personal.compressed_hit_at_four,"top1":r.personal.end_to_end_top1,
        "paired":r.paired,"coverage":r.coverage,"required_missed":r.personal.required_missed,
        "unscored":r.personal.unscored,"split":r.personal.split,"fallbacks":r.personal.fallbacks,
        "eligible":a.eligible(),"report_digest":hash,"comparator":a.comparator,"model_digest":a.model.model_digest,
        "feature_contract":a.model.contract,"profile":Profile::default(),"dataset_digest":a.model.data_digest,
        "dev_digest":a.model.dev_digest,"conditional":r.personal.conditional_top1,"vs_technical":r.vs_technical,
        "requests":0,"estimated_micros":0});
    db.execute(
        "INSERT INTO ai_history VALUES(?,?,?)",
        params![id(), VERSION, summary.to_string()],
    )?;
    bump(db)?;
    Ok(())
}

pub(super) fn forget(db: &Connection) -> Result<()> {
    // Preserve only the evidence that these events can no longer be allocated.
    // Old S03 pairs need tombstones too, including versions not currently live.
    db.execute("INSERT OR IGNORE INTO ai_exposures
        SELECT first_id,first_rev,?,exposure_seq+1,'legacy' FROM analysis_preferences CROSS JOIN ai_clear_history
        UNION SELECT second_id,second_rev,?,exposure_seq+1,'legacy' FROM analysis_preferences CROSS JOIN ai_clear_history",
        params![seq(db)?,seq(db)?])?;
    if db.changes() > 0 {
        db.execute(
            "UPDATE ai_clear_history SET exposure_seq=exposure_seq+1",
            [],
        )?;
    }
    db.execute_batch("DELETE FROM analysis_models;
        DELETE FROM ai_model_runs;
        DELETE FROM analysis_preferences;
        DELETE FROM ai_choices;
        DELETE FROM ai_gold;
        DELETE FROM ai_history WHERE protocol LIKE 'vision-%' OR protocol LIKE 'personal-%';
        DELETE FROM operation_receipts WHERE kind IN ('train_analysis','trial_choice','review_analysis','preference_activate','preference_rollback');
        UPDATE ai_trials SET state='withdrawn';
        UPDATE ai_policy SET rank_generation=rank_generation+1;")?;
    Ok(())
}
