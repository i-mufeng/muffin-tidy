//! A claim is the durable boundary before each disclosure. The remote call
//! never owns a database transaction. A crash or late response after a
//! non-idempotent call can only schedule reconciliation, never a blind retry.
use super::ledger::{self, now, validate};
use super::*;
use crate::{bump, id};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::{HashMap, HashSet};

mod remote;
const BATCH: usize = 48;
const MAX_RETRY: u64 = 3;
// Metadata extraction and Live Photo linking are async. Only extend the
// read-only polling budget, never the write retry budget.
const MAX_MOTION_POLLS: u64 = 7;
const LEASE: i64 = 1800;

struct Known {
    remote: Option<String>,
    created: Option<i64>,
    mapping: Option<String>,
}
struct Work<'a> {
    c: &'a Candidate,
    step: String,
    known: Vec<Known>,
    motion_id: Option<String>,
    fence: i64,
    retries: u64,
}
pub(super) enum Outcome {
    Checked(Vec<String>),
    Upload,
    Uploaded(usize, Uploaded),
    VideoReady,
    Album(Option<String>),
    Added,
    Verified(Option<String>),
    Review(&'static str),
    // An upload claim exists but no write was attempted. Unlike a lost
    // response this must not block a subsequent, freshly confirmed plan.
    NotSent(&'static str),
    // A cancellation interrupted a read-only check before disclosure.
    Deferred,
    Retry(&'static str, u64),
    Reconcile(&'static str),
}
impl Outcome {
    fn before_upload(self) -> Self {
        match self {
            Self::Review(why) => Self::NotSent(why),
            other => other,
        }
    }

    fn failure(error: Failure, write: bool) -> Self {
        match error {
            Failure::RetryAfter(seconds) => Self::Retry("服务端要求稍后重试", seconds),
            Failure::Unsent => Self::Retry("请求未发送", 1),
            Failure::Denied => Self::Review("权限不足，需重新核对"),
            Failure::Unsupported => Self::Review("兼容证据不足"),
            Failure::Unknown if write => Self::Reconcile("请求结果未知，只读对账"),
            Failure::Unknown => Self::Retry("服务状态待核对", 1),
        }
    }
}

fn recovery(tx: &Connection, all: bool) -> Result<usize> {
    let time = now();
    tx.execute(
        "UPDATE publish_attempts SET finished_at=?1,outcome='interrupted' WHERE outcome IS NULL
        AND EXISTS(SELECT 1 FROM publish_items i WHERE i.item_id=publish_attempts.item_id
        AND i.fence=publish_attempts.fence AND i.state='inflight' AND (?2 OR i.lease_until<=?1))",
        params![time, all],
    )?;
    let n = tx.execute(
        "UPDATE publish_items SET state=CASE
         WHEN step='upload' AND EXISTS(SELECT 1 FROM publish_members pm
           WHERE pm.item_id=publish_items.item_id AND pm.ordinal=1) THEN 'needs_review'
         WHEN step IN ('upload','album','reconciling') THEN 'reconciling'
         WHEN step='motion' THEN 'needs_review'
         ELSE step END,
         reason='上次请求未完成，需重新核对', lease_until=NULL,next_run=0
         WHERE state='inflight' AND (? OR lease_until<=?)",
        params![all, time],
    )?;
    let expired = tx.execute(
        "UPDATE publish_items SET revoked=1,reason='发布授权已过期'
         WHERE revoked=0 AND state NOT IN ('verified','blocked','needs_review')
         AND plan_id IN (SELECT plan_id FROM publish_plans WHERE expires_at<=?)",
        [time],
    )?;
    if n + expired > 0 {
        bump(tx)?;
    }
    Ok(n + expired)
}

fn pending<'a>(db: &Connection, r: &'a Report) -> Result<Vec<Work<'a>>> {
    let mut out = Vec::new();
    let mut batch = false;
    let mut ids = HashSet::new();
    for (status, c) in r.items.iter().zip(&r.plan.items) {
        if status.revoked
            || status.next_run > now()
            || matches!(
                status.state.as_str(),
                "needs_review" | "blocked" | "verified" | "inflight"
            )
        {
            continue;
        }
        if !out.is_empty() && (!batch || status.state != "queued") {
            continue;
        }
        if out.len() == BATCH {
            break;
        }
        if c.parts.iter().any(|p| ids.contains(&p.file_id)) {
            continue;
        }
        batch = status.state == "queued";
        let (fence, retries): (i64, u64) = db.query_row(
            "SELECT fence,retries FROM publish_items WHERE item_id=?",
            [&c.item_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let known=db.prepare("SELECT m.remote_id,m.created,x.remote_id FROM publish_members m LEFT JOIN publish_mappings x ON x.binding_rev=? AND m.file_id=x.file_id WHERE m.item_id=? ORDER BY m.ordinal")?
           .query_map(params![r.plan.binding_rev,c.item_id],|row|Ok(Known{remote:row.get(0)?,created:row.get(1)?,mapping:row.get(2)?}))?.collect::<rusqlite::Result<Vec<_>>>()?;
        ensure!(
            !c.parts.is_empty() && c.parts.len() == known.len(),
            "发布成员缺失"
        );
        ensure!(
            !matches!(status.state.as_str(), "motion" | "video_check")
                || (c.parts.len() == 2 && matches!(c.kind, Some(Kind::Live | Kind::Huawei))),
            "发布阶段与冻结的实况成员不符"
        );
        for part in &c.parts {
            ids.insert(&part.file_id);
        }
        out.push(Work {
            c,
            step: status.state.clone(),
            known,
            motion_id: status.motion_id.clone(),
            fence: fence + 1,
            retries,
        });
    }
    Ok(out)
}

fn claim(tx: &Connection, p: &Preview, w: &Work) -> Result<()> {
    validate(tx, p, w.c, true)?;
    let time = now();
    ensure!(
        tx.execute(
            "UPDATE publish_items SET state='inflight',step=?1,fence=?2,lease_until=?3
        WHERE item_id=?4 AND state=?1 AND fence=?2-1 AND next_run<=?5 AND revoked=0",
            params![w.step, w.fence, time + LEASE, w.c.item_id, time]
        )? == 1,
        "发布项已失效"
    );
    tx.execute(
        "INSERT INTO publish_attempts(item_id,fence,step,started_at) VALUES(?,?,?,?)",
        params![w.c.item_id, w.fence, w.step, time],
    )?;
    if let Some(index) = upload_index(&w.step) {
        tx.execute(
            "UPDATE publish_members SET created=-1 WHERE item_id=? AND ordinal=?",
            params![w.c.item_id, index],
        )?;
    }
    Ok(())
}
fn upload_index(step: &str) -> Option<usize> {
    match step {
        "upload" => Some(0),
        "motion" => Some(1),
        _ => None,
    }
}

fn link(tx: &Connection, w: &Work, n: usize, remote: &str, created: bool) -> Result<()> {
    tx.execute(
        "UPDATE publish_members SET remote_id=?,created=? WHERE item_id=? AND ordinal=?",
        params![remote, created, w.c.item_id, n],
    )?;
    Ok(())
}
fn remember(tx: &Connection, p: &Preview, w: &Work) -> Result<()> {
    for (part, known) in w.c.parts.iter().zip(&w.known) {
        let remote = known.remote.as_ref().context("缺少远端 ID")?;
        ensure!(
            tx.execute(
                "INSERT INTO publish_mappings VALUES(?,?,?,?)
          ON CONFLICT(binding_rev,file_id) DO UPDATE SET checked_at=excluded.checked_at
          WHERE publish_mappings.remote_id=excluded.remote_id",
                params![p.binding_rev, part.file_id, remote, now()]
            )? == 1,
            "映射冲突"
        );
    }
    Ok(())
}

fn finish(tx: &Connection, p: &Preview, w: &Work, mut outcome: Outcome) -> Result<()> {
    let lease:Option<i64>=tx.query_row("SELECT lease_until FROM publish_items WHERE item_id=? AND fence=? AND state='inflight'",params![w.c.item_id,w.fence],|r|r.get(0)).optional()?;
    let Some(deadline) = lease else { return Ok(()) };
    if deadline <= now() {
        recovery(tx, false)?;
        return Ok(());
    }
    let mut reason = None;
    let mut next = 0;
    let mut retries = 0;
    if matches!(outcome, Outcome::Reconcile(_))
        && (w.step == "motion" || (w.step == "upload" && w.c.parts.len() == 2))
    {
        outcome = Outcome::Review("实况写入回执缺失，不自动重发");
    }
    if matches!(
        outcome,
        Outcome::Retry(..) | Outcome::NotSent(_) | Outcome::Deferred
    ) {
        if let Some(n) = upload_index(&w.step) {
            tx.execute(
                "UPDATE publish_members SET created=NULL WHERE item_id=? AND ordinal=?",
                params![w.c.item_id, n],
            )?;
        }
    }
    let state = match outcome {
        Outcome::Checked(ids) => {
            if let Some(extracted) = ids.get(w.c.parts.len()) {
                ledger::record_extracted(tx, p, w.c, extracted)?;
            }
            for (n, id) in ids.iter().take(w.c.parts.len()).enumerate() {
                link(tx, w, n, id, false)?;
            }
            "verify"
        }
        Outcome::Upload => {
            if w.c.parts.len() == 2 {
                "motion"
            } else {
                "upload"
            }
        }
        Outcome::Uploaded(n, u) => {
            link(tx, w, n, &u.remote_id, u.created)?;
            if !u.created && matches!(w.c.kind, Some(Kind::Live | Kind::Embedded | Kind::Huawei)) {
                reason = Some("动态媒体出现并发重复，需人工核对");
                "needs_review"
            } else if n == 1 {
                "video_check"
            } else {
                "verify"
            }
        }
        Outcome::VideoReady => "upload",
        Outcome::Album(extracted) => {
            if let Some(id) = extracted {
                ledger::record_extracted(tx, p, w.c, &id)?;
            }
            remember(tx, p, w)?;
            "album"
        }
        Outcome::Added => "postcheck",
        Outcome::Verified(extracted) => {
            if let Some(id) = extracted {
                ledger::record_extracted(tx, p, w.c, &id)?;
            }
            remember(tx, p, w)?;
            "verified"
        }
        Outcome::Deferred => {
            retries = w.retries;
            &w.step
        }
        Outcome::Review(why) | Outcome::NotSent(why) => {
            reason = Some(why);
            "needs_review"
        }
        Outcome::Reconcile(why) => {
            reason = Some(why);
            "reconciling"
        }
        Outcome::Retry(why, delay) => {
            let max = if matches!(w.c.kind, Some(Kind::Live | Kind::Embedded | Kind::Huawei))
                && matches!(
                    w.step.as_str(),
                    "video_check" | "verify" | "postcheck" | "reconciling"
                ) {
                MAX_MOTION_POLLS
            } else {
                MAX_RETRY
            };
            if w.retries >= max {
                reason = Some("多次核对未能确认结果，请人工处理");
                "needs_review"
            } else {
                retries = w.retries + 1;
                next = now() + delay.clamp(1, 86400).max(1 << w.retries) as i64;
                reason = Some(why);
                &w.step
            }
        }
    };
    let time = now();
    tx.execute(
        "UPDATE publish_attempts SET finished_at=?,outcome=? WHERE item_id=? AND fence=?",
        params![time, state, w.c.item_id, w.fence],
    )?;
    tx.execute(
        "UPDATE publish_items SET state=?,reason=?,next_run=?,retries=?,lease_until=NULL,
        checked_at=CASE WHEN ?='verified' THEN ? ELSE checked_at END WHERE item_id=? AND fence=?",
        params![
            state,
            reason,
            next,
            retries,
            state,
            time,
            w.c.item_id,
            w.fence
        ],
    )?;
    Ok(())
}

fn suspend(tx: &Connection, w: &Work, why: &str, delay: Option<u64>) -> Result<()> {
    if let Some(delay) = delay.filter(|_| w.retries < MAX_RETRY) {
        let next = now() + delay.clamp(1, 86400).max(1 << w.retries) as i64;
        tx.execute(
            "UPDATE publish_items SET reason=?,next_run=?,retries=retries+1 WHERE item_id=?",
            params![why, next, w.c.item_id],
        )?;
    } else {
        tx.execute(
            "UPDATE publish_items SET state='needs_review',reason=?,next_run=0 WHERE item_id=?",
            params![why, w.c.item_id],
        )?;
    }
    Ok(())
}

// A second plan must not rely on a stale 'new' response obtained before
// another plan sent this content. Recheck only after a proven mapping.
fn independent_upload(db: &Connection, p: &Preview, w: &Work) -> Result<bool> {
    if upload_index(&w.step).is_none() {
        return Ok(true);
    }
    for (part, known) in w.c.parts.iter().zip(&w.known) {
        if known.mapping.is_some() {
            return Ok(false);
        }
        if db.prepare("SELECT 1 FROM publish_members m JOIN publish_items i USING(item_id) JOIN publish_plans p USING(plan_id)
             WHERE p.binding_rev=? AND i.item_id!=? AND m.file_id=? AND (m.remote_id IS NOT NULL OR m.created=-1)")?
             .exists(params![p.binding_rev,w.c.item_id,part.file_id])?{return Ok(false)}
        if matches!(part.role.as_str(), "embedded" | "motion" | "video")
            && db
                .prepare(
                    "SELECT 1 FROM publish_members m JOIN publish_items i USING(item_id)
                 JOIN publish_plans p USING(plan_id) JOIN files f USING(file_id)
                 WHERE p.binding_rev=?1 AND i.item_id!=?2 AND m.file_id!=?3
                 AND (m.remote_id IS NOT NULL OR m.created=-1)
                 AND (json_extract(m.part,'$.embedded_motion_sha256') IN (?4,?5) OR f.sha256=?5)",
                )?
                .exists(params![
                    p.binding_rev,
                    w.c.item_id,
                    part.file_id,
                    part.sha256,
                    part.embedded_motion_sha256
                ])?
        {
            return Ok(false);
        }
    }
    Ok(true)
}

impl Catalog {
    pub fn recover_publications(&mut self) -> Result<usize> {
        self.check_roots()?;
        let tx = self.conn.transaction()?;
        let n = recovery(&tx, true)?;
        tx.commit()?;
        Ok(n)
    }
    pub fn advance_publication(&mut self, plan_id: &str, t: &mut dyn Transport) -> Result<Report> {
        self.advance_publication_with(plan_id, t, || false)
    }

    pub fn advance_publication_with(
        &mut self,
        plan_id: &str,
        t: &mut dyn Transport,
        cancelled: impl Fn() -> bool,
    ) -> Result<Report> {
        self.advance_publication_scoped(plan_id, t, || cancelled().then_some(Revocation::Plan))
    }

    /// The native cancel channel can fire while a probe is running. A single
    /// revocation stops this round without withdrawing consent for siblings.
    pub fn advance_publication_scoped(
        &mut self,
        plan_id: &str,
        t: &mut dyn Transport,
        signal: impl Fn() -> Option<Revocation>,
    ) -> Result<Report> {
        self.check_roots()?;
        if let Some(stop) = signal() {
            return self.cancel_publication(&id(), plan_id, stop.item());
        }
        let tx = self.conn.transaction()?;
        recovery(&tx, false)?;
        tx.commit()?;
        let r = self.publication(plan_id)?;
        let p = &r.plan;
        ensure!(
            r.confirmed && p.library_id == self.library_id && p.epoch == self.epoch,
            "未确认或实例不匹配"
        );
        let work = pending(&self.conn, &r)?;
        if work.is_empty() {
            return Ok(r);
        }
        let b = ledger::binding(&self.conn, &p.binding_rev)?;
        ensure!(
            b.endpoint == *t.endpoint()
                && b.endpoint.destination_id == p.destination_id
                && b.endpoint.api_base == p.api_base
                && b.probe.account_id == p.account_id,
            "当前连接与授权目标不符"
        );
        let mut ready = vec![];
        let mut invalid = vec![];
        let mut stage = None;
        for w in work {
            if let Some(stop) = signal() {
                return self.cancel_publication(&id(), plan_id, stop.item());
            }
            let why = if validate(&self.conn, p, w.c, true).is_err()
                || media::recheck(self, w.c, &b.probe.compatibility).is_err()
            {
                Some("授权失效或原件已变化")
            } else if !independent_upload(&self.conn, p, &w)? {
                Some("上传前其他计划已处理该内容，需重新查重")
            } else if let Some(n) = upload_index(&w.step) {
                match media::stage(self, &w.c.parts[n]) {
                    Ok(file) => {
                        stage = Some(file);
                        None
                    }
                    Err(_) => Some("无法隔离并核验上传内容，请检查空间和原件"),
                }
            } else {
                None
            };
            if let Some(why) = why {
                invalid.push((w, why))
            } else {
                ready.push(w)
            }
        }
        if !invalid.is_empty() {
            let tx = self.conn.transaction()?;
            for (w, why) in invalid {
                if w.step == "upload" && w.c.parts.len() == 1 && w.known[0].mapping.is_some() {
                    tx.execute(
                        "UPDATE publish_items SET state='queued',reason=? WHERE item_id=?",
                        params![why, w.c.item_id],
                    )?;
                } else {
                    suspend(&tx, &w, why, None)?;
                }
            }
            bump(&tx)?;
            tx.commit()?;
        }
        if ready.is_empty() {
            return self.publication(plan_id);
        }
        if let Some(stop) = signal() {
            return self.cancel_publication(&id(), plan_id, stop.item());
        }
        let permission = t.probe();
        if let Some(stop) = signal() {
            return self.cancel_publication(&id(), plan_id, stop.item());
        }
        self.check_roots()?;
        let permitted = permission.as_ref().is_ok_and(|probe| {
            ledger::same_binding(&b, probe)
                && ledger::private_album(probe, &p.album.id).is_ok_and(|album| album == p.album)
        });
        if !permitted || b.endpoint != *t.endpoint() {
            let tx = self.conn.transaction()?;
            match permission {
                Err(Failure::Unknown | Failure::Unsent | Failure::RetryAfter(_))
                    if b.endpoint == *t.endpoint() =>
                {
                    let delay = match permission {
                        Err(Failure::RetryAfter(n)) => n,
                        _ => 1,
                    };
                    for w in &ready {
                        suspend(&tx, w, "无法复核目标，稍后重试", Some(delay))?;
                    }
                }
                _ => ledger::deactivate(&tx, &b.binding_rev)?,
            }
            bump(&tx)?;
            tx.commit()?;
            return self.publication(plan_id);
        }
        let tx = self.conn.transaction()?;
        for w in &ready {
            claim(&tx, p, w)?;
        }
        tx.execute(
            "UPDATE publish_targets SET checked_at=? WHERE binding_rev=?",
            params![now(), p.binding_rev],
        )?;
        bump(&tx)?;
        if let Some(stop) = signal() {
            drop(tx);
            return self.cancel_publication(&id(), plan_id, stop.item());
        }
        tx.commit()?;
        let observed = std::cell::OnceCell::new();
        let cancelled = || {
            if let Some(stop) = signal() {
                let _ = observed.set(stop);
            }
            observed.get().is_some_and(|stop| {
                stop.item()
                    .is_none_or(|key| ready.iter().any(|w| w.c.item_id == key))
            })
        };
        let outcomes = remote::execute(&ready, t, stage, p, &b, &cancelled);
        self.check_roots()?;
        let tx = self.conn.transaction()?;
        ensure!(ready.len() == outcomes.len(), "回执数量不一致");
        for (w, res) in ready.iter().zip(outcomes) {
            finish(&tx, p, w, res)?;
        }
        if let Some(stop) = observed.into_inner().or_else(signal) {
            tx.execute("UPDATE publish_items SET revoked=1,reason='已撤销授权' WHERE plan_id=?1 AND (?2 IS NULL OR item_id=?2) AND state NOT IN ('verified','blocked')",params![plan_id,stop.item()])?;
        }
        bump(&tx)?;
        tx.commit()?;
        self.publication(plan_id)
    }
}
