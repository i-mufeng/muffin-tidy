//! Single-use dispatch capability. The host serializes review_claim and
//! handing an immutable body to its transport with the cancellation gate.
//! No lock or transaction here spans network I/O.
use super::*;
use ledger::{
    PRICE_REV, accept, accepted_group, advance_clock, charge_state, check_dispatch, day, deadline,
    expire, next_seq, pause, release, request_status, revoke, summary,
};
use rusqlite::TransactionBehavior::Immediate;

fn lookup(db: &Connection, plan: &str, request: &str) -> Result<RequestStatus> {
    Ok(db.query_row(
        "SELECT plan_id,request_no,request_id,expected_version,state,reason_code FROM ai_requests
 WHERE plan_id=? AND request_id=?",
        params![plan, request],
        request_status,
    )?)
}

fn finish_plan(db: &Connection, plan: &str) -> Result<()> {
    db.execute(
        "UPDATE ai_plans SET state='complete',state_version=state_version+1
 WHERE plan_id=?1 AND state='confirmed' AND NOT EXISTS
 (SELECT 1 FROM ai_requests WHERE plan_id=?1 AND state IN ('reserved','sending'))",
        [plan],
    )?;
    Ok(())
}

fn check_plan(db: &Connection, plan: &Plan, now: i64) -> Result<()> {
    plan.check_current(db)?;
    ensure!(
        now >= plan.created
            && db
                .prepare(
                    "SELECT 1 FROM ai_plans WHERE plan_id=? AND instance_epoch=? AND plan_digest=?
 AND session_digest=? AND review_generation=? AND state='confirmed' AND expires_at>?"
                )?
                .exists(params![
                    plan.plan_id,
                    plan.epoch,
                    plan.digest,
                    plan.session_digest,
                    plan.generation,
                    now
                ])?,
        "计划已终止或过期"
    );
    Ok(())
}

fn reserve(db: &Connection, plan: &Plan, now: i64) -> Result<()> {
    let sends = plan
        .requests
        .iter()
        .filter(|r| r.group.mode == Mode::Send)
        .count() as i64;
    let today = day(now)?;
    if sends > 0 {
        check_dispatch(db, now)?;
        let budget = summary(db, now)?;
        ensure!(
            plan.total_micros <= budget.limits.batch_micros
                && plan.total_micros <= budget.remaining_micros
                && sends <= budget.remaining_count,
            "超出本批、当日金额或请求次数限额"
        );
    }
    db.execute(
        "INSERT INTO ai_plans VALUES(?,?,?,?,?,'confirmed',1,?,NULL,NULL)",
        params![
            plan.plan_id,
            plan.epoch,
            plan.digest,
            plan.session_digest,
            plan.generation,
            deadline(now)?
        ],
    )?;
    for (n, r) in plan.requests.iter().enumerate() {
        let g = &r.group;
        let (mode, state) = match g.mode {
            Mode::LocalOnly => ("local_only", "local"),
            Mode::CacheOnly => {
                let valid = accepted_group(
                    db,
                    g,
                    g.cache_digest.as_ref().context("缓存摘要不存在")?,
                    now,
                )?;
                ("cache_only", if valid { "cached" } else { "stale" })
            }
            Mode::Send => {
                ensure!(!db.prepare("SELECT 1 FROM ai_charges WHERE intent_key=? AND state IN ('reserved','dispatching','unknown')")?
         .exists([&r.intent_key])?,"同一意图已有待发、在途或待核账任务，请查看任务中心");
                db.execute(
                    "INSERT INTO ai_charges VALUES(?,?,?,?,?,?,NULL,?,NULL,NULL,?,'reserved')",
                    params![
                        id(),
                        plan.plan_id,
                        n,
                        r.intent_key,
                        today,
                        r.reserved_micros,
                        PRICE_REV,
                        next_seq(db)?
                    ],
                )?;
                ("send", "reserved")
            }
        };
        db.execute(
            "INSERT INTO ai_requests VALUES(?,?,?,?,1,?,?,NULL)",
            params![r.request_id, plan.plan_id, n, r.intent_key, mode, state],
        )?;
    }
    finish_plan(db, &plan.plan_id)
}

impl Catalog {
    pub fn review_confirm(&mut self, op: &str, session: &str, plan: &Plan, now: i64) -> Result<()> {
        self.check_roots()?;
        plan.check_seal(session)?;
        let tx = self.conn.transaction_with_behavior(Immediate)?;
        let kind = "review_confirm";
        let arg = (&plan.plan_id, &plan.digest);
        if receipt::<()>(&tx, kind, op, &arg)?.is_some() {
            return Ok(());
        }
        plan.check_current(&tx)?;
        ensure!(plan.created <= now && now < plan.expires_at, "预演已过期");
        expire(&tx, now)?;
        plan.reveal(&tx)?;
        reserve(&tx, plan, now)?;
        save_receipt(&tx, kind, op, &arg, &())?;
        tx.commit()?;
        Ok(())
    }

    /// A replay always returns None, even if the original receipt predates
    /// a crash. An old operation ID can never mint another transport grant.
    #[allow(clippy::too_many_arguments)] // Require each gate input explicitly at the IPC boundary.
    pub fn review_claim(
        &mut self,
        op: &str,
        session: &str,
        plan: &Plan,
        request_id: &str,
        version: i64,
        cache_digest: Option<&str>,
        now: i64,
    ) -> Result<Option<Claim>> {
        self.check_roots()?;
        plan.check_seal(session)?;
        let tx = self.conn.transaction_with_behavior(Immediate)?;
        let kind = "review_claim";
        let arg = (
            &plan.plan_id,
            &plan.digest,
            request_id,
            version,
            cache_digest,
        );
        if receipt::<()>(&tx, kind, op, &arg)?.is_some() {
            return Ok(None);
        }
        let before = lookup(&tx, &plan.plan_id, request_id)?;
        let r = plan
            .requests
            .get(before.request_no as usize)
            .context("未找到请求")?;
        ensure!(r.request_id == request_id, "请求不属于此计划");
        let mut grant = None;
        if before.state == "reserved" {
            ensure!(
                before.version == version && r.group.mode == Mode::Send,
                "请求版本已变化"
            );
            if check_plan(&tx, plan, now).is_err() || check_dispatch(&tx, now).is_err() {
                revoke(&tx, Some(&plan.plan_id), None, "stale", now)?;
            } else if let Some(payload) = cache_digest.filter(|_| !r.group.refresh) {
                // The host found a late hit. If that receipt refers to a
                // different scope, stop here rather than issuing a new grant.
                if accepted_group(&tx, &r.group, payload, now)? {
                    release(&tx, request_id, "cache_hit", "cached")?;
                } else {
                    release(&tx, request_id, "stale", "stale")?;
                }
                finish_plan(&tx, &plan.plan_id)?;
            } else {
                ensure!(
                    !tx.prepare("SELECT 1 FROM ai_charges WHERE state='dispatching'")?
                        .exists([])?,
                    "本库另有请求正在复评"
                );
                let attempt:String=tx.query_row("SELECT attempt_id FROM ai_charges WHERE plan_id=? AND request_no=? AND intent_key=? AND budget_day=?
         AND reserved_micros=? AND state='reserved' AND price_rev=?",params![plan.plan_id,before.request_no,r.intent_key,day(now)?,r.reserved_micros,PRICE_REV],|r|r.get(0))?;
                ensure!(
                    tx.execute(
                        "UPDATE ai_requests SET state='sending',expected_version=expected_version+1
          WHERE request_id=? AND state='reserved' AND expected_version=? AND mode='send'",
                        params![request_id, version]
                    )? == 1,
                    "请求已被认领"
                );
                charge_state(&tx, &attempt, "reserved", "dispatching")?;
                grant = Some(Claim {
                    plan_id: plan.plan_id.clone(),
                    plan_digest: plan.digest.clone(),
                    request_id: request_id.into(),
                    attempt_id: attempt,
                    session_digest: plan.session_digest.clone(),
                });
            }
        }
        save_receipt(&tx, kind, op, &arg, &())?;
        tx.commit()?;
        Ok(grant)
    }

    /// Only the owner of a claim that did not reach transport may use this.
    pub fn review_unsent(&mut self, claim: &Claim, now: i64) -> Result<()> {
        let tx = self.conn.transaction_with_behavior(Immediate)?;
        let before = claim.verify(&tx)?;
        if before.state != "sending" {
            return Ok(());
        }
        charge_state(&tx, &claim.attempt_id, "dispatching", "released")?;
        tx.execute("UPDATE ai_requests SET state='unsent',expected_version=expected_version+1,reason_code='not_delivered' WHERE request_id=?",
      [&claim.request_id])?;
        expire(&tx, now)?;
        finish_plan(&tx, &claim.plan_id)?;
        tx.commit()?;
        Ok(())
    }

    pub fn review_cancel(
        &mut self,
        op: &str,
        plan: &str,
        request: Option<&str>,
        now: i64,
    ) -> Result<()> {
        let kind = "review_cancel";
        let arg = (plan, request);
        let tx = self.conn.transaction_with_behavior(Immediate)?;
        if receipt::<()>(&tx, kind, op, &arg)?.is_some() {
            return Ok(());
        }
        // Revoking a delivered call also stops the rest of its batch.
        // An isolated, still-reserved group can be skipped independently.
        let effective = match request {
            Some(key) if lookup(&tx, plan, key)?.state == "sending" => None,
            _ => request,
        };
        revoke(&tx, Some(plan), effective, "cancelled", now)?;
        finish_plan(&tx, plan)?;
        save_receipt(&tx, kind, op, &arg, &())?;
        tx.commit()?;
        Ok(())
    }

    pub fn review_finish(
        &mut self,
        plan: &Plan,
        claim: &Claim,
        outcome: &Outcome,
        allow: bool,
        now: i64,
    ) -> Result<RequestStatus> {
        self.check_roots()?;
        ensure!(
            plan.plan_id == claim.plan_id
                && plan.digest == claim.plan_digest
                && plan.session_digest == claim.session_digest,
            "计划不匹配"
        );
        let tx = self.conn.transaction_with_behavior(Immediate)?;
        let before = claim.verify(&tx)?;
        if before.state != "sending" {
            return Ok(before);
        }
        let charge: i64 = tx.query_row(
            "SELECT reserved_micros FROM ai_charges WHERE attempt_id=? AND state='dispatching'",
            [&claim.attempt_id],
            |r| r.get(0),
        )?;
        let overrun = settle(&tx, &claim.attempt_id, outcome.usage.as_ref(), charge)?;
        let error = outcome.error.map(|e| e.code());
        let timely = check_plan(&tx, plan, now).is_ok() && advance_clock(&tx, now).is_ok();
        let revoked = !allow || !timely || before.reason.is_some();
        let (state, reason) = if overrun.is_none() {
            ("unknown", Some(error.unwrap_or("missing_usage")))
        } else if revoked {
            ("discarded", Some("cancelled"))
        } else {
            let group = &plan.requests[before.request_no as usize].group;
            match outcome.verdict.as_ref() {
                Some(v)
                    if error.is_none()
                        && group
                            .view_masks()
                            .and_then(|m| v.validate_views(&m))
                            .is_ok() =>
                {
                    if let Some(payload) = outcome
                        .cache_digest
                        .as_ref()
                        .filter(|s| members::valid_digest(s))
                    {
                        accept(&tx, group, payload, now)?;
                    }
                    (
                        if matches!(v, Verdict::Rank { .. }) {
                            "ranked"
                        } else {
                            "abstained"
                        },
                        None,
                    )
                }
                _ => ("invalid", Some(error.unwrap_or("invalid"))),
            }
        };
        ensure!(
            tx.execute(
                "UPDATE ai_requests SET state=?,reason_code=?,expected_version=expected_version+1
      WHERE request_id=? AND state='sending' AND expected_version=?",
                params![state, reason, claim.request_id, before.version]
            )? == 1,
            "请求已被结算"
        );
        finish_plan(&tx, &claim.plan_id)?;
        let stop = match overrun {
            None => Some(error.unwrap_or("unknown")),
            Some(true) => Some("overrun"),
            Some(false) => outcome.error.filter(|e| e.stops()).map(|e| e.code()),
        };
        if let Some(reason) = stop {
            pause(&tx, reason, now)?;
        } else if revoked || outcome.error == Some(Failure::Cancelled) {
            // The native gate can see cancellation before catalog_cancel
            // acquires the registry. Close that race in the billing transaction.
            revoke(&tx, Some(&claim.plan_id), None, "cancelled", now)?;
        }
        let result = lookup(&tx, &claim.plan_id, &claim.request_id)?;
        tx.commit()?;
        Ok(result)
    }
}

impl Claim {
    fn verify(&self, db: &Connection) -> Result<RequestStatus> {
        ensure!(db.prepare("SELECT 1 FROM ai_plans p JOIN ai_requests r USING(plan_id)
   JOIN ai_charges c USING(plan_id,request_no) WHERE p.plan_id=? AND plan_digest=? AND session_digest=?
   AND request_id=? AND c.attempt_id=?")?.exists(params![self.plan_id,self.plan_digest,self.session_digest,self.request_id,self.attempt_id])?,
   "本次复评已结束");
        lookup(db, &self.plan_id, &self.request_id)
    }
}

fn settle(
    db: &Connection,
    attempt: &str,
    usage: Option<&Usage>,
    reserved: i64,
) -> Result<Option<bool>> {
    let Some(usage) = usage.filter(|u| u.validate().is_ok()) else {
        charge_state(db, attempt, "dispatching", "unknown")?;
        return Ok(None);
    };
    let micros = usage.prompt_tokens * 2 + usage.completion_tokens * 8;
    ensure!(db.execute("UPDATE ai_charges SET state='settled',settled_micros=?,prompt_tokens=?,completion_tokens=?,charge_seq=?
  WHERE attempt_id=? AND state='dispatching'",params![micros,usage.prompt_tokens,usage.completion_tokens,next_seq(db)?,attempt])?==1,
  "未能结算复评费用");
    if usage.cache_hit_tokens.is_some() || usage.cache_miss_tokens.is_some() {
        db.execute(
            "INSERT INTO ai_history VALUES(?,'review-usage-v1',?)",
            params![
                format!("usage-{attempt}"),
                serde_json::to_string(&(usage.cache_hit_tokens, usage.cache_miss_tokens))?
            ],
        )?;
    }
    Ok(Some(micros > reserved))
}
impl Failure {
    fn code(self) -> &'static str {
        match self {
            Self::Auth => "auth",
            Self::Balance => "balance",
            Self::RateLimit => "rate_limit",
            Self::Timeout => "timeout",
            Self::Transport => "transport",
            Self::Contract => "contract",
            Self::Invalid => "invalid",
            Self::Server => "server",
            Self::Parameters => "parameters",
            Self::Cancelled => "cancelled",
        }
    }
    fn stops(self) -> bool {
        !matches!(self, Self::Invalid | Self::Cancelled)
    }
}
