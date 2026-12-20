//! Temporary workspace edits are suggestions, never a source of automatic writes.
use super::{Batch, Change, apply, current, save_batch};
use crate::{Catalog, receipt};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Edit {
    pub source_relpath: String,
    pub sha256: String,
    pub status: String,
    pub pending: bool,
    pub group: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Proposal {
    pub asset_id: String,
    pub asset_rev: i64,
    pub decision_rev: i64,
    pub action: String,
    pub reason: Option<String>,
    pub names: Vec<String>,
}

impl Catalog {
    pub fn migration_preview(&self, batch_id: &str, edits: &[Edit]) -> Result<Vec<Proposal>> {
        self.check_roots()?;
        let report = self.import_report(batch_id)?;
        ensure!(
            report.state == "succeeded"
                && report.enumeration_complete
                && report.errors == 0
                && report.pending == 0,
            "请先完整盘点并接收本批原件"
        );
        ensure!(
            !self
                .conn
                .prepare(
                    "SELECT 1 FROM import_items i
             WHERE i.batch_id=? AND i.file_id IS NOT NULL AND NOT EXISTS (
                 SELECT 1 FROM expected_members e JOIN locations l USING(file_id)
                 WHERE e.item_id=i.item_id AND e.file_id=i.file_id AND l.health='healthy'
             )"
                )?
                .exists([batch_id])?,
            "请先完成本批原件的核验和组装"
        );
        let mut by_source = HashMap::new();
        let mut groups = HashMap::new();
        let mut contents = HashMap::<&str, HashSet<(&str, bool)>>::new();
        for edit in edits {
            ensure!(
                by_source.insert(&edit.source_relpath, edit).is_none(),
                "冻结记录中来源重复"
            );
            *groups.entry(edit.group.as_str()).or_insert(0usize) += 1;
            if !edit.sha256.is_empty() {
                contents
                    .entry(&edit.sha256)
                    .or_default()
                    .insert((&edit.status, edit.pending));
            }
        }
        let mut proposals = BTreeMap::new();
        let mut matched = HashSet::new();
        let mut parts=self.conn.prepare(
            "SELECT g.group_id,g.asset_id,g.asset_rev,g.state,i.source_relpath,f.sha256
             FROM intake_groups g JOIN expected_members e USING(group_id)
             LEFT JOIN import_items i ON i.item_id=e.item_id LEFT JOIN files f ON f.file_id=e.file_id
             WHERE g.batch_id=?1 ORDER BY g.group_id,e.ordinal")?;
        let mut rows = parts.query([batch_id])?;
        let mut group_edits = BTreeMap::<String, Vec<(&Edit, bool)>>::new();
        let mut expected = BTreeMap::new();
        while let Some(row) = rows.next()? {
            let group_id: String = row.get(0)?;
            *expected.entry(group_id.clone()).or_insert(0usize) += 1;
            let Some(rel) = row.get::<_, Option<String>>(4)? else {
                continue;
            };
            let Some(edit) = by_source.get(&rel) else {
                continue;
            };
            matched.insert(rel);
            let healthy = row
                .get::<_, Option<String>>(5)?
                .is_some_and(|sha| sha == edit.sha256);
            group_edits
                .entry(group_id.clone())
                .or_default()
                .push((edit, healthy));
            proposals.insert(
                group_id,
                (
                    row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    row.get::<_, Option<i64>>(2)?.unwrap_or_default(),
                    row.get::<_, String>(3)?,
                ),
            );
        }
        let mut output = BTreeMap::<String, Proposal>::new();
        for (group_id, (asset_id, asset_rev, state)) in proposals {
            let source = &group_edits[&group_id];
            let first = source[0].0;
            let action = match first.status.as_str() {
                "marked" => "select",
                "removed" => "reject",
                _ => "",
            };
            let conflicts = source
                .iter()
                .any(|(e, _)| contents.get(e.sha256.as_str()).is_some_and(|s| s.len() > 1));
            if !conflicts
                && action.is_empty()
                && source
                    .iter()
                    .all(|(e, valid)| *valid && !e.pending && e.status == "normal")
            {
                continue;
            }
            let now = current(&self.conn, &asset_id)?;
            let key = if asset_id.is_empty() {
                group_id.clone()
            } else {
                asset_id.clone()
            };
            let proposal = output.entry(key).or_insert_with(|| Proposal {
                asset_id,
                asset_rev,
                decision_rev: now.as_ref().map_or(0, |c| c.revision.decision_rev),
                action: action.into(),
                reason: None,
                names: vec![],
            });
            proposal
                .names
                .extend(source.iter().map(|(e, _)| e.source_relpath.clone()));
            let reason = if state != "complete"
                || now
                    .as_ref()
                    .is_none_or(|c| c.revision.asset_rev != asset_rev || c.state != "complete")
            {
                Some("成员不完整、待确认或已更换版本")
            } else if proposal.decision_rev != 0 {
                Some("已有图库决定")
            } else if conflicts {
                Some("相同内容的临时决定不一致")
            } else if first.group.is_empty()
                || expected[&group_id] != source.len()
                || groups[&first.group.as_str()] != source.len()
                || source
                    .iter()
                    .any(|(e, ok)| !ok || e.pending || e.group != first.group)
            {
                Some("来源有变更、重配或待恢复编辑")
            } else if proposal.action != action
                || action.is_empty()
                || source.iter().any(|(e, _)| e.status != first.status)
            {
                Some("成员决定不一致")
            } else {
                None
            };
            if let Some(reason) = reason {
                proposal.reason = Some(reason.into());
            }
        }
        let mut result = output.into_values().collect::<Vec<_>>();
        for edit in edits {
            if !matched.contains(&edit.source_relpath) && (edit.pending || edit.status != "normal")
            {
                result.push(Proposal {
                    asset_id: String::new(),
                    asset_rev: 0,
                    decision_rev: 0,
                    action: String::new(),
                    reason: Some("未找到已接收的完整来源".into()),
                    names: vec![edit.source_relpath.clone()],
                });
            }
        }
        Ok(result)
    }

    pub fn confirm_migration(
        &mut self,
        operation_id: &str,
        batch_id: &str,
        edits: &[Edit],
        approved: &[Proposal],
    ) -> Result<Batch> {
        let request = (batch_id, edits, approved);
        let kind = "migrate";
        self.check_roots()?;
        if let Some(done) = receipt(&self.conn, kind, operation_id, &request)? {
            return Ok(done);
        }
        let preview = self.migration_preview(batch_id, edits)?;
        let by_id = preview
            .iter()
            .map(|proposal| (&proposal.asset_id, proposal))
            .collect::<HashMap<_, _>>();
        let mut changes = Vec::new();
        for item in approved {
            ensure!(
                item.reason.is_none()
                    && !item.action.is_empty()
                    && by_id.get(&item.asset_id) == Some(&item),
                "迁入建议已失效或存在冲突，请重新确认"
            );
            for m in self.asset(&item.asset_id)?.members {
                self.verify_file(&m.file_id)?;
            }
            changes.push(Change {
                asset_id: item.asset_id.clone(),
                asset_rev: item.asset_rev,
                decision_rev: item.decision_rev,
                action: item.action.clone(),
                rating: None,
            });
        }
        let tx = self.conn.transaction()?;
        let batch = apply(&tx, &self.epoch, operation_id, &changes)?;
        let result = save_batch(&tx, &self.epoch, kind, &request, batch)?;
        tx.commit()?;
        Ok(result)
    }
}
