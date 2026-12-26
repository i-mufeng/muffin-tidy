//! Money and recommendations are independent. Never infer zero cost from
//! a missing model result, HTTP error, cancellation or process exit.
use super::*;
use chrono::{DateTime, Utc};
use rusqlite::TransactionBehavior::Immediate;

pub(super) const PRICE_REV: &str = "deepseek-flash-2026-12-20";
const QUOTE_FROM: i64 = 1_797_696_000; // 2026-12-20 00:00:00 +08:00
const DAY: i64 = 86_400;
const ZONE: i64 = 28_800;

pub(super) fn day(now: i64) -> Result<String> {
    let time = DateTime::<Utc>::from_timestamp(now.checked_add(ZONE).context("时间错误")?, 0)
        .context("时间错误")?;
    Ok(time.date_naive().to_string())
}
pub(super) fn deadline(now: i64) -> Result<i64> {
    day(now)?;
    Ok((now + 600).min(((now + ZONE).div_euclid(DAY) + 1) * DAY - ZONE))
}

/// Micro-yuan at the published peak noncached input/output rates, rounded up.
pub fn estimate(images: usize) -> Result<i64> {
    ensure!((2..=12).contains(&images), "图片数量错误");
    Ok((((images as i64 * 1024 + 2048) * 2 + 768 * 8) * 6 + 4) / 5)
}
pub(super) fn generation(db: &Connection) -> Result<i64> {
    Ok(db.query_row("SELECT review_generation FROM ai_policy", [], |r| r.get(0))?)
}

pub(super) fn advance_clock(db: &Connection, now: i64) -> Result<()> {
    ensure!(
        db.execute(
            "UPDATE review_runtime SET last_clock=? WHERE last_clock<=?",
            params![now, now]
        )? == 1,
        "检测到时钟回拨"
    );
    Ok(())
}
pub(super) fn check_dispatch(db: &Connection, now: i64) -> Result<()> {
    ensure!(
        (QUOTE_FROM..QUOTE_FROM + 30 * DAY).contains(&now),
        "价格未核对或已过期"
    );
    ensure!(
        db.prepare(
            "SELECT 1 FROM ai_policy CROSS JOIN review_runtime WHERE account_binding IS NOT NULL
  AND cloud_enabled=1 AND paused_reason IS NULL AND price_rev=? AND last_clock<=?"
        )?
        .exists(params![PRICE_REV, now])?,
        "尚未启用复评、配置已变化或系统时间异常"
    );
    advance_clock(db, now)
}

pub(super) fn next_seq(db: &Connection) -> Result<i64> {
    Ok(db.query_row(
        "UPDATE ai_clear_history SET charge_seq=charge_seq+1 RETURNING charge_seq",
        [],
        |r| r.get(0),
    )?)
}
pub(super) fn charge_state(db: &Connection, attempt: &str, from: &str, to: &str) -> Result<()> {
    ensure!(
        db.execute(
            "UPDATE ai_charges SET state=?,charge_seq=? WHERE attempt_id=? AND state=?",
            params![to, next_seq(db)?, attempt, from]
        )? == 1,
        "费用状态已变化"
    );
    Ok(())
}

pub(super) fn release(db: &Connection, request: &str, reason: &str, state: &str) -> Result<()> {
    let attempt: String = db.query_row(
        "SELECT c.attempt_id FROM ai_charges c JOIN ai_requests r USING(plan_id,request_no)
 WHERE request_id=? AND r.state='reserved'",
        [request],
        |r| r.get(0),
    )?;
    charge_state(db, &attempt, "reserved", "released")?;
    ensure!(
        db.execute(
            "UPDATE ai_requests SET state=?,reason_code=?,expected_version=expected_version+1
 WHERE request_id=? AND state='reserved'",
            params![state, reason, request]
        )? == 1,
        "当前请求已变化"
    );
    Ok(())
}

pub(super) fn revoke(
    db: &Connection,
    plan: Option<&str>,
    request: Option<&str>,
    reason: &str,
    now: i64,
) -> Result<()> {
    let targets = db
        .prepare(
            "SELECT request_id FROM ai_requests WHERE (?1 IS NULL OR plan_id=?1)
   AND (?2 IS NULL OR request_id=?2) AND state='reserved'",
        )?
        .query_map(params![plan, request], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for target in targets {
        release(db, &target, reason, "cancelled")?;
    }
    // Do not refund an in-flight call. Keep it single-flight while the response
    // is pending, then settle just the cost. A crash makes it unknown.
    db.execute("UPDATE ai_requests SET reason_code=?3,expected_version=expected_version+1 WHERE state='sending'
 AND (?1 IS NULL OR plan_id=?1) AND (?2 IS NULL OR request_id=?2) AND reason_code IS NULL",params![plan,request,reason])?;
    if request.is_none() {
        db.execute("UPDATE ai_plans SET state='revoked',reason_code=?2,revoked_at=?3,state_version=state_version+1
 WHERE (?1 IS NULL OR plan_id=?1) AND state='confirmed'",params![plan,reason,now])?;
    }
    Ok(())
}

pub(super) fn expire(db: &Connection, now: i64) -> Result<()> {
    let plans = db
        .prepare("SELECT plan_id FROM ai_plans WHERE state='confirmed' AND expires_at<=?")?
        .query_map([now], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for plan in plans {
        revoke(db, Some(&plan), None, "expired", now)?;
    }
    Ok(())
}

pub(super) fn invalidate(db: &Connection, now: i64, clear: bool) -> Result<()> {
    revoke(db, None, None, "invalidated", now)?;
    db.execute(
        "UPDATE ai_policy SET review_generation=review_generation+1",
        [],
    )?;
    if clear {
        db.execute_batch("DELETE FROM review_acceptance; UPDATE review_runtime SET cache_generation=cache_generation+1;")?;
    }
    Ok(())
}

pub(super) fn pause(db: &Connection, reason: &str, now: i64) -> Result<()> {
    invalidate(db, now, false)?;
    db.execute(
        "UPDATE ai_policy SET cloud_enabled=0,paused_reason=?",
        [reason],
    )?;
    Ok(())
}

fn accepted(
    db: &Connection,
    set: &str,
    request: &str,
    payload: &str,
    scope: Option<&str>,
    now: i64,
) -> Result<bool> {
    Ok(db.prepare_cached("SELECT 1 FROM review_acceptance a JOIN review_runtime t USING(cache_generation)
 JOIN review_view_scope v USING(set_key)
 WHERE a.set_key=? AND a.request_key=? AND a.payload_digest=? AND a.accepted_at<=? AND a.accepted_at>?
 AND t.price_rev=? AND t.last_clock<=? AND (?8 IS NULL OR v.scope_digest=?8)")?
        .exists(params![set,request,payload,now,now.saturating_sub(7*DAY),PRICE_REV,now,scope])?)
}

pub(super) fn accepted_group(
    db: &Connection,
    group: &Group,
    payload: &str,
    now: i64,
) -> Result<bool> {
    accepted(
        db,
        &group.set_key,
        &group.request_key,
        payload,
        Some(&group.scope_digest()?),
        now,
    )
}
pub(super) fn accept(db: &Connection, group: &Group, payload: &str, now: i64) -> Result<()> {
    ensure!(members::valid_digest(payload), "结果摘要错误");
    db.execute(
        "DELETE FROM review_acceptance WHERE accepted_at<=?",
        [now.saturating_sub(7 * DAY)],
    )?;
    db.execute("INSERT OR REPLACE INTO review_acceptance SELECT ?,?,?,cache_generation,? FROM review_runtime",
 params![group.set_key,group.request_key,payload,now])?;
    db.execute(
        "INSERT OR REPLACE INTO review_view_scope VALUES(?,?)",
        params![group.set_key, group.scope_digest()?],
    )?;
    Ok(())
}
pub(super) fn request_status(r: &rusqlite::Row) -> rusqlite::Result<RequestStatus> {
    Ok(RequestStatus {
        plan_id: r.get(0)?,
        request_no: r.get(1)?,
        request_id: r.get(2)?,
        version: r.get(3)?,
        state: r.get(4)?,
        reason: r.get(5)?,
    })
}

pub(super) fn summary(db: &Connection, now: i64) -> Result<Status> {
    let day = day(now)?;
    let mut status=db.query_row("SELECT account_binding IS NOT NULL,cloud_enabled,review_generation,paused_reason,
 budget_micros,batch_limit,count_limit,last_clock,price_rev,cache_generation FROM ai_policy CROSS JOIN review_runtime",[],|r|{
 let ok=(QUOTE_FROM..QUOTE_FROM+30*DAY).contains(&now) && r.get::<_,i64>(7)?<=now;
 let configured=r.get(0)?;
 Ok(Status{configured,enabled:r.get(1)?,generation:r.get(2)?,paused_reason:r.get(3)?,
 limits:Limits{day_micros:r.get(4)?,batch_micros:r.get(5)?,day_requests:r.get(6)?},
 price_rev:PRICE_REV.into(),quote_valid:ok && (!configured || r.get::<_,String>(8)?==PRICE_REV),
 cache_generation:r.get(9)?,day,requests:vec![],charges:vec![],
 reserved_micros:0,unknown_micros:0,settled_micros:0,reserved_count:0,used_count:0,
 remaining_micros:0,remaining_count:0})
 })?;
    // Unknown amounts survive midnight, while a request counts only on its
    // budget day. Saturate at the representable maximum instead of overflowing.
    let mut q=db.prepare("SELECT attempt_id,plan_id,request_no,budget_day,state,charge_seq,reserved_micros,
 settled_micros,prompt_tokens,completion_tokens FROM ai_charges WHERE budget_day=? OR state='unknown' OR
 charge_seq IN (SELECT charge_seq FROM ai_charges ORDER BY charge_seq DESC LIMIT 100) ORDER BY charge_seq DESC")?;
    let charges = q.query_map([&status.day], |r| {
        Ok(Charge {
            attempt_id: r.get(0)?,
            plan_id: r.get(1)?,
            request_no: r.get(2)?,
            budget_day: r.get(3)?,
            state: r.get(4)?,
            version: r.get(5)?,
            reserved_micros: r.get(6)?,
            settled_micros: r.get(7)?,
            prompt_tokens: r.get(8)?,
            completion_tokens: r.get(9)?,
        })
    })?;
    for c in charges {
        let c = c?;
        if c.state == "unknown" {
            status.unknown_micros = status.unknown_micros.saturating_add(c.reserved_micros);
        }
        if c.budget_day == status.day {
            match c.state.as_str() {
                "reserved" | "dispatching" => {
                    status.reserved_micros =
                        status.reserved_micros.saturating_add(c.reserved_micros)
                }
                "settled" => {
                    status.settled_micros = status
                        .settled_micros
                        .saturating_add(c.settled_micros.context("缺少已核费用")?)
                }
                _ => {}
            }
            match c.state.as_str() {
                "reserved" => status.reserved_count += 1,
                "released" => {}
                _ => status.used_count += 1,
            }
        }
        if c.state == "unknown" || status.charges.len() < 100 {
            status.charges.push(c);
        }
    }
    status.remaining_micros = status
        .limits
        .day_micros
        .saturating_sub(status.reserved_micros)
        .saturating_sub(status.unknown_micros)
        .saturating_sub(status.settled_micros)
        .max(0);
    status.remaining_count =
        (status.limits.day_requests - status.used_count - status.reserved_count).max(0);
    Ok(status)
}

impl Catalog {
    /// Check a live preview's policy generation without enumerating the
    /// request history and charge ledger. Dispatch still checks all gates.
    pub fn review_generation(&self) -> Result<i64> {
        self.check_roots()?;
        generation(&self.conn)
    }

    pub fn review_cache_accepted(
        &self,
        set: &str,
        request: &str,
        payload: &str,
        now: i64,
    ) -> Result<bool> {
        accepted(&self.conn, set, request, payload, None, now)
    }
    pub fn review_binding(&self) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT account_binding FROM ai_policy", [], |r| r.get(0))?)
    }
    pub fn review_status(&self, now: i64) -> Result<Status> {
        self.check_roots()?;
        let mut status = summary(&self.conn, now)?;
        status.requests=self.conn.prepare("SELECT plan_id,request_no,request_id,expected_version,state,reason_code FROM ai_requests
      WHERE state IN ('sending','reserved') OR rowid IN (SELECT rowid FROM ai_requests ORDER BY rowid DESC LIMIT 100) ORDER BY rowid DESC")?
      .query_map([],request_status)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(status)
    }

    /// A sidecar alone cannot assert that the synthetic pilot passed.
    /// The native host binds account to library, epoch, credential and contract.
    pub fn review_pilot_receipt(&self, account: &str) -> Result<Option<String>> {
        self.check_roots()?;
        ensure!(members::valid_digest(account), "试点范围无效");
        Ok(self
            .conn
            .query_row(
                "SELECT payload_digest FROM review_pilot CROSS JOIN ai_policy
             WHERE account=? AND account_binding IS NOT NULL",
                [account],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn review_accept_pilot(&mut self, account: &str, digest: &str) -> Result<()> {
        self.check_roots()?;
        ensure!(
            members::valid_digest(account) && members::valid_digest(digest),
            "试点凭据摘要无效"
        );
        ensure!(self.conn.execute(
            "INSERT OR REPLACE INTO review_pilot SELECT 1,?,? FROM ai_policy WHERE account_binding IS NOT NULL",
            params![account,digest])?==1,"试点账户已解绑");
        Ok(())
    }

    /// Pending native credential deletions survive cache clear and restart.
    /// The list is local to this instance, never part of a portable restore.
    pub fn review_pending(&self) -> Result<Vec<String>> {
        self.check_roots()?;
        let mut q = self
            .conn
            .prepare("SELECT binding FROM review_cleanup ORDER BY binding")?;
        Ok(q.query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }
    pub fn review_cleaned(&mut self, binding: &str) -> Result<()> {
        self.check_roots()?;
        ensure!(
            self.review_binding()?.as_deref() != Some(binding),
            "当前账户仍在使用此凭据"
        );
        self.conn
            .execute("DELETE FROM review_cleanup WHERE binding=?", [binding])?;
        Ok(())
    }

    pub fn review_configure(
        &mut self,
        op: &str,
        binding: Option<&str>,
        enabled: bool,
        limits: &Limits,
        now: i64,
    ) -> Result<()> {
        self.check_roots()?;
        let kind = "review_configure";
        let arg = (binding, enabled, limits);
        let tx = self.conn.transaction_with_behavior(Immediate)?;
        if receipt::<()>(&tx, kind, op, &arg)?.is_some() {
            return Ok(());
        }
        ensure!(!enabled || binding.is_some(), "请先配置凭据");
        ensure!(
            binding.is_none_or(|s| !s.is_empty()
                && s.len() <= 256
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_:.".contains(&b))),
            "凭据引用无效"
        );
        ensure!(
            limits.batch_micros >= 0
                && limits.day_micros >= 0
                && limits.day_requests >= 0
                && (!enabled
                    || (limits.batch_micros > 0
                        && limits.day_micros > 0
                        && limits.day_requests > 0)),
            "请设置有效限额"
        );
        let old: Option<String> =
            tx.query_row("SELECT account_binding FROM ai_policy", [], |r| r.get(0))?;
        if old.as_deref() != binding {
            tx.execute("DELETE FROM review_pilot", [])?;
            if let Some(next) = binding {
                ensure!(
                    !tx.prepare("SELECT 1 FROM review_retired WHERE binding_digest=?")?
                        .exists([digest(next.as_bytes())])?,
                    "旧凭据引用不能重新激活"
                );
            }
            if let Some(prior) = &old {
                tx.execute("INSERT OR IGNORE INTO review_cleanup VALUES(?)", [prior])?;
                tx.execute(
                    "INSERT OR IGNORE INTO review_retired VALUES(?)",
                    [digest(prior.as_bytes())],
                )?;
            }
        }
        invalidate(&tx, now, old.as_deref() != binding)?;
        tx.execute("UPDATE ai_policy SET cloud_enabled=?,account_binding=?,budget_micros=?,paused_reason=NULL",
     params![enabled,binding,limits.day_micros])?;
        tx.execute(
            "UPDATE review_runtime SET batch_limit=?,count_limit=?,price_rev=?",
            params![limits.batch_micros, limits.day_requests, PRICE_REV],
        )?;
        if enabled {
            check_dispatch(&tx, now)?;
        }
        save_receipt(&tx, kind, op, &arg, &())?;
        tx.commit()?;
        Ok(())
    }

    pub fn review_clear(&mut self, op: &str, now: i64) -> Result<()> {
        self.check_roots()?;
        let tx = self.conn.transaction_with_behavior(Immediate)?;
        if receipt::<()>(&tx, "review_clear", op, &())?.is_some() {
            return Ok(());
        }
        invalidate(&tx, now, true)?;
        save_receipt(&tx, "review_clear", op, &(), &())?;
        tx.commit()?;
        Ok(())
    }

    pub fn review_close(&mut self) -> Result<()> {
        let tx = self.conn.transaction_with_behavior(Immediate)?;
        revoke_session(&tx)?;
        tx.commit()?;
        Ok(())
    }

    pub fn review_reconcile(
        &mut self,
        op: &str,
        attempt: &str,
        version: i64,
        micros: i64,
        reason: Adjustment,
        now: i64,
    ) -> Result<()> {
        self.check_roots()?;
        let tx = self.conn.transaction_with_behavior(Immediate)?;
        let kind = "review_reconcile";
        let arg = (attempt, version, micros, reason);
        if receipt::<()>(&tx, kind, op, &arg)?.is_some() {
            return Ok(());
        }
        ensure!(
            micros >= 0 && (reason != Adjustment::NotBilled || micros == 0),
            "核账金额无效"
        );
        let next = next_seq(&tx)?;
        ensure!(
            tx.execute(
                "UPDATE ai_charges SET state='settled',settled_micros=?,charge_seq=?
     WHERE attempt_id=? AND charge_seq=? AND state='unknown'",
                params![micros, next, attempt, version]
            )? == 1,
            "费用已核对或版本已变更"
        );
        let s = summary(&tx, now)?;
        if i128::from(s.settled_micros)
            + i128::from(s.reserved_micros)
            + i128::from(s.unknown_micros)
            > i128::from(s.limits.day_micros)
        {
            pause(&tx, "overrun", now)?;
        }
        save_receipt(&tx, kind, op, &arg, &())?;
        tx.execute(
            "INSERT INTO ai_history VALUES(?,'review-adjustment-v1',?)",
            params![
                format!("adjustment-{attempt}"),
                serde_json::to_string(&(version, micros, reason, now))?
            ],
        )?;
        tx.commit()?;
        Ok(())
    }
}
