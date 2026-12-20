//! The desktop owns the file handles. Here we bind identities, eligibility,
//! content and the reviewed order, not path strings from the renderer.
use super::*;
use crate::decisions::{Asset, Revision, current_asset};
use std::collections::HashSet;

fn asset(db: &Connection, r: &Revision) -> Result<Asset> {
    let a = current_asset(db, &r.asset_id)?;
    ensure!(
        a.asset_rev == r.asset_rev && a.decision_rev == r.decision_rev,
        "资产或决定已变化"
    );
    Ok(a)
}

fn excluded(db: &Connection, r: &Revision) -> Result<bool> {
    // Follow all prior revisions of a merged ancestor. A reimport with no
    // lineage must also inherit the exclusion through any shared content.
    Ok(db
        .prepare_cached(
            "WITH RECURSIVE ancestors(id) AS (
    SELECT ?1 UNION SELECT l.old_id FROM asset_lineage l JOIN ancestors a ON l.new_id=a.id
  )
  SELECT 1 FROM ai_exclusions WHERE asset_id IN (SELECT id FROM ancestors)
   OR content_digest IN (
     SELECT sha256 FROM asset_members JOIN files USING(file_id) WHERE asset_id=?1 AND asset_rev=?2
   ) LIMIT 1",
        )?
        .exists(params![r.asset_id, r.asset_rev])?)
}

pub(super) fn freeze(db: &Connection, r: &Revision) -> Result<Frozen> {
    let a = asset(db, r)?;
    ensure!(
        a.decision != "reject" && a.state == "complete" && !excluded(db, r)?,
        "仅复评完整且未被排除的候选"
    );
    let mut main = a
        .members
        .iter()
        .filter(|m| matches!(m.role.as_str(), "photo" | "still" | "embedded"));
    let m = main.next().context("缺少静态封面")?;
    let motion = a.members.iter().find(|x| x.role == "motion");
    // Eligibility only. The host must separately verify/decode the primary
    // HEIC item from the locked original, including transforms and colour.
    let heic_pair =
        m.ext == "heic" && m.role == "still" && motion.is_some_and(|clip| clip.ext == "mov");
    ensure!(
        main.next().is_none()
            && (matches!(m.ext.as_str(), "jpg" | "jpeg" | "png") || heic_pair)
            && (m.role != "embedded" || m.ext != "png"),
        "仅支持 JPEG、静态 PNG 和已核验的 HEIC + MOV 封面"
    );
    ensure!(
        a.members.iter().filter(|x| x.role == "motion").count() == usize::from(m.role == "still")
            && a.members.iter().all(|x| matches!(
                x.role.as_str(),
                "photo" | "still" | "embedded" | "motion" | "sidecar" | "raw"
            )),
        "成员角色冲突"
    );
    let mut files = Vec::new();
    let mut primary = None;
    let mut motion_sha = None;
    for file in &a.members {
        let hash:String=db.query_row(
     "SELECT sha256 FROM files JOIN locations USING(file_id) CROSS JOIN library
     WHERE file_id=? AND bytes=? AND locations.health='healthy' AND locations.root_id=library.root_id",
     params![file.file_id,file.bytes],|row|row.get(0)).context("原件未核验")?;
        if file.file_id == m.file_id {
            primary = Some(hash.clone());
        }
        if file.role == "embedded"
            || (file.role == "motion" && matches!(file.ext.as_str(), "mov" | "mp4"))
        {
            motion_sha = Some(hash.clone());
        }
        files.push((&file.file_id, &file.role, file.ordinal, hash, file.bytes));
    }
    Ok(Frozen {
        revision: r.clone(),
        file_id: m.file_id.clone(),
        sha256: primary.context("封面不可用")?,
        motion_sha,
        role: m.role.clone(),
        ext: m.ext.clone(),
        bytes: m.bytes,
        members_digest: digest(&serde_json::to_vec(&files)?),
    })
}

impl Catalog {
    pub fn review_freeze(&self, r: &Revision) -> Result<Frozen> {
        self.check_roots()?;
        let frozen = freeze(&self.conn, r)?;
        self.file_path(&frozen.file_id)?;
        if frozen.role == "still" {
            let clip: String = self.conn.query_row(
                "SELECT file_id FROM asset_members WHERE asset_id=? AND asset_rev=? AND role='motion'",
                params![r.asset_id, r.asset_rev],
                |row| row.get(0),
            )?;
            self.file_path(&clip)?;
        }
        Ok(frozen)
    }

    pub fn review_excluded(&self, r: &Revision) -> Result<bool> {
        asset(&self.conn, r)?;
        excluded(&self.conn, r)
    }

    pub fn review_exclude(
        &mut self,
        op: &str,
        rows: &[Revision],
        blocked: bool,
        now: i64,
    ) -> Result<()> {
        ensure!(!rows.is_empty() && rows.len() <= 10_000, "排除范围无效");
        self.check_roots()?;
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let arg = (rows, blocked);
        let kind = "review_exclude";
        if receipt::<()>(&tx, kind, op, &arg)?.is_some() {
            return Ok(());
        }
        for r in rows {
            asset(&tx, r)?;
            if blocked {
                ensure!(
                    tx.execute(
                        "INSERT OR IGNORE INTO ai_exclusions
          SELECT f.sha256,m.asset_id,m.asset_rev FROM asset_members m JOIN files f USING(file_id)
          WHERE m.asset_id=? AND m.asset_rev=?",
                        params![r.asset_id, r.asset_rev]
                    )? > 0
                        || excluded(&tx, r)?,
                    "无法排除此成员"
                );
            } else {
                tx.execute("DELETE FROM ai_exclusions WHERE asset_id=?", [&r.asset_id])?;
            }
        }
        // Never lift an exclusion on a different item merely because it shares
        // pixels with the selection.
        if !blocked {
            for r in rows {
                ensure!(!excluded(&tx, r)?, "另有同源或合并前的排除项，仍禁止外发");
            }
        }
        ledger::invalidate(&tx, now, true)?;
        bump(&tx)?;
        save_receipt(&tx, kind, op, &arg, &())?;
        tx.commit()?;
        Ok(())
    }

    pub fn review_plan(
        &self,
        session: &str,
        context_digest: &str,
        groups: Vec<Group>,
        now: i64,
    ) -> Result<Plan> {
        self.plan_for_review(session, context_digest, groups, now, false)
    }

    /// Pilot images must be generated inside the trusted native host. They
    /// have no catalog members and cannot be mixed with a user's selection.
    pub fn review_pilot_plan(
        &self,
        session: &str,
        context_digest: &str,
        groups: Vec<Group>,
        now: i64,
    ) -> Result<Plan> {
        self.plan_for_review(session, context_digest, groups, now, true)
    }

    fn plan_for_review(
        &self,
        session: &str,
        context: &str,
        groups: Vec<Group>,
        now: i64,
        pilot: bool,
    ) -> Result<Plan> {
        self.check_roots()?;
        ensure!(
            !session.is_empty() && !context.is_empty() && (1..=8).contains(&groups.len()),
            "预演范围无效"
        );
        let (paused, fence) = self.analysis_generation()?;
        ensure!(!paused, "分析已暂停");
        let mut total_micros = 0;
        let mut seen = HashSet::new();
        let mut requests = Vec::new();
        for group in groups {
            let count = group.jpeg_sha.len();
            ensure!(
                (2..=4).contains(&count)
                    && (if pilot {
                        group.members.is_empty()
                    } else {
                        group.members.len() == count
                    }),
                "每组需要两至四张完整封面"
            );
            ensure!(
                !group.refresh || group.mode == Mode::Send,
                "只有发送请求允许强制刷新"
            );
            ensure!(
                valid_digest(&group.request_key)
                    && valid_digest(&group.set_key)
                    && group.jpeg_sha.iter().all(|s| valid_digest(s))
                    && (group.cache_digest.is_some() == (group.mode == Mode::CacheOnly))
                    && group.cache_digest.as_ref().is_none_or(|s| valid_digest(s)),
                "复评摘要无效"
            );
            for m in &group.members {
                ensure!(
                    self.review_freeze(&m.revision)? == *m
                        && seen.insert(m.revision.asset_id.clone()),
                    "成员已失效或重复"
                );
            }
            let intent_key = group.intent(self.library_id())?;
            let reserved_micros = if group.mode == Mode::Send {
                ledger::estimate(count + group.frames.len())?
            } else {
                0
            };
            total_micros += reserved_micros;
            requests.push(Request {
                request_id: id(),
                intent_key,
                reserved_micros,
                group,
            });
        }
        let generation = ledger::generation(&self.conn)?;
        let expires_at = ledger::deadline(now)?;
        let mut plan = Plan {
            plan_id: id(),
            pilot,
            seq: self.change_seq()?,
            generation,
            expires_at,
            created: now,
            total_micros,
            requests,
            epoch: self.epoch().into(),
            library_id: self.library_id().into(),
            fence,
            context_digest: digest(context.as_bytes()),
            session_digest: digest(session.as_bytes()),
            digest: String::new(),
        };
        plan.digest = plan.seal()?;
        Ok(plan)
    }
}

pub(super) fn valid_digest(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl Plan {
    fn seal(&self) -> Result<String> {
        Ok(digest(&serde_json::to_vec(&(
            "p11-views-confirm-v1",
            ledger::PRICE_REV,
            &self.plan_id,
            self.pilot,
            &self.library_id,
            &self.epoch,
            &self.session_digest,
            &self.context_digest,
            self.generation,
            self.seq,
            self.fence,
            self.created,
            self.expires_at,
            &self.requests,
            self.total_micros,
        ))?))
    }

    pub(super) fn check_seal(&self, session: &str) -> Result<()> {
        ensure!(
            self.session_digest == digest(session.as_bytes()) && self.digest == self.seal()?,
            "计划内容或会话已变化"
        );
        Ok(())
    }
    pub(super) fn check_current(&self, db: &Connection) -> Result<()> {
        ensure!(self.digest==self.seal()? && seq(db)?==self.seq && ledger::generation(db)?==self.generation &&
    db.prepare("SELECT 1 FROM library CROSS JOIN analysis_settings WHERE library_id=? AND instance_epoch=? AND paused=0 AND fence=?")?
     .exists(params![self.library_id,self.epoch,self.fence])?,"复评授权已失效");
        for m in self.requests.iter().flat_map(|r| &r.group.members) {
            ensure!(freeze(db, &m.revision)? == *m, "成员身份已变化");
        }
        Ok(())
    }
    pub(super) fn reveal(&self, db: &Connection) -> Result<()> {
        let assets = self
            .requests
            .iter()
            .filter(|r| r.group.mode != Mode::LocalOnly)
            .flat_map(|r| &r.group.members)
            .map(|m| asset(db, &m.revision))
            .collect::<Result<Vec<_>>>()?;
        crate::analysis::trials::reveal(db, &assets)
    }
}
