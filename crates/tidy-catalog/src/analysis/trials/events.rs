//! One conservative event graph, built before filtering or decoding. Persistent
//! ids join versions. Both the legacy learner and trial allocator use this graph.
use super::*;
use chrono::NaiveDateTime;

#[derive(Default)]
struct Links {
    ids: HashMap<String, usize>,
    parent: Vec<usize>,
}

impl Links {
    fn index(&mut self, key: String) -> usize {
        *self.ids.entry(key).or_insert_with(|| {
            let i = self.parent.len();
            self.parent.push(i);
            i
        })
    }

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

    fn connect(&mut self, conn: &Connection, sql: &str) -> Result<()> {
        let mut stmt = conn.prepare(sql)?;
        let mut rows = stmt.query([])?;
        let mut by_key = HashMap::<String, usize>::new();
        while let Some(r) = rows.next()? {
            let index = self.index(r.get(0)?);
            if let Some(previous) = by_key.insert(r.get(1)?, index) {
                self.join(previous, index);
            }
        }
        Ok(())
    }

    fn captures(&mut self, conn: &Connection) -> Result<()> {
        let mut stmt=conn.prepare(
            "SELECT m.asset_id,i.batch_id,json_extract(p.value,'$.meta.capture_time'),
                    json_extract(p.value,'$.meta.offset'),json_extract(p.value,'$.meta.source')
             FROM asset_members m JOIN asset_versions v USING(asset_id,asset_rev)
             JOIN import_items i ON i.file_id=m.file_id
             LEFT JOIN json_each(v.capture_evidence) p ON json_extract(p.value,'$.file_id')=m.file_id
             WHERE m.role IN ('photo','still','embedded','raw','motion','video')")?;
        let mut rows = stmt.query([])?;
        let mut times = vec![];
        let mut batches = HashMap::<String, Vec<usize>>::new();
        let mut unknown = HashSet::new();
        while let Some(r) = rows.next()? {
            let index = self.index(r.get(0)?);
            let batch: String = r.get(1)?;
            let value: Option<String> = r.get(2)?;
            let offset: Option<i64> = r.get(3)?;
            let source: Option<String> = r.get(4)?;
            let time = value
                .as_deref()
                .filter(|_| !matches!(source.as_deref(), None | Some("FileModified" | "")))
                .and_then(|t| NaiveDateTime::parse_from_str(t, "%Y-%m-%d %H:%M:%S").ok())
                .and_then(|t| t.and_utc().timestamp().checked_sub(offset.unwrap_or(0)));
            if let Some(time) = time {
                times.push((time, index));
            } else {
                unknown.insert(batch.clone());
            }
            batches.entry(batch).or_default().push(index);
        }
        for batch in unknown {
            for pair in batches[&batch].windows(2) {
                self.join(pair[0], pair[1]);
            }
        }
        times.sort_unstable();
        for pair in times.windows(2) {
            if pair[0].0.abs_diff(pair[1].0) <= 1800 {
                self.join(pair[0].1, pair[1].1);
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct Evidence {
    legacy: bool,
    blind: bool,
    first_exposure: Option<i64>,
    frozen: Option<String>,
    linked: bool,
    open: bool,
}

#[derive(Default)]
pub(in crate::analysis) struct Events {
    roots: HashMap<String, usize>,
    evidence: HashMap<usize, Evidence>,
}

impl Events {
    /// Status and input planning only inspect sealed or consumed trials.
    /// Avoid scanning capture metadata across an entire unlabelled library.
    /// Never use this shortcut for allocation, exposure or mutation guards.
    pub(in crate::analysis) fn for_preference_read(conn: &Connection) -> Result<Self> {
        if conn
            .prepare_cached(
                "SELECT 1 FROM ai_trials WHERE state IN ('sealed','consumed')
                 UNION ALL SELECT 1 FROM ai_model_runs WHERE revocation_reason IS NULL LIMIT 1",
            )?
            .exists([])?
        {
            Self::collect(conn, &[])
        } else {
            Ok(Self::default())
        }
    }

    pub(in crate::analysis) fn collect(
        conn: &Connection,
        groups: &[Vec<Revision>],
    ) -> Result<Self> {
        let mut links = Links::default();
        links.connect(conn,"SELECT asset_id,file_id FROM asset_members WHERE role IN ('photo','still','embedded','raw','motion','video')")?;
        links.connect(conn, "SELECT asset_id,group_id FROM analysis_members UNION ALL SELECT asset_id,group_id FROM ai_event_links")?;
        links.connect(conn, "SELECT asset_id,event_id FROM ai_trial_members")?;
        links.captures(conn)?;
        let mut stmt=conn.prepare(
            "SELECT old_id,new_id FROM asset_lineage UNION ALL SELECT first_id,second_id FROM analysis_preferences")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let a = links.index(r.get(0)?);
            let b = links.index(r.get(1)?);
            links.join(a, b);
        }
        for group in groups {
            let mut first = None;
            for r in group {
                let index = links.index(r.asset_id.clone());
                links.join(*first.get_or_insert(index), index);
            }
        }
        let mut roots = std::mem::take(&mut links.ids);
        for index in roots.values_mut() {
            *index = links.root(*index);
        }
        let mut graph = Self {
            roots,
            evidence: HashMap::new(),
        };
        graph.load_evidence(conn)?;
        Ok(graph)
    }

    fn load_evidence(&mut self, conn: &Connection) -> Result<()> {
        let mut stmt = conn.prepare("SELECT first_id,blind FROM analysis_preferences")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let key = self.key(&r.get::<_, String>(0)?)?;
            let e = self.evidence.entry(key).or_default();
            e.legacy = true;
            e.blind |= r.get::<_, bool>(1)?;
        }
        let mut stmt=conn.prepare("SELECT m.asset_id,m.event_id,t.state FROM ai_trial_members m JOIN ai_trials t USING(trial_id)")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let key = self.key(&r.get::<_, String>(0)?)?;
            let e = self.evidence.entry(key).or_default();
            let event: String = r.get(1)?;
            e.linked |= e.frozen.as_ref().is_some_and(|id| id != &event);
            e.frozen = Some(event);
            e.open |= r.get::<_, String>(2)? == "open";
        }
        let mut stmt = conn.prepare("SELECT asset_id,first_seen_seq FROM ai_exposures")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let Some(&key) = self.roots.get(&r.get::<_, String>(0)?) else {
                continue;
            };
            let seen: i64 = r.get(1)?;
            let e = self.evidence.entry(key).or_default();
            e.first_exposure = Some(e.first_exposure.unwrap_or(seen).min(seen));
        }
        Ok(())
    }

    fn key(&self, asset: &str) -> Result<usize> {
        self.roots.get(asset).copied().context("缺少事件索引")
    }

    pub(super) fn allocate(&self, asset: &str) -> Result<usize> {
        let key = self.key(asset)?;
        ensure!(
            !self.evidence.contains_key(&key),
            "该拍摄事件已有推荐曝光、历史比较或试验记录，请另选未使用的事件"
        );
        Ok(key)
    }

    pub(super) fn conflict(&self, asset: &str, frozen_at: i64) -> Result<bool> {
        let e = self
            .evidence
            .get(&self.key(asset)?)
            .context("缺少已冻结的事件")?;
        Ok(e.linked || e.legacy || e.first_exposure.is_some_and(|seen| seen < frozen_at))
    }

    pub(super) fn exposed(&self, asset: &str) -> Result<bool> {
        Ok(self
            .evidence
            .get(&self.key(asset)?)
            .is_some_and(|e| e.first_exposure.is_some()))
    }

    pub(in crate::analysis) fn legacy_event(
        &self,
        asset: &str,
        blind: bool,
        at: i64,
    ) -> Result<Option<usize>> {
        let key = self.key(asset)?;
        let e = self.evidence.get(&key).context("缺少比较记录")?;
        // The independent exposure counter never advances change_seq. Equal
        // change_seq means that the comparison committed before the exposure.
        Ok((e.frozen.is_none()
            && (blind || !e.blind)
            && e.first_exposure.is_none_or(|seen| seen >= at))
        .then_some(key))
    }
}

pub(in crate::analysis) fn guard_preference(
    conn: &Connection,
    revisions: &[Revision],
) -> Result<()> {
    if !conn
        .prepare("SELECT 1 FROM ai_trials LIMIT 1")?
        .exists([])?
    {
        return Ok(());
    }
    let graph = Events::collect(conn, &[])?;
    for r in revisions {
        ensure!(
            !graph
                .evidence
                .get(&graph.key(&r.asset_id)?)
                .is_some_and(|e| e.frozen.is_some()),
            "该事件已分配给独立试验，不能改作旧偏好或盲评"
        );
    }
    Ok(())
}

pub(crate) fn invalidate_if_linked(conn: &Connection) -> Result<()> {
    if !conn
        .prepare(
            "SELECT 1 FROM ai_trials WHERE state IN ('open','sealed','consumed')
            UNION ALL SELECT 1 FROM analysis_models WHERE trained_seq>=0
            UNION ALL SELECT 1 FROM ai_model_runs WHERE revocation_reason IS NULL LIMIT 1",
        )?
        .exists([])?
    {
        return Ok(());
    }
    let graph = Events::collect(conn, &[])?;
    let mut invalidate = HashSet::new();
    let mut stmt=conn.prepare("SELECT trial_id,m.asset_id,t.change_seq FROM ai_trial_members m JOIN ai_trials t USING(trial_id)
        WHERE state IN ('open','sealed','consumed')")?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        if graph.conflict(&r.get::<_, String>(1)?, r.get(2)?)? {
            invalidate.insert(r.get::<_, String>(0)?);
        }
    }
    if !invalidate.is_empty() {
        for trial in invalidate {
            conn.execute(
                "UPDATE ai_trials SET state='invalid' WHERE trial_id=?",
                [trial],
            )?;
        }
    }
    super::super::preference::revalidate(conn, &graph)?;
    super::super::ranking::revalidate(conn, &graph)
}

pub(crate) fn mark_history(conn: &Connection) -> Result<()> {
    let count = conn.execute(
        "INSERT INTO ai_exposures SELECT asset_id,asset_rev,?,exposure_seq+1,'legacy'
         FROM asset_versions CROSS JOIN ai_clear_history WHERE singleton=1
         ON CONFLICT(asset_id,asset_rev) DO NOTHING",
        [seq(conn)?],
    )?;
    if count > 0 {
        conn.execute(
            "UPDATE ai_clear_history SET exposure_seq=exposure_seq+1 WHERE singleton=1",
            [],
        )?;
    }
    Ok(())
}

/// Called in the same transaction that constructs a recommendation page. A
/// failed write must abort the page. New exposures never invalidate paging.
pub(crate) fn reveal<'a>(
    conn: &Connection,
    assets: impl IntoIterator<Item = &'a Asset>,
) -> Result<()> {
    let assets = assets.into_iter().collect::<Vec<_>>();
    if assets.is_empty() {
        return Ok(());
    }
    if conn
        .prepare("SELECT 1 FROM ai_trials WHERE state='open' LIMIT 1")?
        .exists([])?
    {
        let graph = Events::collect(conn, &[])?;
        for asset in &assets {
            let blocked = graph
                .roots
                .get(&asset.asset_id)
                .and_then(|key| graph.evidence.get(key))
                .is_some_and(|e| e.open);
            ensure!(!blocked, "该事件正在进行盲评，请先完成或撤回试验再查看建议");
        }
    }
    let at = seq(conn)?;
    let mut insert=conn.prepare_cached(
        "INSERT INTO ai_exposures SELECT ?,?,?,exposure_seq+1,'recommendation' FROM ai_clear_history WHERE singleton=1
         ON CONFLICT(asset_id,asset_rev) DO NOTHING")?;
    let mut count = 0;
    for a in assets {
        count += insert.execute(params![a.asset_id, a.asset_rev, at])?;
    }
    if count > 0 {
        conn.execute(
            "UPDATE ai_clear_history SET exposure_seq=exposure_seq+1 WHERE singleton=1",
            [],
        )?;
    }
    Ok(())
}
