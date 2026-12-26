//! Assemble immutable, versioned assets independently of content storage.
pub(crate) const SCHEMA: &str = r#"
CREATE TABLE assets(
 asset_id TEXT PRIMARY KEY,
 current_rev INTEGER NOT NULL CHECK(current_rev>0),
 state TEXT NOT NULL CHECK(state IN ('complete','needs_review','incomplete','retired')),
 capture_time TEXT NOT NULL,
 evidence TEXT NOT NULL,
 change_seq INTEGER NOT NULL
);
CREATE INDEX asset_order ON assets(capture_time,asset_id);
CREATE TABLE asset_versions(
 asset_id TEXT NOT NULL REFERENCES assets(asset_id),
 asset_rev INTEGER NOT NULL,
 signature TEXT NOT NULL,
 capture_evidence TEXT NOT NULL,
 completeness TEXT NOT NULL CHECK(completeness IN ('complete','needs_review','incomplete')),
 change_seq INTEGER NOT NULL,
 PRIMARY KEY(asset_id,asset_rev)
);
CREATE INDEX asset_signature ON asset_versions(signature);
CREATE TABLE asset_members(
 asset_id TEXT NOT NULL, asset_rev INTEGER NOT NULL,
 role TEXT NOT NULL, ordinal INTEGER NOT NULL CHECK(ordinal>=0),
 file_id TEXT NOT NULL REFERENCES files(file_id),
 required INTEGER NOT NULL CHECK(required IN (0,1)),
 name TEXT NOT NULL, ext TEXT NOT NULL, owner_ext TEXT NOT NULL,
 PRIMARY KEY(asset_id,asset_rev,ordinal),
 FOREIGN KEY(asset_id,asset_rev) REFERENCES asset_versions(asset_id,asset_rev)
);
CREATE INDEX member_files ON asset_members(file_id);
CREATE TABLE asset_lineage(
 old_id TEXT NOT NULL, old_rev INTEGER NOT NULL, new_id TEXT NOT NULL, new_rev INTEGER NOT NULL,
 PRIMARY KEY(old_id,old_rev,new_id,new_rev),
 FOREIGN KEY(old_id,old_rev) REFERENCES asset_versions(asset_id,asset_rev),
 FOREIGN KEY(new_id,new_rev) REFERENCES asset_versions(asset_id,asset_rev)
);
CREATE TABLE intake_groups(
 group_id TEXT PRIMARY KEY,
 batch_id TEXT NOT NULL REFERENCES imports(batch_id),
 state TEXT NOT NULL,
 evidence TEXT NOT NULL,
 asset_id TEXT, asset_rev INTEGER,
 snapshot TEXT NOT NULL,
 FOREIGN KEY(asset_id,asset_rev) REFERENCES asset_versions(asset_id,asset_rev)
);
CREATE INDEX group_batch ON intake_groups(batch_id);
CREATE TABLE expected_members(
 group_id TEXT NOT NULL REFERENCES intake_groups(group_id),
 ordinal INTEGER NOT NULL,role TEXT NOT NULL,item_id TEXT REFERENCES import_items(item_id),
 file_id TEXT REFERENCES files(file_id),required INTEGER NOT NULL,
 evidence TEXT NOT NULL,
 PRIMARY KEY(group_id,ordinal)
);
CREATE INDEX expected_items ON expected_members(item_id);
CREATE VIEW available_assets AS
 SELECT asset_id,current_rev,
 CASE WHEN state!='retired' AND unavailable THEN 'incomplete' ELSE state END state,
 capture_time,CASE WHEN unavailable THEN '受管原件缺失或尚未核验' ELSE evidence END evidence
 FROM (SELECT a.*,EXISTS(
    SELECT 1 FROM asset_members m LEFT JOIN locations l USING(file_id)
    WHERE m.asset_id=a.asset_id AND m.asset_rev=a.current_rev AND m.required=1 AND l.health IS NOT 'healthy'
 ) unavailable FROM assets a);
"#;

use crate::{Catalog, bump, digest};
use anyhow::Result;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

mod group;
mod metadata;
pub(crate) use metadata::image_identifier;
mod version;
use version::Key;

#[derive(Default, Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Assembly {
    pub groups: usize,
    pub assets: usize,
    pub incomplete: usize,
    pub review: usize,
}

struct Previous {
    snapshot: String,
    state: String,
    current: bool,
    key: Option<Key>,
    item_ids: Vec<String>,
}

fn previous(conn: &Connection, batch: &str) -> Result<HashMap<String, Previous>> {
    let mut stmt = conn.prepare(
        "SELECT g.group_id,g.snapshot,g.state,g.asset_id,g.asset_rev,m.item_id,a.asset_id IS NOT NULL
         FROM intake_groups g JOIN expected_members m USING(group_id)
         LEFT JOIN assets a ON a.asset_id=g.asset_id AND a.current_rev=g.asset_rev AND a.state!='retired'
         WHERE g.batch_id=?",
    )?;
    let mut rows = stmt.query([batch])?;
    let mut map = HashMap::new();
    while let Some(r) = rows.next()? {
        let group_id: String = r.get(0)?;
        let entry = map.entry(group_id).or_insert(Previous {
            snapshot: r.get(1)?,
            state: r.get(2)?,
            current: r.get(6)?,
            key: r.get::<_, Option<String>>(3)?.zip(r.get(4)?),
            item_ids: vec![],
        });
        if let Some(item) = r.get(5)? {
            entry.item_ids.push(item);
        }
    }
    Ok(map)
}

fn remove_group(conn: &Connection, id: &str) -> Result<()> {
    conn.execute("DELETE FROM expected_members WHERE group_id=?", [id])?;
    conn.execute("DELETE FROM intake_groups WHERE group_id=?", [id])?;
    Ok(())
}

impl Catalog {
    /// Locate interrupted assembly without reopening any source directories.
    pub fn unassembled_batches(&self) -> Result<Vec<String>> {
        Ok(self
            .conn
            .prepare(
                "SELECT DISTINCT i.batch_id FROM import_items i
             LEFT JOIN locations l ON l.file_id=i.file_id
             WHERE i.file_id IS NOT NULL AND (l.health IS NOT 'healthy' OR NOT EXISTS (
                SELECT 1 FROM expected_members e WHERE e.item_id=i.item_id AND e.file_id=i.file_id
             )) ORDER BY i.batch_id",
            )?
            .query_map([], |r| r.get(0))?
            .collect::<Result<_, _>>()?)
    }

    /// Commit independently from intake. A grouping failure cannot roll
    /// back receipts or remove an already verified file from backup_pending.
    pub fn assemble(&mut self, batch_id: &str) -> Result<Assembly> {
        self.check_roots()?;
        let mut health = HashMap::new();
        let plans = group::collect(self, batch_id, &mut health)?;
        self.check_roots()?;
        let tx = self.conn.transaction()?;
        for (key, ok) in &health {
            let status = if *ok { "healthy" } else { "unverified" };
            if tx.execute("UPDATE locations SET health=?1,verified_at=CASE WHEN ?2 THEN CURRENT_TIMESTAMP ELSE verified_at END
                WHERE file_id=?3 AND health!=?1",params![status,ok,key])?>0 {bump(&tx)?;}
        }
        let mut prior = previous(&tx, batch_id)?;
        let mut ids = HashSet::new();
        let mut current = HashMap::new();
        let mut report = Assembly::default();
        for group in plans {
            let mut items = group
                .iter()
                .filter_map(|p| p.item_id.as_ref())
                .collect::<Vec<_>>();
            items.sort();
            let group_id = digest(&serde_json::to_vec(&(batch_id, &items))?);
            let mut snapshot = digest(&serde_json::to_vec(&group)?);
            let old = prior.remove(&group_id);
            let unavailable = group.iter().any(|p| {
                p.file_id
                    .as_ref()
                    .is_some_and(|id| health.get(id) == Some(&false))
            });
            if unavailable && old.as_ref().is_none_or(|v| v.snapshot != snapshot) {
                snapshot = format!("unverified-{snapshot}");
            }
            let (key, state) = if let Some(saved) = old.as_ref().filter(|v| v.snapshot == snapshot)
            {
                (saved.key.clone(), saved.state.clone())
            } else {
                if old.is_some() {
                    remove_group(&tx, &group_id)?;
                }
                let seq = bump(&tx)?;
                let previous = old
                    .as_ref()
                    .filter(|v| v.current && v.state == "incomplete")
                    .and_then(|v| v.key.as_ref());
                let (key, state, evidence) =
                    version::register(&tx, &group, previous, seq, unavailable)?;
                if let (Some(old), Some(new)) = (previous, &key) {
                    version::retire(&tx, old, new, seq)?;
                }
                tx.execute(
                    "INSERT INTO intake_groups(group_id,batch_id,state,evidence,asset_id,asset_rev,snapshot)
                     VALUES(?,?,?,?,?,?,?)",
                    params![group_id,batch_id,state,evidence,key.as_ref().map(|k|&k.0),key.as_ref().map(|k|k.1),snapshot])?;
                let mut insert=tx.prepare(
                    "INSERT INTO expected_members(group_id,ordinal,role,item_id,file_id,required,evidence)
                     VALUES(?,?,?,?,?,1,?)")?;
                for (n, p) in group.iter().enumerate() {
                    insert.execute(params![
                        group_id,
                        n,
                        p.role,
                        p.item_id,
                        p.file_id,
                        serde_json::to_string(p)?
                    ])?;
                }
                (key, state)
            };
            report.groups += 1;
            report.incomplete += usize::from(unavailable || state == "incomplete");
            report.review += usize::from(!unavailable && state == "needs_review");
            if let Some(key) = key {
                ids.insert(key.0.clone());
                for item in items {
                    current.insert(item.clone(), key.clone());
                }
            }
        }
        // Previously unreadable metadata can reveal a cross-directory pair
        // on retry. Preserve every superseded provisional version as lineage.
        for (group_id, old) in prior {
            let seq = bump(&tx)?;
            if let Some(before) = old.key.filter(|_| old.current && old.state == "incomplete") {
                for after in old.item_ids.iter().filter_map(|id| current.get(id)) {
                    version::retire(&tx, &before, after, seq)?;
                }
            }
            remove_group(&tx, &group_id)?;
        }
        report.assets = ids.len();
        crate::analysis::trials::invalidate_if_linked(&tx)?;
        tx.commit()?;
        Ok(report)
    }
}
