//! Only the current pointer advances. Old member lists and decisions remain
//! available for the audit history and for offline recovery.
use super::group::Part;
use crate::{
    Catalog, bump,
    decisions::{Asset, Revision, current_asset},
    digest, id, receipt, save_receipt,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, params};
use std::collections::HashSet;

pub(super) type Key = (String, i64);

fn signature(parts: &[Part]) -> Result<String> {
    let keys = parts
        .iter()
        .enumerate()
        .map(|(n, p)| (&p.role, n, true, &p.sha256, p.bytes, &p.owner_ext))
        .collect::<Vec<_>>();
    Ok(digest(&serde_json::to_vec(&keys)?))
}

fn matches(conn: &Connection, parts: &[Part]) -> Result<Vec<Key>> {
    let mut s = conn.prepare(
        "SELECT a.asset_id,a.current_rev FROM asset_versions v JOIN assets a
        ON a.asset_id=v.asset_id AND a.current_rev=v.asset_rev
        WHERE v.signature=? AND a.state='complete' AND v.completeness='complete'",
    )?;
    let mut hits = vec![];
    let mut members = conn.prepare(
        "SELECT role,ordinal,file_id,owner_ext,required FROM asset_members
        WHERE asset_id=? AND asset_rev=? ORDER BY ordinal",
    )?;
    for key in s.query_map([signature(parts)?], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
    })? {
        let key = key?;
        let mut rows = members.query(params![key.0, key.1])?;
        let mut equal = true;
        for (n, p) in parts.iter().enumerate() {
            let Some(row) = rows.next()? else {
                equal = false;
                break;
            };
            if row.get::<_, String>(0)? != p.role
                || row.get::<_, usize>(1)? != n
                || row.get::<_, Option<String>>(2)? != p.file_id
                || row.get::<_, String>(3)? != p.owner_ext
                || !row.get::<_, bool>(4)?
            {
                equal = false;
                break;
            }
        }
        if equal && rows.next()?.is_none() {
            hits.push(key);
        }
    }
    Ok(hits)
}

pub(super) fn classify(parts: &[Part]) -> (&'static str, &'static str) {
    if parts.iter().any(|p| p.file_id.is_none()) {
        return ("incomplete", "成员尚未收齐");
    }
    if parts.iter().any(|p| p.review.is_some()) {
        return ("needs_review", "配对待核对");
    }
    let label = if parts.iter().any(|p| p.role == "still") {
        "标识唯一且已验证视频"
    } else if parts.iter().any(|p| p.role == "embedded") {
        "内嵌动态照片"
    } else if parts.len() > 1 {
        "同目录关联"
    } else {
        "独立文件"
    };
    ("complete", label)
}

struct Version<'a> {
    parts: &'a [Part],
    state: &'a str,
    evidence: &'a str,
}

fn write(conn: &Connection, version: Version, original: Option<&Key>, seq: i64) -> Result<Key> {
    let Version {
        parts,
        state,
        evidence,
    } = version;
    let date = parts
        .iter()
        .filter(|p| p.file_id.is_some() && !p.meta.capture_time.is_empty())
        .min_by_key(|p| (p.role == "sidecar", p.meta.source == "FileModified"))
        .map_or("", |p| p.meta.capture_time.as_str());
    let key = if let Some((asset, rev)) = original {
        let next = rev.checked_add(1).context("资产版本超限")?;
        let updated = conn.execute(
            "UPDATE assets SET current_rev=?,state=?,capture_time=?,evidence=?,change_seq=?
             WHERE asset_id=? AND current_rev=? AND state!='retired'",
            params![next, state, date, evidence, seq, asset, rev],
        )?;
        ensure!(updated == 1, "资产版本已变化");
        (asset.clone(), next)
    } else {
        let asset = id();
        conn.execute(
            "INSERT INTO assets(asset_id,current_rev,state,capture_time,evidence,change_seq)
            VALUES(?,1,?,?,?,?)",
            params![asset, state, date, evidence, seq],
        )?;
        (asset, 1)
    };
    conn.execute("INSERT INTO asset_versions(asset_id,asset_rev,signature,capture_evidence,completeness,change_seq)
        VALUES(?,?,?,?,?,?)",params![key.0,key.1,signature(parts)?,serde_json::to_string(parts)?,state,seq])?;
    let mut add=conn.prepare("INSERT INTO asset_members(asset_id,asset_rev,role,ordinal,file_id,required,name,ext,owner_ext)
        VALUES(?,?,?,?,?,1,?,?,?)")?;
    for (ordinal, p) in parts.iter().enumerate() {
        if let Some(file_id) = &p.file_id {
            let name = p.name.rsplit('/').next().unwrap_or_default();
            add.execute(params![
                key.0,
                key.1,
                p.role,
                ordinal,
                file_id,
                name,
                p.ext,
                p.owner_ext
            ])?;
        }
    }
    // Neither rating nor a previous selection grants consent to a new member list.
    conn.execute(
        "INSERT INTO decisions(asset_id,asset_rev,change_seq) VALUES(?,?,?)",
        params![key.0, key.1, seq],
    )?;
    Ok(key)
}

pub(super) fn retire(conn: &Connection, old: &Key, new: &Key, seq: i64) -> Result<()> {
    if old.0 != new.0 {
        conn.execute(
            "UPDATE assets SET state='retired',change_seq=? WHERE asset_id=? AND current_rev=?",
            params![seq, old.0, old.1],
        )?;
    }
    if old != new {
        conn.execute(
            "INSERT OR IGNORE INTO asset_lineage(old_id,old_rev,new_id,new_rev) VALUES(?,?,?,?)",
            params![old.0, old.1, new.0, new.1],
        )?;
    }
    Ok(())
}

pub(super) fn register(
    conn: &Connection,
    parts: &[Part],
    previous: Option<&Key>,
    seq: i64,
    unavailable: bool,
) -> Result<(Option<Key>, String, String)> {
    let (mut state, label) = if unavailable {
        ("incomplete", "受管原件暂时无法核验")
    } else {
        classify(parts)
    };
    let mut evidence = parts
        .iter()
        .find_map(|p| p.review.as_deref())
        .unwrap_or(label);
    if parts.iter().all(|p| p.file_id.is_none()) {
        return Ok((None, state.into(), evidence.into()));
    }
    if state == "complete" {
        match matches(conn, parts)?.as_slice() {
            [one] => return Ok((Some(one.clone()), state.into(), evidence.into())),
            [] => {}
            _ => {
                state = "needs_review";
                evidence = "完整成员匹配多个既有资产";
            }
        }
    }
    let key = write(
        conn,
        Version {
            parts,
            state,
            evidence,
        },
        previous,
        seq,
    )?;
    Ok((Some(key), state.into(), evidence.into()))
}

fn merge(mut parts: Vec<Part>, expected: &[Part]) -> Result<Vec<Part>> {
    ensure!(
        parts.iter().any(|p| p.role != "sidecar"),
        "孤立侧车需选择所属资产"
    );
    ensure!(
        !parts.iter().any(|p| p.role == "other"),
        "未知格式仅能保管原件"
    );
    // A shared still is allowed to back both a provisional pair and a
    // standalone photo. It occurs only once in the merged version.
    let mut unique = HashSet::new();
    parts.retain(|p| unique.insert((p.file_id.clone(), p.ext.clone(), p.owner_ext.clone())));
    let count = |roles: &[&str]| {
        parts
            .iter()
            .filter(|p| roles.contains(&p.role.as_str()))
            .count()
    };
    let images = count(&["photo", "still", "embedded"]);
    let movies = count(&["video", "motion"]);
    ensure!(
        images <= 1 && movies <= 1 && count(&["raw"]) <= 1,
        "成员角色冲突，不能合并多个不同的主图、视频或 RAW"
    );
    if images == 1 && movies == 1 {
        ensure!(count(&["embedded"]) == 0, "内嵌动态照片不能再附加视频");
        for p in &mut parts {
            if p.role == "photo" {
                p.role = "still".into();
            }
            if p.role == "video" {
                p.role = "motion".into();
            }
            if p.role == "motion" {
                ensure!(
                    p.meta.valid_movie && matches!(p.ext.as_str(), "mov" | "mp4"),
                    "配对视频无法验证"
                );
            }
        }
    }
    for p in expected {
        ensure!(
            parts.iter().any(|a| a.role == p.role
                && (p.ext.is_empty() || p.ext == a.ext)
                && p.owner_ext == a.owner_ext),
            "缺少必要成员"
        );
    }
    for p in &parts {
        if !p.owner_ext.is_empty() {
            ensure!(
                parts
                    .iter()
                    .any(|a| a.role != "sidecar" && a.ext == p.owner_ext),
                "侧车没有对应的原件"
            );
        }
    }
    if parts
        .iter()
        .any(|p| p.role == "still" || p.role == "motion")
    {
        ensure!(images == 1 && movies == 1, "实况照片需同时具备静图和视频");
    }
    parts.sort_by(|a, b| a.order().cmp(&b.order()));
    Ok(parts)
}

impl Catalog {
    /// Confirm a provisional group, or merge several groups into the first.
    /// All supplied versions, including secondary ones, must still be current.
    pub fn revise_assets(&mut self, operation_id: &str, revisions: &[Revision]) -> Result<Asset> {
        let kind = "revise";
        self.check_roots()?;
        if let Some(result) = receipt(&self.conn, kind, operation_id, &revisions)? {
            return Ok(result);
        }
        ensure!(!revisions.is_empty(), "未选择需要确认的资产");
        let mut originals = vec![];
        let mut ids = HashSet::new();
        let mut parts = vec![];
        let mut missing = vec![];
        for r in revisions {
            ensure!(ids.insert(&r.asset_id), "同一资产不可重复合并");
            let a = current_asset(&self.conn, &r.asset_id)?;
            ensure!(
                a.asset_rev == r.asset_rev && a.decision_rev == r.decision_rev,
                "资产或决定版本已变化"
            );
            ensure!(
                revisions.len() > 1 || a.state == "needs_review",
                "该资产无需确认或仍缺少成员"
            );
            let json: String = self.conn.query_row(
                "SELECT capture_evidence FROM asset_versions WHERE asset_id=? AND asset_rev=?",
                params![a.asset_id, a.asset_rev],
                |row| row.get(0),
            )?;
            let observations = serde_json::from_str::<Vec<Part>>(&json)?;
            for p in observations {
                if let Some(id) = &p.file_id {
                    ensure!(
                        a.members
                            .iter()
                            .any(|m| m.file_id == *id && m.role == p.role),
                        "成员记录与原始证据不一致"
                    );
                    self.verify_file(id)?;
                    parts.push(p);
                } else {
                    missing.push(p);
                }
            }
            originals.push((a.asset_id, a.asset_rev));
        }
        let merged = merge(parts, &missing)?;
        let tx = self.conn.transaction()?;
        let seq = bump(&tx)?;
        let key = write(
            &tx,
            Version {
                parts: &merged,
                state: "complete",
                evidence: "已人工确认",
            },
            originals.first(),
            seq,
        )?;
        for old in &originals {
            retire(&tx, old, &key, seq)?;
        }
        crate::analysis::trials::invalidate_if_linked(&tx)?;
        let result = current_asset(&tx, &key.0)?;
        save_receipt(&tx, kind, operation_id, &revisions, &result)?;
        tx.commit()?;
        Ok(result)
    }
}
