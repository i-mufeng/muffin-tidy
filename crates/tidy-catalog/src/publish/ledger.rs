use super::*;
use crate::{bump, digest, id, receipt, save_receipt};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashSet;

pub(crate) const SCHEMA: &str = r#"
CREATE TABLE publish_targets(
 binding_rev TEXT PRIMARY KEY,destination_id TEXT NOT NULL,epoch TEXT NOT NULL,
 config TEXT NOT NULL,active INTEGER NOT NULL,checked_at INTEGER NOT NULL);
CREATE UNIQUE INDEX active_target ON publish_targets(destination_id) WHERE active=1;
CREATE TABLE publish_plans(
 plan_id TEXT PRIMARY KEY,binding_rev TEXT NOT NULL REFERENCES publish_targets,
 frozen TEXT NOT NULL,digest TEXT NOT NULL,expires_at INTEGER NOT NULL,confirmed_at INTEGER);
CREATE TABLE publish_items(
 item_id TEXT PRIMARY KEY,plan_id TEXT NOT NULL REFERENCES publish_plans,
 asset_id TEXT NOT NULL,asset_rev INTEGER NOT NULL,decision_rev INTEGER NOT NULL,
 state TEXT NOT NULL,revoked INTEGER NOT NULL DEFAULT 0,reason TEXT,
 checked_at INTEGER,fence INTEGER NOT NULL DEFAULT 0,retries INTEGER NOT NULL DEFAULT 0,
 next_run INTEGER NOT NULL DEFAULT 0,lease_until INTEGER,step TEXT,
 UNIQUE(plan_id,asset_id));
CREATE INDEX publish_queue ON publish_items(plan_id,state,next_run);
CREATE INDEX publish_consent ON publish_items(asset_id,asset_rev,decision_rev);
CREATE TABLE publish_members(
 item_id TEXT NOT NULL REFERENCES publish_items,file_id TEXT NOT NULL REFERENCES files,
 ordinal INTEGER NOT NULL,part TEXT NOT NULL,remote_id TEXT,created INTEGER,
 PRIMARY KEY(item_id,ordinal),UNIQUE(item_id,file_id));
CREATE INDEX publish_content ON publish_members(file_id);
CREATE TABLE publish_attempts(
 item_id TEXT NOT NULL REFERENCES publish_items,fence INTEGER NOT NULL,step TEXT NOT NULL,
 started_at INTEGER NOT NULL,finished_at INTEGER,outcome TEXT,PRIMARY KEY(item_id,fence));
CREATE TABLE publish_mappings(
 binding_rev TEXT NOT NULL REFERENCES publish_targets,file_id TEXT NOT NULL REFERENCES files,
 remote_id TEXT NOT NULL,checked_at INTEGER NOT NULL,PRIMARY KEY(binding_rev,file_id),UNIQUE(binding_rev,remote_id));

CREATE TRIGGER revoke_on_decision AFTER UPDATE OF decision,decision_rev ON decisions
WHEN OLD.decision_rev<>NEW.decision_rev OR OLD.decision<>NEW.decision BEGIN
 UPDATE publish_items SET revoked=1,reason='筛选决定已更改'
 WHERE asset_id=OLD.asset_id AND asset_rev=OLD.asset_rev AND decision_rev=OLD.decision_rev
 AND revoked=0 AND state NOT IN ('verified','blocked');
END;
CREATE TRIGGER revoke_on_version AFTER UPDATE OF current_rev,state ON assets
WHEN OLD.current_rev<>NEW.current_rev OR NEW.state<>'complete' BEGIN
 UPDATE publish_items SET revoked=1,reason='资产版本已更改'
 WHERE asset_id=OLD.asset_id AND asset_rev=OLD.current_rev
 AND revoked=0 AND state NOT IN ('verified','blocked');
END;
CREATE TRIGGER revoke_on_health AFTER UPDATE OF health ON locations WHEN NEW.health<>'healthy' BEGIN
 UPDATE publish_items SET revoked=1,reason='原件状态异常'
 WHERE revoked=0 AND state NOT IN ('verified','blocked') AND EXISTS(
    SELECT 1 FROM asset_members m WHERE m.asset_id=publish_items.asset_id
      AND m.asset_rev=publish_items.asset_rev AND m.file_id=NEW.file_id);
END;
"#;

pub(super) fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

pub(crate) fn reset_after_restore(tx: &Connection) -> Result<()> {
    tx.execute_batch(
        "UPDATE publish_targets SET active=0;
       UPDATE publish_items SET revoked=1,lease_until=NULL,
       reason='从旧实例恢复，仅供核对',
       state=CASE WHEN state='blocked' THEN state ELSE 'needs_review' END;
       UPDATE publish_attempts SET outcome='restored' WHERE outcome IS NULL;",
    )?;
    Ok(())
}

pub(super) fn binding(db: &Connection, rev: &str) -> Result<Binding> {
    let config:String=db.query_row("SELECT config FROM publish_targets WHERE binding_rev=? AND active=1 AND epoch=(SELECT instance_epoch FROM library)",[rev],|r|r.get(0)).context("目标已失效，请重新绑定")?;
    let result: Binding = serde_json::from_str(&config)?;
    ensure!(result.binding_rev == rev, "目标绑定不符");
    Ok(result)
}

pub(super) fn deactivate(tx: &Connection, rev: &str) -> Result<()> {
    tx.execute(
        "UPDATE publish_targets SET active=0 WHERE binding_rev=?",
        [rev],
    )?;
    tx.execute("UPDATE publish_items SET revoked=1,reason='发布目标已失效' WHERE revoked=0 AND state NOT IN ('verified','blocked') AND plan_id IN (SELECT plan_id FROM publish_plans WHERE binding_rev=?)",[rev])?;
    Ok(())
}
pub(super) fn private_album(p: &Probe, album_id: &str) -> Result<Album> {
    let mut hits = p.albums.iter().filter(|a| a.id == album_id);
    let album = hits.next().context("相册 ID 不存在")?;
    ensure!(
        !album_id.is_empty()
            && hits.next().is_none()
            && album.private
            && album.owner_id == p.account_id
            && !p.account_id.is_empty(),
        "无法核对本人私有相册"
    );
    ensure!(
        p.partners_clear && p.permissions_ok,
        "无法确认伙伴方向或所需权限"
    );
    let c = &p.compatibility;
    ensure!(
        !p.instance_id.is_empty()
            && !p.version.is_empty()
            && !c.contract.is_empty()
            && (c.isolated || c.server_restore_verified),
        "部署版本或恢复证据不足，仅支持只读核对"
    );
    Ok(album.clone())
}

pub(super) fn same_binding(b: &Binding, p: &Probe) -> bool {
    b.probe.instance_id == p.instance_id
        && b.probe.version == p.version
        && b.probe.account_id == p.account_id
        && b.probe.compatibility == p.compatibility
}

fn seal(p: &Preview) -> Result<String> {
    let mut f = p.clone();
    f.digest.clear();
    Ok(digest(&serde_json::to_vec(&f)?))
}

pub(super) fn load(db: &Connection, plan_id: &str) -> Result<Report> {
    let (frozen, hash, confirmed): (String, String, bool) = db.query_row(
        "SELECT frozen,digest,confirmed_at IS NOT NULL FROM publish_plans WHERE plan_id=?",
        [plan_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let plan: Preview = serde_json::from_str(&frozen)?;
    ensure!(
        plan.plan_id == plan_id && plan.digest == hash && seal(&plan)? == hash,
        "发布清单不一致"
    );
    let mut stmt = db.prepare(
        "SELECT i.item_id,i.asset_id,i.state,i.revoked,i.reason,m.remote_id,i.checked_at,i.next_run,v.remote_id
         FROM publish_items i LEFT JOIN publish_members m ON m.item_id=i.item_id AND m.ordinal=0
         LEFT JOIN publish_members v ON v.item_id=i.item_id AND v.ordinal=1 WHERE i.plan_id=? ORDER BY i.rowid",
    )?;
    let mut items = stmt
        .query_map([plan_id], |r| {
            let mut status = Status {
                item_id: r.get(0)?,
                asset_id: r.get(1)?,
                state: r.get(2)?,
                revoked: r.get(3)?,
                reason: r.get(4)?,
                remote_id: r.get(5)?,
                motion_id: r.get(8)?,
                checked_at: r.get(6)?,
                next_run: r.get(7)?,
            };
            if status.revoked
                && !matches!(
                    status.state.as_str(),
                    "blocked" | "verified" | "needs_review" | "reconciling" | "inflight"
                )
            {
                status.state = "cancelled".into();
            }
            Ok(status)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    ensure!(
        plan.items.len() == items.len()
            && items
                .iter()
                .zip(&plan.items)
                .all(|(i, c)| i.item_id == c.item_id && i.asset_id == c.revision.asset_id),
        "条目不一致"
    );
    for (status, candidate) in items.iter_mut().zip(&plan.items) {
        if candidate.kind == Some(Kind::Embedded) {
            status.motion_id = receipt(db, "embedded_motion", &status.item_id, &plan.digest)?;
        }
    }
    Ok(Report {
        plan,
        confirmed,
        items,
    })
}

// An extracted clip is a server-side derivative. It has no independent local
// file_id, so store its immutable receipt separately from publish_members.
pub(super) fn record_extracted(
    tx: &Connection,
    p: &Preview,
    c: &Candidate,
    motion_id: &str,
) -> Result<()> {
    ensure!(
        c.kind == Some(Kind::Embedded) && !motion_id.is_empty(),
        "内嵌视频回执无效"
    );
    if let Some(old) = receipt::<String>(tx, "embedded_motion", &c.item_id, &p.digest)? {
        ensure!(old == motion_id, "内嵌视频回执冲突");
        return Ok(());
    }
    save_receipt(tx, "embedded_motion", &c.item_id, &p.digest, &motion_id)
}

pub(super) fn validate(db: &Connection, p: &Preview, c: &Candidate, committed: bool) -> Result<()> {
    let v = &c.revision;
    ensure!(db.prepare("SELECT 1 FROM publish_items i JOIN publish_plans p USING(plan_id)
        JOIN publish_targets t USING(binding_rev) JOIN library l ON l.instance_epoch=t.epoch
        JOIN available_assets a ON i.asset_id=a.asset_id AND a.current_rev=i.asset_rev
        JOIN decisions d ON d.asset_id=i.asset_id AND d.asset_rev=i.asset_rev
        WHERE p.plan_id=?1 AND p.digest=?2 AND t.binding_rev=?3 AND t.active=1 AND l.library_id=?4 AND l.instance_epoch=?5
        AND i.item_id=?6 AND i.asset_id=?7 AND i.asset_rev=?8 AND i.decision_rev=?9
        AND d.decision_rev=i.decision_rev AND d.decision='select' AND a.state='complete' AND i.revoked=0
        AND (p.confirmed_at IS NOT NULL)=?10 AND p.expires_at=?11 AND p.expires_at>?12")?
        .exists(params![p.plan_id,p.digest,p.binding_rev,p.library_id,p.epoch,c.item_id,v.asset_id,v.asset_rev,v.decision_rev,committed,p.expires_at,now()])?,"发布项已撤销、过期或版本不符");
    ensure!(c.blocked.is_none() && !c.parts.is_empty(), "此项禁止发布");
    for (n, m) in c.parts.iter().enumerate() {
        ensure!(db.prepare("SELECT 1 FROM publish_members pm JOIN files f USING(file_id) JOIN asset_members m USING(file_id)
          WHERE pm.item_id=? AND pm.ordinal=? AND pm.part=? AND pm.file_id=? AND f.sha256=? AND f.bytes=? AND m.asset_id=? AND m.asset_rev=? AND m.role=? AND m.ext=?")?
          .exists(params![c.item_id,n,serde_json::to_string(m)?,m.file_id,m.sha256,m.bytes,v.asset_id,v.asset_rev,m.role,m.ext])?,"清单成员已变化");
    }
    Ok(())
}

impl Catalog {
    pub fn bind_publication(&mut self, op: &str, t: &mut dyn Transport) -> Result<Binding> {
        self.check_roots()?;
        let endpoint = t.endpoint().clone();
        ensure!(
            !endpoint.destination_id.is_empty()
                && !endpoint.credential_rev.is_empty()
                && endpoint.api_base.starts_with("https://")
                && endpoint.api_base.ends_with("/api")
                && !endpoint.api_base.contains(['?', '#', '@', '\\'])
                && !endpoint.api_base.chars().any(char::is_whitespace),
            "需完整 HTTPS API 基址和凭据版本"
        );
        if let Some(old) = receipt::<Binding>(&self.conn, "bind_publish", op, &endpoint)? {
            return binding(&self.conn, &old.binding_rev);
        }
        let probe = t.probe().map_err(|_| anyhow::anyhow!("目标只读核验失败"))?;
        ensure!(t.endpoint() == &endpoint, "目标已变化");
        self.check_roots()?;
        let result = Binding {
            binding_rev: id(),
            endpoint,
            probe,
        };
        let tx = self.conn.transaction()?;
        let old: Option<String> = tx
            .query_row(
                "SELECT binding_rev FROM publish_targets WHERE destination_id=? AND active=1",
                [&result.endpoint.destination_id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(old) = old {
            deactivate(&tx, &old)?;
        }
        tx.execute(
            "INSERT INTO publish_targets VALUES(?,?,?,?,1,?)",
            params![
                result.binding_rev,
                result.endpoint.destination_id,
                self.epoch,
                serde_json::to_string(&result)?,
                now()
            ],
        )?;
        save_receipt(&tx, "bind_publish", op, &result.endpoint, &result)?;
        bump(&tx)?;
        tx.commit()?;
        Ok(result)
    }

    pub fn publication_targets(&self) -> Result<Vec<Binding>> {
        self.check_roots()?;
        self.conn
            .prepare("SELECT binding_rev FROM publish_targets WHERE active=1 ORDER BY rowid DESC")?
            .query_map([], |r| r.get::<_, String>(0))?
            .map(|s| binding(&self.conn, &s?))
            .collect()
    }

    pub fn plan_publish(
        &mut self,
        op: &str,
        binding_rev: &str,
        album_id: &str,
        selected: &[Revision],
        ttl_seconds: u64,
    ) -> Result<Preview> {
        self.preview_publish(op, binding_rev, album_id, selected, ttl_seconds, false)
    }

    pub fn plan_publish_raw(
        &mut self,
        op: &str,
        binding_rev: &str,
        album_id: &str,
        selected: &[Revision],
        ttl_seconds: u64,
    ) -> Result<Preview> {
        self.preview_publish(op, binding_rev, album_id, selected, ttl_seconds, true)
    }

    fn preview_publish(
        &mut self,
        op: &str,
        binding_rev: &str,
        album_id: &str,
        selected: &[Revision],
        ttl_seconds: u64,
        raw: bool,
    ) -> Result<Preview> {
        self.check_roots()?;
        let request = (binding_rev, album_id, selected, ttl_seconds, raw);
        if let Some(old) = receipt(&self.conn, "plan_publish", op, &request)? {
            return Ok(old);
        }
        ensure!(
            !selected.is_empty() && (1..=86400).contains(&ttl_seconds),
            "请选择资产并设置一天内的有效期"
        );
        let target = binding(&self.conn, binding_rev)?;
        let album = private_album(&target.probe, album_id)?;
        let mut seen = HashSet::new();
        let mut items = Vec::new();
        for v in selected {
            ensure!(seen.insert(&v.asset_id), "重复选择的资产");
            items.push(super::media::candidate(
                self,
                v,
                &target.probe.compatibility,
                raw,
            ));
        }
        // Two different JPEGs may contain the same clip. Neither may be
        // allowed to claim the only matching server video for this plan.
        let mut clips = HashSet::new();
        let mut repeated = HashSet::new();
        for item in &items {
            if let Some(hash) = item
                .parts
                .first()
                .and_then(|p| p.embedded_motion_sha256.as_ref())
            {
                if !clips.insert(hash.clone()) {
                    repeated.insert(hash.clone());
                }
            }
        }
        for item in &mut items {
            if item
                .parts
                .first()
                .and_then(|p| p.embedded_motion_sha256.as_ref())
                .is_some_and(|hash| repeated.contains(hash))
            {
                item.blocked = Some("所选照片内嵌同一视频，需分别核对".into());
            }
        }
        let mut result = Preview {
            plan_id: id(),
            digest: String::new(),
            binding_rev: binding_rev.to_owned(),
            destination_id: target.endpoint.destination_id,
            library_id: self.library_id.clone(),
            epoch: self.epoch.clone(),
            api_base: target.endpoint.api_base,
            account_id: target.probe.account_id,
            album,
            expires_at: now() + ttl_seconds as i64,
            items,
        };
        result.digest = seal(&result)?;
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO publish_plans VALUES(?,?,?,?,?,NULL)",
            params![
                result.plan_id,
                binding_rev,
                serde_json::to_string(&result)?,
                result.digest,
                result.expires_at
            ],
        )?;
        for c in &result.items {
            let v = &c.revision;
            tx.execute("INSERT INTO publish_items(item_id,plan_id,asset_id,asset_rev,decision_rev,state,reason)
              VALUES(?,?,?,?,?,?,?)",params![c.item_id,result.plan_id,v.asset_id,v.asset_rev,v.decision_rev,if c.blocked.is_some(){"blocked"}else{"preview"},c.blocked])?;
            for (n, part) in c.parts.iter().enumerate() {
                tx.execute(
                    "INSERT INTO publish_members(item_id,file_id,ordinal,part) VALUES(?,?,?,?)",
                    params![c.item_id, part.file_id, n, serde_json::to_string(part)?],
                )?;
            }
        }
        save_receipt(&tx, "plan_publish", op, &request, &result)?;
        bump(&tx)?;
        tx.commit()?;
        Ok(result)
    }

    pub fn commit_publish(&mut self, op: &str, plan_id: &str, expected: &str) -> Result<Report> {
        self.check_roots()?;
        let request = (plan_id, expected);
        if let Some(old) = receipt(&self.conn, "commit_publish", op, &request)? {
            return Ok(old);
        }
        let report = load(&self.conn, plan_id)?;
        let p = &report.plan;
        ensure!(
            p.digest == expected && !report.confirmed && !p.items.is_empty(),
            "请重新审阅计划"
        );
        ensure!(
            p.items.iter().all(|c| c.blocked.is_none()),
            "包含阻止项，请明确移除后重新预览"
        );
        let target = binding(&self.conn, &p.binding_rev)?;
        for c in &p.items {
            validate(&self.conn, p, c, false)?;
            super::media::recheck(self, c, &target.probe.compatibility)?;
        }
        let tx = self.conn.transaction()?;
        for c in &p.items {
            validate(&tx, p, c, false)?;
        }
        ensure!(
            tx.execute(
                "UPDATE publish_plans SET confirmed_at=? WHERE plan_id=? AND confirmed_at IS NULL",
                params![now(), plan_id]
            )? == 1,
            "发布计划无法确认"
        );
        ensure!(tx.execute("UPDATE publish_items SET state='queued' WHERE plan_id=? AND state='preview' AND revoked=0",[plan_id])?==p.items.len(),"部分授权已变化");
        let committed = load(&tx, plan_id)?;
        save_receipt(&tx, "commit_publish", op, &request, &committed)?;
        bump(&tx)?;
        tx.commit()?;
        Ok(committed)
    }

    pub fn cancel_publication(
        &mut self,
        op: &str,
        plan_id: &str,
        item_id: Option<&str>,
    ) -> Result<Report> {
        self.check_roots()?;
        let request = (plan_id, item_id);
        if let Some(old) = receipt(&self.conn, "cancel_publish", op, &request)? {
            return Ok(old);
        }
        let tx = self.conn.transaction()?;
        ensure!(
            tx.prepare(
                "SELECT 1 FROM publish_items WHERE plan_id=?1 AND (?2 IS NULL OR item_id=?2)"
            )?
            .exists(params![plan_id, item_id])?,
            "找不到计划项"
        );
        let changes=tx.execute("UPDATE publish_items SET revoked=1,reason='已撤销授权' WHERE plan_id=?1 AND (?2 IS NULL OR item_id=?2) AND revoked=0 AND state NOT IN ('verified','blocked')",params![plan_id,item_id])?;
        let report = load(&tx, plan_id)?;
        save_receipt(&tx, "cancel_publish", op, &request, &report)?;
        if changes > 0 {
            bump(&tx)?;
        }
        tx.commit()?;
        Ok(report)
    }

    pub fn publication(&self, plan_id: &str) -> Result<Report> {
        self.check_roots()?;
        load(&self.conn, plan_id)
    }

    pub fn publications(&self) -> Result<Vec<Report>> {
        self.check_roots()?;
        self.conn
            .prepare("SELECT plan_id FROM publish_plans ORDER BY rowid DESC")?
            .query_map([], |r| r.get::<_, String>(0))?
            .map(|r| load(&self.conn, &r?))
            .collect()
    }
}
