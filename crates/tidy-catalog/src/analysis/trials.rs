//! Neutral, explicit full-group labels. The trial is allocated before any
//! comparison is made. Reports use only frozen membership and the rule baseline.
use super::*;
use evaluation::{Metrics, ReferenceGroup};

mod events;
pub(crate) use events::mark_history;
pub(super) use events::{Events, guard_preference, invalidate_if_linked, reveal};

const PROTOCOL: &str = "vision-v1/rules-1/events-1";

pub(crate) const SCHEMA: &str = r#"
CREATE TABLE ai_trials(
 trial_id TEXT PRIMARY KEY, protocol TEXT NOT NULL, split TEXT NOT NULL CHECK(split IN ('train','dev','test')),
 state TEXT NOT NULL CHECK(state IN ('open','sealed','consumed','withdrawn','invalid')),
 created_seq INTEGER NOT NULL, change_seq INTEGER NOT NULL, membership_digest TEXT NOT NULL
) STRICT;
CREATE TABLE ai_event_links(
 asset_id TEXT NOT NULL, group_id TEXT NOT NULL,
 PRIMARY KEY(asset_id,group_id)
);
CREATE TABLE ai_trial_members(
 trial_id TEXT NOT NULL REFERENCES ai_trials(trial_id), group_id TEXT NOT NULL, event_id TEXT NOT NULL,
 ordinal INTEGER NOT NULL, asset_id TEXT NOT NULL, asset_rev INTEGER NOT NULL, decision_rev INTEGER NOT NULL,
 primary_file TEXT REFERENCES files(file_id), motion_file TEXT REFERENCES files(file_id),
 blocked INTEGER NOT NULL CHECK(blocked IN (0,1)),
 PRIMARY KEY(trial_id,group_id,asset_id), UNIQUE(trial_id,ordinal),
 FOREIGN KEY(asset_id,asset_rev) REFERENCES asset_versions(asset_id,asset_rev)
) STRICT;
CREATE INDEX ai_trial_events ON ai_trial_members(event_id);
CREATE INDEX ai_trial_assets ON ai_trial_members(asset_id,asset_rev);
CREATE TABLE ai_choices(
 trial_id TEXT NOT NULL REFERENCES ai_trials(trial_id), group_id TEXT NOT NULL,
 first_id TEXT NOT NULL, first_rev INTEGER NOT NULL, second_id TEXT NOT NULL, second_rev INTEGER NOT NULL,
 winner TEXT CHECK(winner IN (first_id,second_id)), elapsed_ms INTEGER NOT NULL CHECK(elapsed_ms BETWEEN 0 AND 86400000),
 change_seq INTEGER NOT NULL, CHECK(first_id<second_id),
 PRIMARY KEY(first_id,first_rev,second_id,second_rev), UNIQUE(trial_id,group_id),
 FOREIGN KEY(trial_id,group_id,first_id) REFERENCES ai_trial_members(trial_id,group_id,asset_id),
 FOREIGN KEY(trial_id,group_id,second_id) REFERENCES ai_trial_members(trial_id,group_id,asset_id)
) STRICT;
CREATE TABLE ai_gold(
 trial_id TEXT NOT NULL REFERENCES ai_trials(trial_id), group_id TEXT NOT NULL,
 status TEXT NOT NULL CHECK(status IN ('choose','none','skip')), winner TEXT,
 acceptable TEXT NOT NULL CHECK(json_valid(acceptable)), required TEXT NOT NULL CHECK(json_valid(required)),
 elapsed_ms INTEGER NOT NULL CHECK(elapsed_ms BETWEEN 0 AND 86400000), change_seq INTEGER NOT NULL,
 PRIMARY KEY(trial_id,group_id), CHECK((status='choose')=(winner IS NOT NULL)),
 FOREIGN KEY(trial_id,group_id,winner) REFERENCES ai_trial_members(trial_id,group_id,asset_id)
) STRICT;
CREATE TABLE ai_exposures(
 asset_id TEXT NOT NULL, asset_rev INTEGER NOT NULL, first_seen_seq INTEGER NOT NULL,
 exposure_seq INTEGER NOT NULL CHECK(exposure_seq>0), source TEXT NOT NULL CHECK(source IN ('legacy','recommendation')),
 PRIMARY KEY(asset_id,asset_rev),
 FOREIGN KEY(asset_id,asset_rev) REFERENCES asset_versions(asset_id,asset_rev)
) STRICT;
"#;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrialPlan {
    pub seq: i64,
    pub split: String,
    pub groups: Vec<Vec<Revision>>,
    /// Equal labels join separate bursts. Distinct labels can never split evidence.
    #[serde(default)]
    pub events: Vec<u8>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Trial {
    pub trial_id: String,
    pub split: String,
    pub state: String,
    pub seq: i64,
    pub groups: Vec<TrialGroup>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrialGroup {
    pub group_id: String,
    pub event_id: String,
    pub members: Vec<Revision>,
    pub status: String,
    pub blocked: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct TrialChoice {
    pub seq: i64,
    pub trial_id: String,
    #[serde(default)]
    pub group_id: String,
    pub action: String,
    pub first: Option<String>,
    #[serde(default)]
    pub acceptable: Vec<String>,
    #[serde(default)]
    pub required: Vec<String>,
    #[serde(default)]
    pub elapsed_ms: u64,
}

pub(super) fn reset_models(conn: &Connection, clear: bool) -> Result<()> {
    conn.execute(
        "UPDATE ai_model_runs SET active=0,revocation_reason=? WHERE active=1",
        [if clear { "cleared" } else { "rollback" }],
    )?;
    conn.execute(
        "UPDATE ai_policy SET rank_generation=rank_generation+1 WHERE singleton=1",
        [],
    )?;
    if clear {
        crate::review::revoke_session(conn)?;
        conn.execute(
            "UPDATE ai_policy SET review_generation=review_generation+1 WHERE singleton=1",
            [],
        )?;
    }
    Ok(())
}

#[derive(Serialize)]
struct Member {
    group_id: String,
    event_id: String,
    revision: Revision,
    primary: Option<String>,
    motion: Option<String>,
    blocked: bool,
}

fn freeze(conn: &Connection, plan: &TrialPlan, graph: &Events) -> Result<Vec<Member>> {
    let train = plan.split == "train";
    let mut members = Vec::new();
    let mut identities = HashMap::new();
    let mut event_ids = HashMap::new();
    let mut motions = HashMap::new();
    let mut ambiguous = HashSet::new();
    let mut comparisons = HashSet::new();
    let mut allocated = HashSet::new();
    for group in &plan.groups {
        ensure!(
            !group.is_empty() && (!train || group.len() == 2),
            "真实组不能为空，训练必须明确指定两项"
        );
        let event = graph.allocate(&group[0].asset_id)?;
        let event_id = event_ids.entry(event).or_insert_with(id);
        let group_id = id();
        let mut frozen = vec![];
        let mut seen = HashSet::new();
        for revision in group {
            ensure!(seen.insert(&revision.asset_id), "组内重复选择同一资产");
            ensure!(
                train || allocated.insert(&revision.asset_id),
                "不同真实组不能包含同一资产"
            );
            let asset = ensure_revision(conn, revision)?;
            ensure!(
                asset.state != "retired" && asset.decision != "reject",
                "请先恢复被剔除的资产"
            );
            let primary = asset
                .members
                .iter()
                .find(|m| matches!(m.role.as_str(), "photo" | "still" | "embedded"))
                .filter(|_| asset.state == "complete")
                .map(|m| m.file_id.clone());
            let motion = asset
                .members
                .iter()
                .find(|m| m.role == "motion")
                .map(|m| m.file_id.clone());
            if let Some(file) = primary.as_ref() {
                let key = (file.clone(), motion.clone());
                if let Some((prior, owner)) = identities.get(&key) {
                    if !train && prior == &group_id {
                        // One content class, one vote, even with several sidecars.
                        continue;
                    }
                    ensure!(
                        train && owner == &asset.asset_id,
                        "不同组不能重复标注同一原件"
                    );
                }
                identities.insert(key, (group_id.clone(), asset.asset_id.clone()));
                if motions
                    .insert(file.clone(), motion.clone())
                    .is_some_and(|seen| seen != motion)
                {
                    ambiguous.insert(file.clone());
                }
            }
            frozen.push(Member {
                group_id: group_id.clone(),
                event_id: event_id.clone(),
                revision: revision.clone(),
                blocked: primary.is_none(),
                primary,
                motion,
            });
        }
        if train {
            let mut pair = [&group[0].asset_id, &group[1].asset_id];
            pair.sort_unstable();
            ensure!(comparisons.insert(pair), "同一对不能重复比较");
            ensure!(
                frozen[0].primary != frozen[1].primary,
                "相同封面不能参与训练比较"
            );
        }
        frozen.sort_by_cached_key(|_| id());
        members.extend(frozen);
    }
    for m in &mut members {
        m.blocked |= m.primary.as_ref().is_some_and(|p| ambiguous.contains(p));
        ensure!(!train || !m.blocked, "训练只接受两张可独立比较的完整主图");
    }
    Ok(members)
}

fn read_trial(conn: &Connection, key: &str, graph: &Events) -> Result<Trial> {
    let (split,state,protocol,at,expected):(String,String,String,i64,String)=conn.query_row(
        "SELECT split,state,protocol,change_seq,membership_digest FROM ai_trials WHERE trial_id=?",
        [key],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?)))?;
    let mut trial = Trial {
        trial_id: key.into(),
        split,
        state,
        seq: seq(conn)?,
        groups: vec![],
    };
    let mut stmt=conn.prepare(
        "SELECT m.group_id,m.event_id,m.asset_id,m.asset_rev,m.decision_rev,m.primary_file,m.motion_file,m.blocked,
                coalesce(g.status,CASE WHEN c.group_id IS NULL THEN 'pending' WHEN c.winner IS NULL THEN 'skip' ELSE 'choose' END),
                a.current_rev,a.state,d.decision_rev,d.decision
         FROM ai_trial_members m
         LEFT JOIN ai_gold g USING(trial_id,group_id)
         LEFT JOIN ai_choices c USING(trial_id,group_id)
         JOIN available_assets a ON a.asset_id=m.asset_id
         LEFT JOIN decisions d ON d.asset_id=m.asset_id AND d.asset_rev=m.asset_rev
         WHERE m.trial_id=? ORDER BY m.ordinal")?;
    let mut rows = stmt.query([key])?;
    let mut members = vec![];
    let mut invalid = protocol != PROTOCOL;
    while let Some(r) = rows.next()? {
        let revision = Revision {
            asset_id: r.get(2)?,
            asset_rev: r.get(3)?,
            decision_rev: r.get(4)?,
        };
        let member = Member {
            group_id: r.get(0)?,
            event_id: r.get(1)?,
            revision,
            primary: r.get(5)?,
            motion: r.get(6)?,
            blocked: r.get(7)?,
        };
        let rev = &member.revision;
        let state: String = r.get(10)?;
        invalid |= graph.conflict(&rev.asset_id, at)?
            || r.get::<_, i64>(9)? != rev.asset_rev
            || state == "retired"
            || (!member.blocked && state != "complete")
            || (trial.state == "open" && r.get::<_, Option<i64>>(11)? != Some(rev.decision_rev))
            || (trial.state == "sealed"
                && trial.split == "dev"
                && r.get::<_, Option<String>>(12)?
                    .is_none_or(|d| d == "reject"));
        if trial
            .groups
            .last()
            .is_none_or(|g| g.group_id != member.group_id)
        {
            trial.groups.push(TrialGroup {
                group_id: member.group_id.clone(),
                event_id: member.event_id.clone(),
                status: match r.get::<_, String>(8)? {
                    s if trial.split == "test" && s != "pending" => "done".into(),
                    s => s,
                },
                members: vec![],
                blocked: false,
            });
        }
        let group = trial.groups.last_mut().context("试验缺少真实组")?;
        group.members.push(rev.clone());
        group.blocked |= member.blocked;
        members.push(member);
    }
    if (invalid || members.is_empty() || digest(&serde_json::to_vec(&members)?) != expected)
        && trial.state != "withdrawn"
    {
        trial.state = "invalid".into();
    }
    Ok(trial)
}

fn mutate(conn: &Connection, trial: &Trial, input: &TrialChoice, graph: &Events) -> Result<()> {
    ensure!(input.elapsed_ms <= 86_400_000, "耗时超出范围");
    let key = &trial.trial_id;
    let version = bump(conn)?;
    if input.action == "withdraw" {
        ensure!(
            trial.state != "withdrawn"
                && input.group_id.is_empty()
                && input.first.is_none()
                && input.acceptable.is_empty()
                && input.required.is_empty(),
            "撤回试验不能指定组或答案"
        );
        conn.execute("DELETE FROM ai_choices WHERE trial_id=?", [key])?;
        conn.execute("DELETE FROM ai_gold WHERE trial_id=?", [key])?;
        conn.execute("DELETE FROM ai_history WHERE report_id=?", [key])?;
        conn.execute(
            "UPDATE ai_trials SET state='withdrawn',change_seq=? WHERE trial_id=?",
            params![version, key],
        )?;
        reset_models(conn, false)?;
        return Ok(());
    }
    ensure!(
        matches!(trial.state.as_str(), "open" | "sealed"),
        "试验已失效、已撤回或已查看成绩"
    );
    for r in trial.groups.iter().flat_map(|g| &g.members) {
        ensure!(
            !graph.exposed(&r.asset_id)?,
            "已查看推荐，不能再更正独立标注"
        );
    }
    let group = trial
        .groups
        .iter()
        .find(|g| g.group_id == input.group_id)
        .context("试验中没有该组")?;
    for member in &group.members {
        ensure_revision(conn, member)?;
    }
    let train = trial.split == "train";
    let choose = input.action == "choose";
    ensure!(
        choose || input.action == "skip" || (!train && input.action == "none"),
        "标注操作无效"
    );
    ensure!(
        !group.blocked || input.action == "skip",
        "本组无法仅凭静态主图可靠判断，请跳过"
    );
    ensure!(choose == input.first.is_some(), "请明确选择一张首选");
    ensure!(
        (choose && !train) || (input.acceptable.is_empty() && input.required.is_empty()),
        "该操作不能记录可接受或必留集合"
    );
    let allowed = group
        .members
        .iter()
        .map(|r| r.asset_id.as_str())
        .collect::<HashSet<_>>();
    let mut acceptable = input.acceptable.clone();
    for list in [&acceptable, &input.required] {
        let mut seen = HashSet::new();
        ensure!(
            list.iter()
                .all(|s| allowed.contains(s.as_str()) && seen.insert(s)),
            "可接受或必留集合包含重复或组外成员"
        );
    }
    if let Some(first) = &input.first {
        ensure!(allowed.contains(first.as_str()), "首选必须属于当前组");
        if !acceptable.contains(first) {
            acceptable.push(first.clone())
        }
    }
    if train {
        let (mut a, mut b) = (&group.members[0], &group.members[1]);
        if a.asset_id > b.asset_id {
            std::mem::swap(&mut a, &mut b);
        }
        conn.execute(
            "INSERT INTO ai_choices VALUES(?,?,?,?,?,?,?,?,?)
            ON CONFLICT(trial_id,group_id) DO UPDATE SET winner=excluded.winner,
                elapsed_ms=excluded.elapsed_ms,change_seq=excluded.change_seq",
            params![
                key,
                input.group_id,
                a.asset_id,
                a.asset_rev,
                b.asset_id,
                b.asset_rev,
                input.first,
                input.elapsed_ms,
                version
            ],
        )?;
    } else {
        conn.execute("INSERT INTO ai_gold VALUES(?,?,?,?,?,?,?,?)
            ON CONFLICT(trial_id,group_id) DO UPDATE SET status=excluded.status,winner=excluded.winner,
                acceptable=excluded.acceptable,required=excluded.required,
                elapsed_ms=excluded.elapsed_ms,change_seq=excluded.change_seq",
            params![key,input.group_id,input.action,input.first,serde_json::to_string(&acceptable)?,
                serde_json::to_string(&input.required)?,input.elapsed_ms,version])?;
    }
    if group.status != "pending" {
        reset_models(conn, false)?;
    }
    let sealed = trial
        .groups
        .iter()
        .all(|g| g.group_id == group.group_id || g.status != "pending");
    conn.execute(
        "UPDATE ai_trials SET state=?,change_seq=? WHERE trial_id=?",
        params![if sealed { "sealed" } else { "open" }, version, key],
    )?;
    Ok(())
}

impl Catalog {
    /// The caller supplies group boundaries from the neutral timeline, not
    /// answers or suggested groups. The catalog owns event ids and permutation.
    pub fn trial_open(&mut self, op: &str, input: &TrialPlan) -> Result<Trial> {
        self.check_roots()?;
        let tx = self.conn.transaction()?;
        if let Some(key) = receipt::<String>(&tx, "trial_open", op, input)? {
            return read_trial(&tx, &key, &Events::collect(&tx, &[])?);
        }
        ensure!(seq(&tx)? == input.seq, "图库视图已变化，请重新加载");
        ensure!(
            matches!(input.split.as_str(), "train" | "dev" | "test"),
            "试验用途无效"
        );
        ensure!(
            (1..=128).contains(&input.groups.len())
                && input.groups.iter().map(Vec::len).sum::<usize>() <= 1024,
            "每次试验需包含 1–128 个组，最多 1024 张"
        );
        let graph = if input.events.is_empty() {
            Events::collect(&tx, &input.groups)?
        } else {
            ensure!(input.events.len() == input.groups.len(), "请逐组核对事件");
            let mut joined = HashMap::<u8, Vec<Revision>>::new();
            for (&label, group) in input.events.iter().zip(&input.groups) {
                ensure!((1..=128).contains(&label), "事件编号须为 1–128");
                joined.entry(label).or_default().extend_from_slice(group);
            }
            Events::collect(&tx, &joined.into_values().collect::<Vec<_>>())?
        };
        let members = freeze(&tx, input, &graph)?;
        let key = id();
        let version = bump(&tx)?;
        tx.execute(
            "INSERT INTO ai_trials VALUES(?,?,?,'open',?,?,?)",
            params![
                key,
                PROTOCOL,
                input.split,
                version,
                version,
                digest(&serde_json::to_vec(&members)?)
            ],
        )?;
        for (ordinal, m) in members.iter().enumerate() {
            let r = &m.revision;
            tx.execute(
                "INSERT INTO ai_trial_members VALUES(?,?,?,?,?,?,?,?,?,?)",
                params![
                    key,
                    m.group_id,
                    m.event_id,
                    ordinal,
                    r.asset_id,
                    r.asset_rev,
                    r.decision_rev,
                    m.primary,
                    m.motion,
                    m.blocked
                ],
            )?;
        }
        let trial = read_trial(&tx, &key, &Events::collect(&tx, &[])?)?;
        ensure!(trial.state == "open", "试验成员状态已变化");
        save_receipt(&tx, "trial_open", op, input, &key)?;
        tx.commit()?;
        Ok(trial)
    }

    pub fn trial_list(&self) -> Result<Vec<Trial>> {
        self.check_roots()?;
        let tx = self.conn.unchecked_transaction()?;
        let keys = tx
            .prepare("SELECT trial_id FROM ai_trials ORDER BY created_seq DESC")?
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if keys.is_empty() {
            return Ok(vec![]);
        }
        let graph = Events::collect(&tx, &[])?;
        keys.iter()
            .map(|key| read_trial(&tx, key, &graph))
            .collect()
    }

    pub fn trial_choice(&mut self, op: &str, input: &TrialChoice) -> Result<Trial> {
        self.check_roots()?;
        let tx = self.conn.transaction()?;
        let graph = Events::collect(&tx, &[])?;
        if let Some(key) = receipt::<String>(&tx, "trial_choice", op, input)? {
            return read_trial(&tx, &key, &graph);
        }
        ensure!(seq(&tx)? == input.seq, "图库视图已变化，请重新加载");
        let trial = read_trial(&tx, &input.trial_id, &graph)?;
        mutate(&tx, &trial, input, &graph)?;
        save_receipt(&tx, "trial_choice", op, input, &trial.trial_id)?;
        let result = read_trial(&tx, &trial.trial_id, &graph)?;
        tx.commit()?;
        Ok(result)
    }

    /// P8 reports are frozen on first read. Never unseal the test partition.
    pub fn trial_report(&mut self, key: &str, profile: &Profile) -> Result<Metrics> {
        self.check_roots()?;
        ensure!(*profile == Profile::default(), "试验仅支持预注册的本地规则");
        let tx = self.conn.transaction()?;
        let trial = read_trial(&tx, key, &Events::collect(&tx, &[])?)?;
        ensure!(trial.split == "dev", "仅开发事件可查看报告，测试集尚未解封");
        if trial.state == "consumed" {
            let summary: String = tx.query_row(
                "SELECT summary FROM ai_history WHERE report_id=? AND protocol=?",
                params![key, PROTOCOL],
                |r| r.get(0),
            )?;
            return Ok(serde_json::from_str(&summary)?);
        }
        ensure!(
            trial.state == "sealed",
            "请先完成所有组的标注并核对试验状态"
        );
        ensure!(!settings(&tx)?.0, "分析已暂停，请恢复分析后生成报告");
        let ids = trial
            .groups
            .iter()
            .flat_map(|g| g.members.iter().map(|r| r.asset_id.clone()))
            .collect();
        let predictions = shortlist::trial_predictions(&tx, &ids, profile)?;
        let mut refs = Vec::new();
        for group in trial.groups {
            let (first, a, r): (Option<String>, String, String) = tx.query_row(
                "SELECT winner,acceptable,required FROM ai_gold WHERE trial_id=? AND group_id=?",
                params![key, group.group_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
            refs.push(ReferenceGroup {
                event_id: group.event_id,
                group_id: group.group_id,
                members: group.members.into_iter().map(|r| r.asset_id).collect(),
                first,
                acceptable: serde_json::from_str(&a)?,
                required: serde_json::from_str(&r)?,
                skip: group.status == "skip",
            });
        }
        let report = evaluation::evaluate(&refs, &predictions)?;
        tx.execute(
            "INSERT INTO ai_history VALUES(?,?,?)",
            params![key, PROTOCOL, serde_json::to_string(&report)?],
        )?;
        // Keep the seal's original change_seq for the exposure cutoff.
        tx.execute(
            "UPDATE ai_trials SET state='consumed' WHERE trial_id=?",
            [key],
        )?;
        bump(&tx)?;
        tx.commit()?;
        Ok(report)
    }
}
