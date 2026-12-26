use super::*;
use evaluation::{Prediction, ReferenceGroup};
use grouping::{Group, Row, group_rows};

fn score(row: &Row, model: &Model, features: Option<&Features>) -> Option<f64> {
    let f = row.scene.as_ref()?.visual.as_ref()?.factors?;
    let v = features.and_then(|set| set.get(primary(&row.card.asset)?));
    model.score(f, v)
}

fn apply(rows: &mut [Row], group: &Group, model: &Model, features: Option<&Features>) -> bool {
    let mut scores = vec![];
    for &i in &group.indices {
        if rows[i].card.score.is_none() {
            continue;
        }
        let Some(s) = score(&rows[i], model, features) else {
            return false;
        };
        scores.push((i, s));
    }
    for (i, s) in scores {
        let card = &mut rows[i].card;
        card.score = Some(s);
        card.reason = format!("个人审美 · {}", card.reason);
    }
    true
}

fn active(db: &Connection) -> Result<Option<Model>> {
    if !db
        .prepare_cached("SELECT 1 FROM ai_model_runs WHERE active=1 AND revocation_reason IS NULL")?
        .exists([])?
    {
        return Ok(None);
    }
    Ok(load(db, &Events::collect(db, &[])?, true)?.map(|(a, _)| a.model))
}

pub(in crate::analysis) fn apply_active(
    db: &Connection,
    profile: &Profile,
    rows: &mut [Row],
    groups: &[Group],
) -> Result<bool> {
    if *profile != Profile::default() {
        return Ok(false);
    }
    let Some(model) = active(db)? else {
        return Ok(false);
    };
    if model.contract.is_some() {
        return Ok(false);
    }
    for group in groups {
        apply(rows, group, &model, None);
    }
    Ok(true)
}

impl Catalog {
    /// A semantic model is usable only with the exact pack/provider used to
    /// evaluate it. It never writes scores or vectors into the shared library.
    pub fn preference_contract(&self) -> Result<Option<String>> {
        self.check_roots()?;
        Ok(active(&self.conn)?.and_then(|m| m.contract))
    }

    /// Apply a previously enabled semantic model to a fresh native projection
    /// of the visible group. Explicit selections and pins take precedence.
    pub fn preference_project(
        &self,
        view: &mut shortlist::CandidateGroup,
        features: &Features,
    ) -> Result<bool> {
        self.check_roots()?;
        let Some(model) = active(&self.conn)? else {
            return Ok(false);
        };
        if model.contract.is_none()
            || view
                .members
                .iter()
                .any(|m| m.selection.as_deref() == Some("人工选择"))
        {
            return Ok(false);
        }
        let tx = self.conn.unchecked_transaction()?;
        let mut seen = HashSet::new();
        for m in &view.members {
            ensure!(
                seen.insert(&m.asset.asset_id) && current_asset(&tx, &m.asset.asset_id)? == m.asset,
                "候选资产已更新，请刷新"
            );
        }
        trials::reveal(&tx, view.members.iter().map(|m| &m.asset))?;
        let mut ranked = view.members.clone();
        for m in &mut ranked {
            m.selection = None;
            if m.excluded.is_some() || m.score.is_none() {
                continue;
            }
            let Some(x) = grouping::scene(&self.conn, &m.asset, &Profile::default())?
                .and_then(|s| s.visual)
                .and_then(|v| v.factors)
            else {
                return Ok(false);
            };
            let Some(value) = model.score(x, semantic::still_id(m).and_then(|id| features.get(id)))
            else {
                return Ok(false);
            };
            m.score = Some(value);
            m.reason = format!("个人审美 · {}", m.reason);
        }
        ranked.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.asset.capture_time.cmp(&b.asset.capture_time))
                .then_with(|| a.asset.asset_id.cmp(&b.asset.asset_id))
        });
        let (picks, hint, priority) =
            shortlist::select(&mut ranked, view.pinned_id.as_deref(), true);
        tx.commit()?;
        view.members = ranked;
        view.candidates = picks;
        view.review_hint = hint;
        view.priority = priority;
        Ok(true)
    }
}

pub(super) struct Arms {
    fixed: Vec<Prediction>,
    current: Vec<Prediction>,
    personal: Vec<Prediction>,
    control: Option<Vec<Prediction>>,
}
impl Arms {
    pub fn report(self, refs: &[ReferenceGroup]) -> Result<Report> {
        let mut report = validation::compare(refs, &self.fixed, &self.current, &self.personal)?;
        if let Some(mut control) = self.control {
            // The semantic ablation attributes zero gain to fallback groups.
            for (base, candidate) in control.iter_mut().zip(&self.personal) {
                ensure!(base.group_id == candidate.group_id, "消融组边界不一致");
                if candidate.fallback {
                    *base = candidate.clone();
                }
            }
            let diff = validation::compare(refs, &self.fixed, &control, &self.personal)?.paired;
            if diff.lower.is_none_or(|x| x <= 0.)
                || !self
                    .personal
                    .iter()
                    .any(|p| !p.fallback && p.winner.is_some())
            {
                report.eligible = false;
                report
                    .reasons
                    .push("语义特征相对于同样本技术修正的首选增益尚未证实".into());
            }
            report.vs_technical = Some(diff);
        }
        Ok(report)
    }
}

fn evaluate_arm(
    db: &Connection,
    assets: &[Asset],
    weights: Option<[f64; 3]>,
    model: Option<&Model>,
    features: Option<&Features>,
) -> Result<Vec<Prediction>> {
    let (mut rows, groups) = group_rows(db, assets.to_vec(), &Profile::default(), weights, false)?;
    let mut result = vec![];
    for g in groups {
        let fallback = model.is_some_and(|m| !apply(&mut rows, &g, m, features));
        let view = shortlist::project(&rows, g, weights.is_some() || model.is_some() && !fallback)?;
        let mut prediction = shortlist::predictions(&[view]).remove(0);
        prediction.fallback = fallback;
        result.push(prediction);
    }
    Ok(result)
}

pub(super) fn predict(
    db: &Connection,
    trials: &[Trial],
    base: &Baseline,
    model: &Model,
    control: Option<&Model>,
    features: Option<&Features>,
    cancelled: &impl Fn() -> bool,
) -> Result<Arms> {
    let current = base.active.as_ref().map(|(a, _)| &a.model);
    for contract in [
        model.contract.as_deref(),
        current.and_then(|m| m.contract.as_deref()),
    ]
    .into_iter()
    .flatten()
    {
        ensure!(
            features.is_some_and(
                |map| !map.is_empty() && map.values().all(|v| v.contract() == contract)
            ),
            "缺少同一执行后端和版本的特征，请核对语义包和主对照"
        );
    }
    // The predictor sees an unordered pool, no gold group IDs, pins or decisions.
    let mut assets = vec![];
    for m in trials
        .iter()
        .flat_map(|t| &t.groups)
        .flat_map(|g| &g.members)
    {
        ensure!(!cancelled(), "评估已取消");
        let mut asset = current_asset(db, &m.asset_id)?;
        asset.decision.clear();
        assets.push(asset);
    }
    assets.sort_by(|a, b| a.asset_id.cmp(&b.asset_id));
    let fixed = evaluate_arm(db, &assets, None, None, None)?;
    ensure!(!cancelled(), "评估已取消");
    let current = if current.is_none() && base.weights.is_none() {
        fixed.clone()
    } else {
        evaluate_arm(db, &assets, base.weights, current, features)?
    };
    ensure!(!cancelled(), "评估已取消");
    let personal = evaluate_arm(db, &assets, None, Some(model), features)?;
    let control = control
        .map(|m| evaluate_arm(db, &assets, None, Some(m), None))
        .transpose()?;
    Ok(Arms {
        control,
        fixed,
        current,
        personal,
    })
}
