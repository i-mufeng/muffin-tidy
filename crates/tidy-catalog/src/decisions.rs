//! Version-bound local review. A decision batch and its per-row results commit together.
use crate::{Catalog, bump, receipt, save_receipt, seq};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

mod migration;
pub use migration::{Edit, Proposal};

pub(crate) const SCHEMA: &str = r#"
CREATE TABLE decisions(
 asset_id TEXT NOT NULL,
 asset_rev INTEGER NOT NULL,
 decision_rev INTEGER NOT NULL DEFAULT 0 CHECK(decision_rev>=0),
 decision TEXT NOT NULL DEFAULT 'pending' CHECK(decision IN ('pending','keep','select','reject')),
 previous_non_select TEXT NOT NULL DEFAULT 'pending' CHECK(previous_non_select IN ('pending','keep')),
 before_reject TEXT NOT NULL DEFAULT 'pending' CHECK(before_reject IN ('pending','keep','select')),
 rating INTEGER NOT NULL DEFAULT 0 CHECK(rating BETWEEN 0 AND 5),
 favorite INTEGER NOT NULL DEFAULT 0 CHECK(favorite IN (0,1)),
 change_seq INTEGER NOT NULL,
 PRIMARY KEY(asset_id,asset_rev),
 FOREIGN KEY(asset_id,asset_rev) REFERENCES asset_versions(asset_id,asset_rev)
);
CREATE INDEX decision_state ON decisions(decision,asset_id,asset_rev);
CREATE TABLE decision_batches(
 instance_epoch TEXT NOT NULL, operation_id TEXT NOT NULL, kind TEXT NOT NULL,
 result TEXT NOT NULL,
 PRIMARY KEY(instance_epoch,operation_id)
);
CREATE TABLE decision_events(
 instance_epoch TEXT NOT NULL, operation_id TEXT NOT NULL,
 asset_id TEXT NOT NULL, asset_rev INTEGER NOT NULL,
 before_value TEXT NOT NULL, after_value TEXT NOT NULL, decision_rev INTEGER NOT NULL,
 change_seq INTEGER NOT NULL,
 PRIMARY KEY(instance_epoch,operation_id,asset_id),
 UNIQUE(asset_id,asset_rev,decision_rev),
 FOREIGN KEY(instance_epoch,operation_id) REFERENCES decision_batches(instance_epoch,operation_id) DEFERRABLE INITIALLY DEFERRED,
 FOREIGN KEY(asset_id,asset_rev) REFERENCES decisions(asset_id,asset_rev)
);
CREATE TABLE view_state(
 singleton INTEGER PRIMARY KEY CHECK(singleton=1), settings TEXT NOT NULL
);
"#;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct View {
    pub filter: String,
    pub sort: String,
    pub offset: usize,
    pub focus_id: Option<String>,
    pub undo_id: Option<String>,
}
impl Default for View {
    fn default() -> Self {
        Self {
            filter: "all".into(),
            sort: "newest".into(),
            offset: 0,
            focus_id: None,
            undo_id: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Query {
    pub filter: String,
    pub sort: String,
    pub offset: usize,
    pub limit: usize,
    pub seq: Option<i64>,
    pub focus_id: Option<String>,
}
impl Default for Query {
    fn default() -> Self {
        Self {
            filter: "all".into(),
            sort: "newest".into(),
            offset: 0,
            limit: 96,
            seq: None,
            focus_id: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Page {
    pub total: usize,
    pub selected: usize,
    pub review: usize,
    pub offset: usize,
    pub seq: i64,
    pub focus_id: Option<String>,
    pub items: Vec<Asset>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Asset {
    pub asset_id: String,
    pub asset_rev: i64,
    pub decision_rev: i64,
    pub decision: String,
    pub rating: u8,
    pub favorite: bool,
    pub state: String,
    pub capture_time: String,
    pub evidence: String,
    pub members: Vec<Member>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Member {
    pub role: String,
    pub ordinal: i64,
    pub file_id: String,
    pub name: String,
    pub ext: String,
    pub owner_ext: String,
    pub bytes: i64,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Revision {
    pub asset_id: String,
    pub asset_rev: i64,
    pub decision_rev: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Change {
    pub asset_id: String,
    pub asset_rev: i64,
    pub decision_rev: i64,
    pub action: String,
    #[serde(default)]
    pub rating: Option<u8>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChangeResult {
    pub asset_id: String,
    pub asset_rev: i64,
    pub decision_rev: i64,
    pub applied: bool,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Batch {
    pub operation_id: String,
    pub results: Vec<ChangeResult>,
}

const JOIN: &str = "FROM available_assets a JOIN decisions d ON a.asset_id=d.asset_id AND a.current_rev=d.asset_rev WHERE a.state!='retired'";
fn filter_sql(filter: &str) -> Result<&'static str> {
    Ok(match filter {
        "all" => "d.decision!='reject'",
        "pending" => "d.decision='pending'",
        "keep" => "d.decision='keep'",
        "select" => "d.decision='select'",
        "reject" => "d.decision='reject'",
        "favorite" => "d.favorite AND d.decision!='reject'",
        "review" => "a.state IN ('needs_review','incomplete') AND d.decision!='reject'",
        _ => bail!("无效的图库筛选"),
    })
}

fn order_sql(sort: &str) -> Result<&'static str> {
    Ok(match sort {
        "newest" => "a.capture_time DESC,a.asset_id DESC",
        "oldest" => "a.capture_time ASC,a.asset_id ASC",
        _ => bail!("无效的图库排序"),
    })
}

fn rows(conn: &Connection, sql: &str, args: impl rusqlite::Params) -> Result<Vec<Asset>> {
    let mut assets=conn.prepare(&format!(
        "SELECT a.asset_id,a.current_rev,d.decision_rev,d.decision,d.rating,d.favorite,a.state,a.capture_time,a.evidence {JOIN} AND {sql}"
    ))?.query_map(args,|r|Ok(Asset{
        asset_id:r.get(0)?,asset_rev:r.get(1)?,decision_rev:r.get(2)?,decision:r.get(3)?,
        rating:r.get(4)?,favorite:r.get(5)?,state:r.get(6)?,capture_time:r.get(7)?,evidence:r.get(8)?,members:vec![]
    }))?.collect::<Result<Vec<_>,_>>()?;
    let mut members = conn.prepare(
        "SELECT m.role,m.ordinal,m.file_id,m.name,m.ext,f.bytes,m.owner_ext
        FROM asset_members m JOIN files f USING(file_id)
        WHERE m.asset_id=?1 AND m.asset_rev=?2 ORDER BY m.ordinal",
    )?;
    for a in &mut assets {
        a.members = members
            .query_map(params![a.asset_id, a.asset_rev], |r| {
                Ok(Member {
                    role: r.get(0)?,
                    ordinal: r.get(1)?,
                    file_id: r.get(2)?,
                    name: r.get(3)?,
                    ext: r.get(4)?,
                    bytes: r.get(5)?,
                    owner_ext: r.get(6)?,
                })
            })?
            .collect::<Result<_, _>>()?;
    }
    Ok(assets)
}

pub(crate) fn current_asset(conn: &Connection, id: &str) -> Result<Asset> {
    rows(conn, "a.asset_id=?1", [id])?
        .pop()
        .context("资产不存在或已被替换")
}

fn validate_query(conn: &Connection, q: &Query) -> Result<(i64, &'static str, &'static str)> {
    let current = seq(conn)?;
    ensure!(
        q.seq.is_none_or(|expected| expected == current),
        "图库视图已变化，请重新定位"
    );
    Ok((current, filter_sql(&q.filter)?, order_sql(&q.sort)?))
}

impl Catalog {
    pub fn asset(&self, asset_id: &str) -> Result<Asset> {
        current_asset(&self.conn, asset_id)
    }

    /// Unpaged by design. A frozen export must include off-screen assets too.
    pub fn matching(&self, query: &Query) -> Result<Vec<Asset>> {
        let (_, filter, order) = validate_query(&self.conn, query)?;
        rows(&self.conn, &format!("{filter} ORDER BY {order}"), [])
    }

    pub fn page(&self, query: &Query) -> Result<Page> {
        ensure!((1..=256).contains(&query.limit), "页长应为 1–256");
        let tx = self.conn.unchecked_transaction()?;
        let (seq, filter, order) = validate_query(&tx, query)?;
        let (total,selected,review):(usize,usize,usize)=tx.query_row(&format!(
            "SELECT count(*),count(*) FILTER(WHERE d.decision='select'),count(*) FILTER(WHERE a.state!='complete')
             {JOIN} AND {filter}"
        ),[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
        let rank: Option<usize> = if let Some(id) = &query.focus_id {
            // Count preceding rows against the old sort key, even if the
            // focus was rejected, merged away or no longer matches a filter.
            let before = if query.sort == "newest" { ">" } else { "<" };
            tx.query_row(
                &format!(
                    "SELECT (SELECT count(*) {JOIN} AND {filter}
                 AND (a.capture_time,a.asset_id) {before} (old.capture_time,old.asset_id))
                 FROM assets old WHERE old.asset_id=?1"
                ),
                [id],
                |r| r.get::<_, usize>(0),
            )
            .optional()?
            .map(|n| n.min(total.saturating_sub(1)))
        } else {
            None
        };
        let offset = rank
            .map(|i| i / query.limit * query.limit)
            .unwrap_or_else(|| {
                if query.offset < total {
                    query.offset
                } else {
                    total.saturating_sub(1) / query.limit * query.limit
                }
            });
        let items = rows(
            &tx,
            &format!("{filter} ORDER BY {order} LIMIT ?1 OFFSET ?2"),
            params![query.limit, offset],
        )?;
        let focus_id = items
            .get(rank.map_or(0, |i| i - offset))
            .map(|a| a.asset_id.clone());
        tx.commit()?;
        Ok(Page {
            total,
            selected,
            review,
            offset,
            seq,
            focus_id,
            items,
        })
    }

    pub fn load_view(&self) -> Result<View> {
        let json: Option<String> = self
            .conn
            .query_row(
                "SELECT settings FROM view_state WHERE singleton=1",
                [],
                |r| r.get(0),
            )
            .optional()?;
        Ok(match json {
            Some(v) => serde_json::from_str(&v)?,
            None => View::default(),
        })
    }
    pub fn save_view(&mut self, view: &View) -> Result<()> {
        self.check_roots()?;
        filter_sql(&view.filter)?;
        order_sql(&view.sort)?;
        self.conn.execute("INSERT INTO view_state VALUES(1,?1) ON CONFLICT(singleton) DO UPDATE SET settings=excluded.settings",
            [serde_json::to_string(view)?])?;
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct Value {
    decision: String,
    previous_non_select: String,
    before_reject: String,
    rating: u8,
    favorite: bool,
}

impl Value {
    fn change(&self, change: &Change, state: &str) -> Result<Self> {
        let mut updated = self.clone();
        ensure!(
            change.action == "rate" || change.rating.is_none(),
            "评分与操作不符"
        );
        match change.action.as_str() {
            "rate" => updated.rating = change.rating.filter(|n| *n <= 5).context("评分应为 0–5")?,
            "favorite" => updated.favorite = !self.favorite,
            "reject" if self.decision != "reject" => {
                updated.before_reject = self.decision.clone();
                updated.decision = "reject".into();
            }
            "reject" => {}
            "restore" if self.decision == "reject" => updated.decision = self.before_reject.clone(),
            "toggle_select" if self.decision == "select" => {
                updated.decision = self.previous_non_select.clone()
            }
            "select" | "toggle_select" => {
                ensure!(self.decision != "reject", "请先恢复被剔除的资产");
                ensure!(state == "complete", "请先核对配对和缺件");
                if self.decision != "select" {
                    updated.previous_non_select = self.decision.clone();
                }
                updated.decision = "select".into();
            }
            "keep" | "pending" => {
                ensure!(self.decision != "reject", "请先恢复被剔除的资产");
                updated.decision = change.action.clone();
            }
            _ => bail!("决定操作无效"),
        }
        Ok(updated)
    }
}

#[derive(Debug)]
struct Current {
    revision: Revision,
    state: String,
    value: Value,
}

fn current(conn: &Connection, asset_id: &str) -> Result<Option<Current>> {
    Ok(conn.query_row(
        "SELECT a.current_rev,a.state,d.decision_rev,d.decision,d.previous_non_select,d.before_reject,d.rating,d.favorite
         FROM available_assets a JOIN decisions d ON a.asset_id=d.asset_id AND a.current_rev=d.asset_rev WHERE a.asset_id=?",
        [asset_id],|r|Ok(Current{
            revision:Revision{asset_id:asset_id.into(),asset_rev:r.get(0)?,decision_rev:r.get(2)?},
            state:r.get(1)?,
            value:Value{decision:r.get(3)?,previous_non_select:r.get(4)?,before_reject:r.get(5)?,rating:r.get(6)?,favorite:r.get(7)?}
        })
    ).optional()?)
}

fn conflict(asset_id: &str, actual: Option<&Current>, reason: &str) -> ChangeResult {
    ChangeResult {
        asset_id: asset_id.into(),
        asset_rev: actual.map_or(0, |v| v.revision.asset_rev),
        decision_rev: actual.map_or(0, |v| v.revision.decision_rev),
        applied: false,
        reason: Some(reason.into()),
    }
}

fn apply_one(
    conn: &Connection,
    epoch: &str,
    op: &str,
    change: &Change,
    inverse: Option<Value>,
) -> Result<ChangeResult> {
    let Some(now) = current(conn, &change.asset_id)? else {
        return Ok(conflict(&change.asset_id, None, "资产不存在"));
    };
    let r = &now.revision;
    if now.state == "retired"
        || r.asset_rev != change.asset_rev
        || r.decision_rev != change.decision_rev
    {
        return Ok(conflict(
            &change.asset_id,
            Some(&now),
            "资产版本或决定已变化",
        ));
    }
    let next = match inverse {
        Some(value) => value,
        None => match now.value.change(change, &now.state) {
            Ok(next) => next,
            Err(error) => return Ok(conflict(&change.asset_id, Some(&now), &error.to_string())),
        },
    };
    if now.state != "complete" && next.decision == "select" && now.value.decision != "select" {
        return Ok(conflict(&change.asset_id, Some(&now), "请先核对配对和缺件"));
    }
    let change_seq = bump(conn)?;
    let new_rev = r.decision_rev.checked_add(1).context("决定修订超限")?;
    let affected=conn.execute(
        "UPDATE decisions SET decision_rev=?4,decision=?5,previous_non_select=?6,before_reject=?7,rating=?8,favorite=?9,change_seq=?10
         WHERE asset_id=?1 AND asset_rev=?2 AND decision_rev=?3",
        params![r.asset_id,r.asset_rev,r.decision_rev,new_rev,next.decision,next.previous_non_select,next.before_reject,next.rating,next.favorite,change_seq])?;
    ensure!(affected == 1, "并发更新决定失败");
    conn.execute(
        "INSERT INTO decision_events(instance_epoch,operation_id,asset_id,asset_rev,before_value,after_value,decision_rev,change_seq)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
        params![epoch,op,r.asset_id,r.asset_rev,serde_json::to_string(&now.value)?,serde_json::to_string(&next)?,new_rev,change_seq])?;
    Ok(ChangeResult {
        asset_id: r.asset_id.clone(),
        asset_rev: r.asset_rev,
        decision_rev: new_rev,
        applied: true,
        reason: None,
    })
}

fn save_batch(
    conn: &Connection,
    epoch: &str,
    kind: &str,
    request: &impl Serialize,
    batch: Batch,
) -> Result<Batch> {
    let op = &batch.operation_id;
    conn.execute(
        "INSERT INTO decision_batches(instance_epoch,operation_id,kind,result) VALUES(?1,?2,?3,?4)",
        params![epoch, op, kind, serde_json::to_string(&batch)?],
    )?;
    save_receipt(conn, kind, op, request, &batch)?;
    Ok(batch)
}

fn apply(conn: &Connection, epoch: &str, op: &str, changes: &[Change]) -> Result<Batch> {
    ensure!(!changes.is_empty(), "未指定待修改的资产");
    let mut ids = HashSet::new();
    let mut results = Vec::with_capacity(changes.len());
    for change in changes {
        ensure!(ids.insert(&change.asset_id), "同一操作中资产不能重复");
        results.push(apply_one(conn, epoch, op, change, None)?);
    }
    Ok(Batch {
        operation_id: op.into(),
        results,
    })
}

impl Catalog {
    pub fn apply_decision(&mut self, operation_id: &str, changes: &[Change]) -> Result<Batch> {
        self.check_roots()?;
        let tx = self.conn.transaction()?;
        let kind = "decision";
        if let Some(done) = receipt(&tx, kind, operation_id, &changes)? {
            return Ok(done);
        }
        let batch = apply(&tx, &self.epoch, operation_id, changes)?;
        let result = save_batch(&tx, &self.epoch, kind, &changes, batch)?;
        tx.commit()?;
        Ok(result)
    }

    pub fn undo_decision(&mut self, operation_id: &str, original_id: &str) -> Result<Batch> {
        self.check_roots()?;
        let tx = self.conn.transaction()?;
        let kind = "undo";
        if let Some(done) = receipt(&tx, kind, operation_id, &original_id)? {
            return Ok(done);
        }
        let events = tx
            .prepare(
                "SELECT asset_id,asset_rev,decision_rev,before_value FROM decision_events
            WHERE instance_epoch=? AND operation_id=? ORDER BY rowid",
            )?
            .query_map(params![self.epoch, original_id], |r| {
                Ok((
                    Change {
                        asset_id: r.get(0)?,
                        asset_rev: r.get(1)?,
                        decision_rev: r.get(2)?,
                        action: "undo".into(),
                        rating: None,
                    },
                    r.get::<_, String>(3)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        ensure!(!events.is_empty(), "没有可撤销的已保存决定");
        let mut results = vec![];
        for (change, before) in events {
            results.push(apply_one(
                &tx,
                &self.epoch,
                operation_id,
                &change,
                Some(serde_json::from_str(&before)?),
            )?);
        }
        let result = save_batch(
            &tx,
            &self.epoch,
            kind,
            &original_id,
            Batch {
                operation_id: operation_id.into(),
                results,
            },
        )?;
        tx.commit()?;
        Ok(result)
    }
}
