//! A library-local challenger. Neither cloud verdicts nor ordinary decisions
//! are training labels. The only portable output is a descriptive summary.
use super::*;
use personal::{Model, Stats};
use semantic::Features;
use std::collections::BTreeMap;
use trials::{Events, Trial};
use validation::Report;
mod evidence;
mod inference;
use evidence::*;
pub(super) use inference::apply_active;

const VERSION: &str = "personal-v1/cpu-luma-1/events-1/static/local-only/fallback-rules/shadow65";
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Gate {
    pub seq: i64,
    pub model_key: String,
    pub report_digest: String,
}
#[derive(Clone, Debug, Serialize)]
pub struct Run {
    pub model_key: String,
    pub report_digest: String,
    pub branch: String,
    pub baseline: String,
    pub stats: Stats,
    pub lambda: f64,
    pub dev_error: f64,
    pub dev_missing: usize,
    pub dev: Report,
    pub test: Option<Report>,
    pub eligible: bool,
    pub current: bool,
    pub update_available: bool,
    pub reason: Option<String>,
}
#[derive(Clone, Debug, Serialize)]
pub struct Status {
    pub seq: i64,
    pub paused: bool,
    pub source: String,
    pub training: Stats,
    pub dev_groups: usize,
    pub test_groups: usize,
    pub test_events: usize,
    pub compressed_groups: usize,
    pub compressed_events: usize,
    pub active: Option<Run>,
    pub candidate: Option<Run>,
}

#[derive(Serialize, Deserialize)]
struct Artifact {
    key: String,
    epoch: String,
    protocol: String,
    rank_generation: i64,
    source: String,
    comparator: String,
    model: Model,
    control: Option<Model>,
    holdout: BTreeMap<String, i64>,
    stats: Stats,
    deps: BTreeMap<String, i64>,
    dev: Report,
    test: Option<Report>,
    trained: i64,
}
impl Artifact {
    fn eligible(&self) -> bool {
        self.test.as_ref().is_some_and(|r| r.eligible)
    }
    fn branch(&self) -> &'static str {
        if self.model.contract.is_some() {
            "semantic"
        } else {
            "technical"
        }
    }
    fn summary(self, db: &Connection, hash: String, current: bool) -> Result<Run> {
        let update_available = db.prepare("SELECT 1 FROM ai_trials t JOIN ai_choices c USING(trial_id)
            WHERE t.split='train' AND t.state='sealed' AND t.change_seq>? AND c.winner IS NOT NULL LIMIT 1")?.exists([self.trained])?;
        let reason = if !current {
            Some("当前排序已变化，请重新拟合".into())
        } else if self.test.is_none() {
            Some("仅开发集报告，尚未通过独立测试".into())
        } else if !self.eligible() {
            Some("独立测试未达到启用门槛".into())
        } else {
            None
        };
        Ok(Run {
            current,
            eligible: current && self.eligible(),
            branch: self.branch().into(),
            model_key: self.key,
            report_digest: hash,
            baseline: self.source,
            stats: self.stats,
            lambda: self.model.lambda,
            dev_error: self.model.dev_error,
            dev_missing: self.model.dev_missing,
            dev: self.dev,
            test: self.test,
            update_available,
            reason,
        })
    }
}

/// The CPU-intensive optimizer can run outside the desktop registry lock.
/// Inputs and fitted weights never cross the native IPC boundary.
pub struct Training {
    epoch: String,
    seq: i64,
    fence: i64,
    data: personal::Dataset,
    dev: Vec<personal::DevGroup>,
    dev_refs: Vec<evaluation::ReferenceGroup>,
    deps: BTreeMap<String, i64>,
    source: String,
    comparator: String,
    generation: i64,
}
pub struct Fitted {
    job: Training,
    model: Model,
    control: Option<Model>,
}
impl Training {
    pub fn fit(self, cancelled: impl Fn() -> bool) -> Result<Fitted> {
        let model = personal::fit(&self.data, &self.dev, &cancelled)?;
        let control = personal::control(&self.data, &self.dev, &cancelled)?;
        Ok(Fitted {
            job: self,
            model,
            control,
        })
    }
}

pub(super) fn revalidate(db: &Connection, graph: &Events) -> Result<()> {
    for active in [true, false] {
        if db
            .prepare_cached(
                "SELECT 1 FROM ai_model_runs WHERE active=? AND revocation_reason IS NULL",
            )?
            .exists([active])?
            && load(db, graph, active)?.is_none()
        {
            db.execute("UPDATE ai_model_runs SET active=0,revocation_reason='evidence' WHERE active=? AND revocation_reason IS NULL",[active])?;
            if active {
                db.execute("UPDATE ai_policy SET rank_generation=rank_generation+1", [])?;
                ranking::fence_work(db)?;
            }
        }
    }
    Ok(())
}
impl Catalog {
    pub fn preference_status(&self) -> Result<Status> {
        self.check_roots()?;
        let tx = self.conn.unchecked_transaction()?;
        let graph = Events::for_preference_read(&tx)?;
        let training = personal::collect(&tx, &graph, &Profile::default(), None)?.stats;
        let dev = partition(&tx, &graph, "dev")?;
        let test = partition(&tx, &graph, "test")?;
        let (test_groups, test_events, compressed_groups, compressed_events) = counts(&tx, &test)?;
        let mut status = Status {
            seq: seq(&tx)?,
            paused: settings(&tx)?.0,
            training,
            dev_groups: counts(&tx, &dev)?.0,
            test_groups,
            test_events,
            compressed_groups,
            compressed_events,
            source: "fixed".into(),
            active: None,
            candidate: None,
        };
        let base = baseline(&tx, &graph)?;
        status.source = base.name().into();
        if let Some((a, hash)) = base.active {
            status.active = Some(a.summary(&tx, hash, true)?);
        }
        if let Some((a, hash)) = load(&tx, &graph, false)? {
            let current = a.comparator == base.key && a.rank_generation == generation(&tx)?;
            status.candidate = Some(a.summary(&tx, hash, current)?);
        }
        Ok(status)
    }

    /// Schedule analysis from membership only. Do not fetch a test label,
    /// even indirectly, while selecting the inputs for a prospective model.
    pub fn preference_inputs(&self, test: bool) -> Result<Vec<Asset>> {
        self.check_roots()?;
        let tx = self.conn.unchecked_transaction()?;
        let graph = Events::for_preference_read(&tx)?;
        let mut assets = if test {
            vec![]
        } else {
            personal::training_assets(&tx, &graph)?
        };
        for t in partition(&tx, &graph, if test { "test" } else { "dev" })? {
            for m in t.groups.iter().flat_map(|g| &g.members) {
                assets.push(current_asset(&tx, &m.asset_id)?);
            }
        }
        assets.sort_by(|a, b| a.asset_id.cmp(&b.asset_id));
        assets.dedup_by(|a, b| a.asset_id == b.asset_id);
        for asset in &mut assets {
            asset.decision.clear();
            asset.rating = 0;
            asset.favorite = false;
        }
        Ok(assets)
    }

    pub fn preference_prepare(
        &self,
        expected: i64,
        features: Option<&Features>,
    ) -> Result<Training> {
        self.check_roots()?;
        let tx = self.conn.unchecked_transaction()?;
        let (paused, fence) = settings(&tx)?;
        ensure!(!paused && seq(&tx)? == expected, "请恢复分析并刷新图库");
        let graph = Events::collect(&tx, &[])?;
        let profile = Profile::default();
        let data = personal::collect(&tx, &graph, &profile, features)?;
        ensure!(
            data.stats.need_events == 0 && data.stats.need_pairs == 0,
            "有效训练样本还差 {} 个独立事件、{} 对，缺少特征 {} 对",
            data.stats.need_events,
            data.stats.need_pairs,
            data.stats.missing_pairs
        );
        let trials = partition(&tx, &graph, "dev")?;
        let mut deps = data.dependencies.clone();
        let dev_refs = references(&tx, &trials, &mut deps)?;
        let dev = personal::dev_groups(&tx, &profile, features, &dev_refs)?;
        let base = baseline(&tx, &graph)?;
        ensure!(
            base.name() != "other_s03",
            "当前启用的旧版排序不使用 CPU 规则。请先明确回滚，再重新拟合"
        );
        Ok(Training {
            epoch: self.epoch.clone(),
            seq: expected,
            fence,
            data,
            dev,
            dev_refs,
            deps,
            source: base.name().into(),
            comparator: base.key,
            generation: generation(&tx)?,
        })
    }

    pub fn preference_finish(
        &mut self,
        fitted: Fitted,
        features: Option<&Features>,
        cancelled: impl Fn() -> bool,
    ) -> Result<Status> {
        let Fitted {
            job,
            model,
            control,
        } = fitted;
        self.check_roots()?;
        let tx = self.conn.transaction()?;
        ensure!(
            !cancelled()
                && job.epoch == self.epoch
                && seq(&tx)? == job.seq
                && settings(&tx)? == (false, job.fence)
                && generation(&tx)? == job.generation,
            "训练任务已过期或已取消"
        );
        let graph = Events::collect(&tx, &[])?;
        let base = baseline(&tx, &graph)?;
        ensure!(
            base.key == job.comparator && model.valid(),
            "训练依据已变化"
        );
        let training_features = features.filter(|_| model.contract.is_some());
        let data = personal::collect(&tx, &graph, &Profile::default(), training_features)?;
        let dev = personal::dev_groups(&tx, &Profile::default(), training_features, &job.dev_refs)?;
        ensure!(
            digest(&serde_json::to_vec(&dev)?) == model.dev_digest,
            "开发集特征已变化"
        );
        ensure!(data.digest == job.data.digest, "训练数据已更新");
        let trials = partition(&tx, &graph, "dev")?;
        let arms = inference::predict(
            &tx,
            &trials,
            &base,
            &model,
            control.as_ref(),
            features,
            &cancelled,
        )?;
        let dev = arms.report(&job.dev_refs)?;
        let artifact = Artifact {
            key: id(),
            protocol: validation::PROTOCOL.into(),
            epoch: job.epoch,
            rank_generation: job.generation,
            source: job.source,
            comparator: job.comparator,
            model,
            control,
            holdout: registered(&tx, &graph)?,
            stats: data.stats,
            deps: job.deps,
            dev,
            test: None,
            trained: job.seq,
        };
        // Revealing development results also ends blind corrections.
        let assets = trials
            .iter()
            .flat_map(|t| &t.groups)
            .flat_map(|g| &g.members)
            .map(|m| current_asset(&tx, &m.asset_id))
            .collect::<Result<Vec<_>>>()?;
        trials::reveal(&tx, &assets)?;
        store(&tx, &artifact)?;
        ensure!(!cancelled(), "训练已停止");
        tx.commit()?;
        self.preference_status()
    }
    pub fn preference_fit(
        &mut self,
        expected: i64,
        features: Option<&Features>,
        cancelled: impl Fn() -> bool,
    ) -> Result<Status> {
        let fitted = self
            .preference_prepare(expected, features)?
            .fit(&cancelled)?;
        self.preference_finish(fitted, features, cancelled)
    }

    /// Test all fresh sealed static events together. No passing subsets,
    /// rejected arms or partial results can be queried during this transaction.
    pub fn preference_test(
        &mut self,
        gate: &Gate,
        features: Option<&Features>,
        cancelled: impl Fn() -> bool,
    ) -> Result<Status> {
        self.check_roots()?;
        let tx = self.conn.transaction()?;
        let graph = Events::collect(&tx, &[])?;
        let mut artifact = checked(&tx, &graph, gate, false)?;
        ensure!(artifact.test.is_none(), "此候选已完成独立测试");
        let test = partition(&tx, &graph, "test")?;
        let (_, _, groups, events) = counts(&tx, &test)?;
        ensure!(
            groups >= validation::MIN_GROUPS && events >= validation::MIN_EVENTS,
            "压缩测试组要求至少 100 组、30 个独立事件，目前 {groups} 组、{events} 个事件"
        );
        let base = baseline(&tx, &graph)?;
        let arms = inference::predict(
            &tx,
            &test,
            &base,
            &artifact.model,
            artifact.control.as_ref(),
            features,
            &cancelled,
        )?;
        ensure!(!cancelled(), "评估已取消");
        let refs = references(&tx, &test, &mut artifact.deps)?;
        artifact.test = Some(arms.report(&refs)?);
        artifact.holdout.clear();
        for trial in &test {
            ensure!(tx.execute("UPDATE ai_trials SET state='consumed' WHERE trial_id=? AND split='test' AND state='sealed'",[&trial.trial_id])?==1,"测试事件已使用");
        }
        store(&tx, &artifact)?;
        ensure!(!cancelled(), "评估已取消");
        tx.commit()?;
        self.preference_status()
    }

    pub fn preference_activate(&mut self, op: &str, gate: &Gate) -> Result<Status> {
        self.preference_change(op, gate, "preference_activate")
    }
    pub fn preference_rollback(&mut self, op: &str, gate: &Gate) -> Result<Status> {
        self.preference_change(op, gate, "preference_rollback")
    }
    pub fn preference_forget(&mut self, op: &str, expected: i64) -> Result<Status> {
        self.preference_change(
            op,
            &Gate {
                seq: expected,
                model_key: String::new(),
                report_digest: String::new(),
            },
            "preference_forget",
        )
    }

    fn preference_change(&mut self, op: &str, gate: &Gate, action: &str) -> Result<Status> {
        self.check_roots()?;
        let tx = self.conn.transaction()?;
        if receipt::<i64>(&tx, action, op, gate)?.is_none() {
            ensure!(gate.seq == seq(&tx)?, "图库视图已变化，请重新加载");
            if action == "preference_forget" {
                forget(&tx)?;
            } else {
                let rollback = action == "preference_rollback";
                let candidate = checked(&tx, &Events::collect(&tx, &[])?, gate, rollback)?;
                ensure!(candidate.eligible(), "独立评估未通过，不能启用");
                trials::reset_models(&tx, false)?;
                tx.execute("UPDATE analysis_models SET active=0", [])?;
                if !rollback {
                    ensure!(tx.execute("UPDATE ai_model_runs SET active=1 WHERE model_key=? AND revocation_reason IS NULL",[&gate.model_key])?==1,"报告失效");
                }
            }
            ranking::fence_work(&tx)?;
            let at = bump(&tx)?;
            save_receipt(&tx, action, op, gate, &at)?;
        }
        tx.commit()?;
        self.preference_status()
    }
}
