//! Local, advisory analysis. No method in this module changes a review decision,
//! an asset version, an original, or any publication authorization.
use crate::decisions::{Asset, Query, Revision, current_asset};
use crate::{Catalog, bump, digest, id, receipt, save_receipt, seq};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
};

pub(crate) const SCHEMA: &str = r#"
CREATE TABLE analysis_groups(
 group_id TEXT PRIMARY KEY NOT NULL,
 representative TEXT,
 change_seq INTEGER NOT NULL
);
CREATE TABLE analysis_members(
 group_id TEXT NOT NULL REFERENCES analysis_groups(group_id),
 asset_id TEXT NOT NULL,
 asset_rev INTEGER NOT NULL,
 PRIMARY KEY(asset_id,asset_rev),
 FOREIGN KEY(asset_id,asset_rev) REFERENCES asset_versions(asset_id,asset_rev)
);
CREATE INDEX analysis_by_group ON analysis_members(group_id);
CREATE TABLE analysis_feedback(
 feedback_id TEXT PRIMARY KEY NOT NULL,
 kind TEXT NOT NULL CHECK(kind IN ('false_match','missed_match')),
 revisions TEXT NOT NULL,
 elapsed_ms INTEGER NOT NULL CHECK(elapsed_ms>=0),
 change_seq INTEGER NOT NULL
);
CREATE TABLE analysis_preferences(
 first_id TEXT NOT NULL,first_rev INTEGER NOT NULL,
 second_id TEXT NOT NULL,second_rev INTEGER NOT NULL,
 chose_first INTEGER NOT NULL CHECK(chose_first IN (0,1)),
 blind INTEGER NOT NULL CHECK(blind IN (0,1)),
 elapsed_ms INTEGER NOT NULL CHECK(elapsed_ms>=0),
 change_seq INTEGER NOT NULL,
 CHECK(first_id<second_id),
 PRIMARY KEY(first_id,first_rev,second_id,second_rev),
 FOREIGN KEY(first_id,first_rev) REFERENCES asset_versions(asset_id,asset_rev),
 FOREIGN KEY(second_id,second_rev) REFERENCES asset_versions(asset_id,asset_rev)
);
CREATE TABLE analysis_cache(
 file_id TEXT NOT NULL REFERENCES files(file_id),
 sha256 TEXT NOT NULL,
 model_id TEXT NOT NULL,
 preprocessing_rev TEXT NOT NULL,
 features TEXT NOT NULL,
 modified_ns TEXT,
 PRIMARY KEY(file_id,model_id,preprocessing_rev)
);
CREATE TABLE analysis_models(
 model_key TEXT PRIMARY KEY NOT NULL,
 model_id TEXT NOT NULL,
 preprocessing_rev TEXT NOT NULL,
 trained_seq INTEGER NOT NULL,
 payload TEXT NOT NULL,
 active INTEGER NOT NULL CHECK(active IN (0,1))
);
CREATE TABLE analysis_settings(
 singleton INTEGER PRIMARY KEY CHECK(singleton=1),
 paused INTEGER NOT NULL CHECK(paused IN (0,1)),
 fence INTEGER NOT NULL
);
INSERT INTO analysis_settings VALUES(1,0,0);
"#;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Profile {
    pub model_id: String,
    pub preprocessing_rev: String,
}
impl Default for Profile {
    fn default() -> Self {
        Self {
            model_id: "local-rules-v1".into(),
            preprocessing_rev: "oriented-luma-v1".into(),
        }
    }
}

#[derive(Debug)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub luma: Vec<u8>,
    pub orientation: u8,
    pub device: Option<String>,
    pub embedding: Vec<f32>,
}

#[derive(Debug)]
pub struct AnalysisTask {
    pub path: PathBuf,
    library_id: String,
    epoch: String,
    fence: i64,
    asset_id: String,
    asset_rev: i64,
    file_id: String,
    sha256: String,
    profile: Profile,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnalysisEdit {
    pub action: String,
    pub seq: i64,
    #[serde(default)]
    pub revisions: Vec<Revision>,
    pub choice: Option<String>,
    pub elapsed_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Suggestions {
    pub seq: i64,
    pub total: usize,
    pub analyzed: usize,
    pub unavailable: usize,
    pub paused: bool,
    pub groups: Vec<SimilarityGroup>,
    pub evaluation: Evaluation,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SimilarityGroup {
    pub group_id: String,
    pub manual: bool,
    pub representative: String,
    pub members: Vec<Suggestion>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Suggestion {
    pub asset: Asset,
    pub score: Option<f64>,
    pub reason: String,
    pub cached: bool,
}
#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Evaluation {
    pub preferences: usize,
    pub training_events: usize,
    pub held_out_events: usize,
    pub baseline_hits: usize,
    pub model_hits: usize,
    pub comparisons: usize,
    pub elapsed_ms: u64,
    pub false_matches: usize,
    pub missed_matches: usize,
    pub eligible: bool,
    pub active: bool,
    #[serde(default)]
    pub personal_active: bool,
    #[serde(default)]
    pub has_models: bool,
    pub candidate_id: Option<String>,
}

pub mod evaluation;
pub mod fusion;
mod grouping;
pub mod personal;
pub mod preference;
mod ranking;
pub mod semantic;
pub mod shortlist;
pub mod trials;
pub mod validation;
mod visual;

impl Profile {
    fn validate(&self) -> Result<()> {
        for s in [&self.model_id, &self.preprocessing_rev] {
            ensure!(
                !s.trim().is_empty() && s.len() <= 120 && !s.chars().any(char::is_control),
                "分析模型或预处理版本无效"
            );
        }
        Ok(())
    }
}

pub(crate) fn primary_role(role: &str) -> bool {
    matches!(role, "photo" | "still" | "embedded" | "raw")
}

fn primary(a: &Asset) -> Option<&str> {
    if a.state != "complete" {
        return None;
    }
    a.members
        .iter()
        .find(|m| primary_role(&m.role))
        .map(|m| m.file_id.as_str())
}

fn ensure_revision(conn: &Connection, r: &Revision) -> Result<Asset> {
    let asset = current_asset(conn, &r.asset_id)?;
    ensure!(
        asset.asset_rev == r.asset_rev && asset.decision_rev == r.decision_rev,
        "资产或决定已变化，请刷新后重试"
    );
    Ok(asset)
}
fn settings(conn: &Connection) -> Result<(bool, i64)> {
    Ok(conn.query_row(
        "SELECT paused,fence FROM analysis_settings WHERE singleton=1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?)
}
fn modified_ns(path: &std::path::Path) -> Option<String> {
    std::fs::symlink_metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_nanos().to_string())
}
impl Catalog {
    /// Fetch one bounded unit of work. Do not hold the application writer while decoding.
    pub fn analysis_task(
        &self,
        revision: &Revision,
        profile: &Profile,
    ) -> Result<Option<AnalysisTask>> {
        self.check_roots()?;
        profile.validate()?;
        let (paused, fence) = settings(&self.conn)?;
        if paused {
            return Ok(None);
        }
        let a = ensure_revision(&self.conn, revision)?;
        let Some(file_id) = primary(&a) else {
            return Ok(None);
        };
        let sha256: String =
            self.conn
                .query_row("SELECT sha256 FROM files WHERE file_id=?", [file_id], |r| {
                    r.get(0)
                })?;
        // Cached scores are advisory. Check location, size and timestamp on
        // reuse without rehashing an entire library on each incremental run.
        let Ok(path) = self.file_path(file_id) else {
            self.conn
                .execute("DELETE FROM analysis_cache WHERE file_id=?", [file_id])?;
            return Ok(None);
        };
        let cached = self
            .conn
            .prepare_cached(
                "SELECT modified_ns,sha256=?1,features FROM analysis_cache
             WHERE file_id=?2 AND model_id=?3 AND preprocessing_rev=?4",
            )?
            .query_row(
                params![sha256, file_id, profile.model_id, profile.preprocessing_rev],
                |r| {
                    Ok((
                        r.get_ref(0)?
                            .as_str()
                            .ok()
                            .filter(|s| s.len() <= 40)
                            .map(str::to_owned),
                        r.get::<_, bool>(1)? && visual::Visual::cached(r.get_ref(2)?).is_some(),
                    ))
                },
            )
            .optional()?;
        if let Some((stamp, valid)) = cached {
            if valid {
                let current = modified_ns(&path);
                if stamp.is_none() || stamp != current {
                    if self.verify_file(file_id).is_err() {
                        self.conn
                            .execute("DELETE FROM analysis_cache WHERE file_id=?", [file_id])?;
                    } else {
                        self.conn.execute(
                            "UPDATE analysis_cache SET modified_ns=? WHERE file_id=? AND sha256=?",
                            params![current, file_id, sha256],
                        )?;
                    }
                }
                return Ok(None);
            }
            // The primary key excludes sha256. Evict just the invalid profile
            // so a fresh result can win without overwriting another valid task.
            self.conn.execute(
                "DELETE FROM analysis_cache WHERE file_id=? AND model_id=? AND preprocessing_rev=?",
                params![file_id, profile.model_id, profile.preprocessing_rev],
            )?;
        }
        Ok(Some(AnalysisTask {
            path,
            library_id: self.library_id.clone(),
            epoch: self.epoch.clone(),
            fence,
            asset_id: a.asset_id.clone(),
            asset_rev: a.asset_rev,
            file_id: file_id.into(),
            sha256,
            profile: profile.clone(),
        }))
    }

    /// Cache decoder failures for this profile, without scoring placeholder images.
    /// An explicit pause, clear, or model reset invalidates all outstanding work.
    pub fn finish_analysis(&mut self, task: &AnalysisTask, frame: Option<&Frame>) -> Result<()> {
        self.check_roots()?;
        ensure!(
            self.library_id == task.library_id && self.epoch == task.epoch,
            "分析任务来自其他图库实例"
        );
        ensure!(
            settings(&self.conn)? == (false, task.fence),
            "分析已暂停或任务已失效"
        );
        let a = self.asset(&task.asset_id)?;
        ensure!(
            a.asset_rev == task.asset_rev && primary(&a) == Some(task.file_id.as_str()),
            "分析目标已变化"
        );
        let stamp = modified_ns(&task.path);
        ensure!(
            task.path == self.verify_file(&task.file_id)?,
            "分析文件位置已变化"
        );
        let features = visual::extract(frame)?;
        self.conn.execute(
            "INSERT INTO analysis_cache(file_id,sha256,model_id,preprocessing_rev,features,modified_ns)
             SELECT file_id,sha256,?,?,?,? FROM files WHERE file_id=? AND sha256=?
             ON CONFLICT(file_id,model_id,preprocessing_rev) DO NOTHING",
            params![
                task.profile.model_id,
                task.profile.preprocessing_rev,
                serde_json::to_string(&features)?,
                stamp,
                task.file_id,
                task.sha256
            ],
        )?;
        Ok(())
    }

    /// Human intent is the only durable result of analysis. Each operation has
    /// one receipt, including cache controls that do not advance the library.
    pub fn review_analysis(&mut self, op: &str, edit: &AnalysisEdit) -> Result<i64> {
        self.check_roots()?;
        let tx = self.conn.transaction()?;
        if let Some(old) = receipt(&tx, "review_analysis", op, edit)? {
            return Ok(old);
        }
        ensure!(seq(&tx)? == edit.seq, "图库视图已变化，请重新加载");
        ensure!(edit.revisions.len() <= 1024, "一次最多处理 1024 个成员");
        let mut seen = HashSet::new();
        let mut compared = HashSet::new();
        for r in &edit.revisions {
            ensure!(seen.insert(&r.asset_id), "同一次操作不能重复指定成员");
            let asset = ensure_revision(&tx, r)?;
            if matches!(edit.action.as_str(), "prefer" | "blind_prefer") {
                let file = primary(&asset).context("偏好比较只支持完整的静态主图")?;
                ensure!(compared.insert(file.to_owned()), "同一份原件不能与自身比较");
            }
        }
        let ms = edit.elapsed_ms.unwrap_or(0);
        ensure!(ms <= 86_400_000, "耗时超出范围");
        let count = edit.revisions.len();
        let action = edit.action.as_str();
        match action {
            "pause" | "resume" | "rollback" | "clear" | "activate" => {
                ensure!(count == 0, "分析控制不接受成员");
                match action {
                    "pause" | "resume" => {
                        tx.execute(
                            "UPDATE analysis_settings SET paused=?,fence=fence+1",
                            [action == "pause"],
                        )?;
                    }
                    "activate" => {
                        ranking::activate(&tx, edit.choice.as_deref().context("未选择候选模型")?)?
                    }
                    "rollback" | "clear" => {
                        trials::reset_models(&tx, action == "clear")?;
                        tx.execute_batch("DELETE FROM analysis_models; UPDATE analysis_settings SET fence=fence+1;")?;
                        if action == "clear" {
                            tx.execute("DELETE FROM analysis_cache", [])?;
                            tx.execute("UPDATE ai_clear_history SET clear_generation=clear_generation+1 WHERE singleton=1", [])?;
                        }
                    }
                    _ => unreachable!(),
                }
            }
            "prefer" | "blind_prefer" => {
                ensure!(count == 2, "偏好比较只记录明确比较的两项");
                trials::guard_preference(&tx, &edit.revisions)?;
                let (mut a, mut b) = (&edit.revisions[0], &edit.revisions[1]);
                if a.asset_id > b.asset_id {
                    std::mem::swap(&mut a, &mut b);
                }
                let chosen = edit.choice.as_ref().context("需要明确选择偏好")?;
                ensure!(seen.contains(chosen), "首选图不在比较范围内");
                let version = bump(&tx)?;
                let changed = tx.execute("INSERT INTO analysis_preferences(first_id,first_rev,second_id,second_rev,chose_first,blind,elapsed_ms,change_seq)
                    VALUES(?,?,?,?,?,?,?,?) ON CONFLICT(first_id,first_rev,second_id,second_rev)
                    DO UPDATE SET chose_first=excluded.chose_first,elapsed_ms=excluded.elapsed_ms,change_seq=excluded.change_seq
                    WHERE analysis_preferences.blind=excluded.blind",
                    params![a.asset_id,a.asset_rev,b.asset_id,b.asset_rev,chosen==&a.asset_id,action=="blind_prefer",ms,version])?;
                ensure!(changed == 1, "同一对照片不能切换训练与盲评用途");
                // Old evaluations never justify a model after a label is changed.
                if tx.execute("DELETE FROM analysis_models", [])? > 0 {
                    ranking::fence_work(&tx)?;
                }
            }
            "false_match" | "missed_match" => {
                ensure!(count >= 2, "请至少选择两个成员进行反馈");
                let version = bump(&tx)?;
                tx.execute(
                    "INSERT INTO analysis_feedback VALUES(?,?,?,?,?)",
                    params![
                        id(),
                        action,
                        serde_json::to_string(&edit.revisions)?,
                        ms,
                        version
                    ],
                )?;
            }
            "merge" | "pin" | "split" | "reset" => {
                ensure!(
                    count > 0 && (action != "merge" || count > 1),
                    "请选择要调整的成员"
                );
                if action == "pin" {
                    ensure!(
                        edit.choice.as_ref().is_some_and(|s| seen.contains(s)),
                        "代表图必须属于当前组"
                    );
                }
                let version = bump(&tx)?;
                change_groups(&tx, edit, version)?;
                trials::invalidate_if_linked(&tx)?;
            }
            _ => bail!("未知分析操作"),
        }
        let result = seq(&tx)?;
        save_receipt(&tx, "review_analysis", op, edit, &result)?;
        tx.commit()?;
        Ok(result)
    }
}

fn change_groups(conn: &Connection, edit: &AnalysisEdit, version: i64) -> Result<()> {
    if edit.action == "pin" {
        // The current filter may hide part of a manual group. A pin alone
        // must never split that group or merge unrelated manual groups.
        let mut membership = HashSet::<Option<String>>::new();
        for r in &edit.revisions {
            membership.insert(
                conn.query_row(
                    "SELECT group_id FROM analysis_members WHERE asset_id=? AND asset_rev=?",
                    params![r.asset_id, r.asset_rev],
                    |row| row.get(0),
                )
                .optional()?,
            );
        }
        ensure!(membership.len() == 1, "固定代表图不能合并不同分组");
        if let Some(group) = membership.into_iter().flatten().next() {
            conn.execute(
                "UPDATE analysis_groups SET representative=?,change_seq=? WHERE group_id=?",
                params![edit.choice, version, group],
            )?;
            return Ok(());
        }
    }
    let mut previous = HashSet::<String>::new();
    for r in &edit.revisions {
        if let Some(old) = conn
            .query_row(
                "DELETE FROM analysis_members WHERE asset_id=? AND asset_rev=? RETURNING group_id",
                params![r.asset_id, r.asset_rev],
                |row| row.get(0),
            )
            .optional()?
        {
            previous.insert(old);
        }
    }
    for group in previous {
        conn.execute(
            "DELETE FROM analysis_groups WHERE group_id=?1 AND NOT EXISTS
            (SELECT 1 FROM analysis_members WHERE group_id=?1)",
            [&group],
        )?;
        conn.execute(
            "UPDATE analysis_groups SET change_seq=?2,representative=CASE WHEN EXISTS
            (SELECT 1 FROM analysis_members WHERE group_id=?1 AND asset_id=representative)
            THEN representative END WHERE group_id=?1",
            params![group, version],
        )?;
    }
    if edit.action == "reset" {
        return Ok(());
    }
    let pinned = if edit.action == "pin" {
        edit.choice.as_deref()
    } else {
        None
    };
    let mut key = String::new();
    for r in &edit.revisions {
        if key.is_empty() || edit.action == "split" {
            key = id();
            conn.execute(
                "INSERT INTO analysis_groups VALUES(?,?,?)",
                params![key, pinned, version],
            )?;
        }
        conn.execute(
            "INSERT INTO analysis_members VALUES(?,?,?)",
            params![key, r.asset_id, r.asset_rev],
        )?;
        // Resetting the visible group cannot release a related photograph
        // from a held-out or previously exposed event.
        if edit.revisions.len() > 1 && edit.action != "split" {
            conn.execute(
                "INSERT INTO ai_event_links(asset_id,group_id) VALUES(?,?)",
                params![r.asset_id, key],
            )?;
        }
    }
    Ok(())
}
