//! Local, advisory candidates. The old similarity view and its representative
//! are preserved. Only a visible, persisted pin can take priority over a score.
use super::*;
use evaluation::Prediction;
use grouping::{Group, Membership, Row, group_rows};

const LIMIT: usize = 4;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CandidatePage {
    pub seq: i64,
    pub total: usize,
    pub analyzed: usize,
    pub unavailable: usize,
    pub paused: bool,
    pub groups: Vec<CandidateGroup>,
    pub evaluation: Evaluation,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CandidateGroup {
    pub group_id: String,
    pub manual: bool,
    pub representative: String,
    pub pinned_id: Option<String>,
    /// Scope and original automatic projection. Reordering by hand never
    /// mutates this token, the displayed score, or any evaluation evidence.
    pub snapshot_id: String,
    pub candidates: Vec<String>,
    /// Protected prefix: explicit choices, visible pin and score winners.
    #[serde(default)]
    pub priority: usize,
    pub unscored: usize,
    pub review_hint: bool,
    pub members: Vec<CandidateMember>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CandidateMember {
    pub asset: Asset,
    /// Existing S03 display scale (0..100, one decimal), for both scores.
    pub score: Option<f64>,
    pub technical_score: Option<f64>,
    pub cached: bool,
    pub reason: String,
    pub selection: Option<String>,
    pub excluded: Option<String>,
    pub duplicate_of: Option<String>,
}

// The files table interns (sha256, bytes). A motion clip distinguishes two
// otherwise identical covers. Sidecars and secondary RAWs don't take a slot.
#[derive(Debug, Hash, PartialEq, Eq)]
struct Content<'a> {
    still: &'a str,
    motion: Vec<&'a str>,
}

fn content(asset: &Asset) -> Option<Content<'_>> {
    let still = asset
        .members
        .iter()
        .find(|m| matches!(m.role.as_str(), "photo" | "still" | "embedded"))?;
    let mut motion = asset
        .members
        .iter()
        .filter(|m| m.role == "motion")
        .map(|m| m.file_id.as_str())
        .collect::<Vec<_>>();
    motion.sort_unstable();
    motion.dedup();
    Some(Content {
        still: &still.file_id,
        motion,
    })
}

fn exclusion(asset: &Asset, decoded: bool, cached: bool) -> Option<String> {
    let message = if asset.state != "complete" {
        "分组待核对或缺件"
    } else if asset.decision == "reject" {
        "已剔除"
    } else if content(asset).is_none() {
        "缺少可用静态主图"
    } else if asset.members.iter().any(|m| m.role == "raw")
        && !asset.members.iter().any(|m| {
            matches!(m.role.as_str(), "photo" | "still") && matches!(m.ext.as_str(), "jpg" | "jpeg")
        })
    {
        "RAW 配对中缺少可用 JPEG"
    } else if !cached {
        "请先进行本地分析"
    } else if !decoded {
        "本地解码失败"
    } else {
        return None;
    };
    Some(message.into())
}

pub(super) fn include(
    members: &mut [CandidateMember],
    picks: &mut Vec<String>,
    i: usize,
    reason: &str,
) {
    let m = &mut members[i];
    if picks.len() < LIMIT && m.selection.is_none() {
        picks.push(m.asset.asset_id.clone());
        m.selection = Some(reason.into());
    }
}

/// Decide duplicate ownership *after* filtering, preferring a real pin to any
/// other copy. Keep all origins in the view and mark ambiguous motion covers.
fn annotate(members: &mut [CandidateMember], pin: Option<&str>) {
    let mut owners = HashMap::new();
    let mut ambiguous = HashSet::new();
    let mut covers = HashSet::new();
    let mut duplicates = Vec::new();
    let indices = 0..members.len();
    let pinned = members
        .iter()
        .position(|m| Some(m.asset.asset_id.as_str()) == pin);
    for i in pinned
        .into_iter()
        .chain(indices.filter(|i| Some(*i) != pinned))
    {
        let member = &members[i];
        if member.excluded.is_some() {
            continue;
        }
        let Some(key) = content(&member.asset) else {
            continue;
        };
        if let Some(&owner) = owners.get(&key) {
            duplicates.push((i, owner));
        } else {
            if !covers.insert(key.still) {
                ambiguous.insert(key.still);
            }
            owners.insert(key, i);
        }
    }
    let uncertain = members
        .iter()
        .map(|m| content(&m.asset).is_some_and(|c| ambiguous.contains(c.still)))
        .collect::<Vec<_>>();
    for (i, owner) in duplicates {
        members[i].duplicate_of = Some(members[owner].asset.asset_id.clone());
        members[i].excluded = Some("相同内容只占一个候选位".into());
    }
    for (m, uncertain) in members.iter_mut().zip(uncertain) {
        if uncertain {
            m.reason.push_str(" · 仅凭封面无法区分");
        }
    }
}

pub(super) fn project(rows: &[Row], group: Group, personal: bool) -> Result<CandidateGroup> {
    let details = group
        .indices
        .iter()
        .map(|&i| {
            let visual = rows[i].scene.as_ref().and_then(|s| s.visual.as_ref());
            let technical = visual
                .and_then(|v| v.factors)
                .map(|f| ranking::score(f, None));
            (&rows[i].card.asset.asset_id, (visual.is_some(), technical))
        })
        .collect::<HashMap<_, _>>();
    let pinned_id = group.pin.clone().filter(|id| details.contains_key(id));
    let original = group.assemble(rows)?;
    let can_swap_unscored = original.manual && original.members.len() > 1;
    let mut members = original
        .members
        .into_iter()
        .map(|card| {
            let (decoded, technical_score) = details[&card.asset.asset_id];
            CandidateMember {
                excluded: exclusion(&card.asset, decoded, card.cached).or_else(|| {
                    (card.score.is_none() && !can_swap_unscored)
                        .then(|| "未评分成员需先明确合组".into())
                }),
                asset: card.asset,
                cached: card.cached,
                score: card.score,
                technical_score,
                reason: card.reason,
                selection: None,
                duplicate_of: None,
            }
        })
        .collect::<Vec<_>>();
    let unscored = members.iter().filter(|m| m.score.is_none()).count();
    let (candidates, review_hint, priority) = select(&mut members, pinned_id.as_deref(), personal);
    Ok(CandidateGroup {
        group_id: original.group_id,
        manual: original.manual,
        representative: original.representative,
        pinned_id,
        snapshot_id: String::new(),
        candidates,
        priority,
        unscored,
        review_hint,
        members,
    })
}

pub(super) fn select(
    members: &mut [CandidateMember],
    pinned_id: Option<&str>,
    personal: bool,
) -> (Vec<String>, bool, usize) {
    annotate(members, pinned_id);
    let mut picks = Vec::new();
    // Assembly already sorts by display score, then capture time and ID.
    let ranked = (0..members.len())
        .filter(|&i| members[i].excluded.is_none() && members[i].score.is_some())
        .collect::<Vec<_>>();
    let technical = ranked.iter().copied().min_by(|&i, &j| {
        let (a, b) = (&members[i], &members[j]);
        b.technical_score
            .partial_cmp(&a.technical_score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.asset.capture_time.cmp(&b.asset.capture_time))
            .then_with(|| a.asset.asset_id.cmp(&b.asset.asset_id))
    });
    let review_hint = match ranked.as_slice() {
        &[a, b, ..] => {
            technical != Some(a)
                || members[a]
                    .score
                    .zip(members[b].score)
                    .is_some_and(|(x, y)| (x * 10.).round() - (y * 10.).round() <= 50.)
        }
        _ => false,
    };
    if let Some(i) = members
        .iter()
        .position(|m| Some(m.asset.asset_id.as_str()) == pinned_id && m.excluded.is_none())
    {
        include(members, &mut picks, i, "手动固定");
    }
    if let Some(i) = technical {
        include(members, &mut picks, i, "技术首选");
    }
    if personal {
        if let Some(&i) = ranked.first() {
            include(members, &mut picks, i, "个人首选");
        }
    }
    let priority = picks.len();
    for i in ranked.into_iter().take(LIMIT) {
        include(members, &mut picks, i, "本地排序补位");
    }
    (picks, review_hint, priority)
}

impl CandidateGroup {
    fn replace(&mut self, catalog: &Catalog, selected: &[Revision]) -> Result<()> {
        let mut seen = HashSet::new();
        let automatic = std::mem::take(&mut self.candidates);
        let mut reasons = HashMap::new();
        for member in &mut self.members {
            if let Some(reason) = member.selection.take() {
                reasons.insert(member.asset.asset_id.clone(), reason);
            }
        }
        for r in selected {
            ensure!(seen.insert(&r.asset_id), "不能重复选择同一资产");
            let i = self
                .members
                .iter()
                .position(|m| m.asset.asset_id == r.asset_id)
                .context("成员不在当前可见组")?;
            let m = &self.members[i];
            ensure!(
                m.asset.asset_rev == r.asset_rev && m.asset.decision_rev == r.decision_rev,
                "资产或决定已变化，请刷新后重试"
            );
            ensure!(m.excluded.is_none(), "成员不可换入");
            // The cached score and snapshot refer to the catalog digest. They
            // do not prove that today's managed bytes still match that digest.
            let files = content(&m.asset).context("缺少可用静态主图")?;
            for file in std::iter::once(files.still).chain(files.motion) {
                catalog.verify_file(file).context("换入原件校验失败")?;
            }
            include(&mut self.members, &mut self.candidates, i, "人工选择");
        }
        // Preserve each remaining slot's original priority and explanation.
        let original_priority = self.priority;
        self.priority = self.candidates.len();
        for (ordinal, id) in automatic.into_iter().enumerate() {
            let i = self
                .members
                .iter()
                .position(|m| m.asset.asset_id == id)
                .context("自动候选已变化")?;
            include(&mut self.members, &mut self.candidates, i, &reasons[&id]);
            if ordinal < original_priority {
                self.priority = self.candidates.len();
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Projection<'a> {
    Page,
    Swap(&'a str, &'a [Revision]),
    Frozen(&'a [String], &'a HashMap<String, Vec<Revision>>),
}

// Only the most recent query's membership survives pagination. Asset payloads,
// scores, authorizations and exposure checks always come from the transaction.
// Uncommitted or failed projections cannot populate this index.
pub(crate) struct PageIndex {
    scope: IndexScope,
    data: Membership,
}

#[derive(Clone, PartialEq)]
struct IndexScope {
    stamp: crate::ReadStamp,
    filter: String,
    sort: String,
    profile: Profile,
}

impl IndexScope {
    fn read(tx: &Connection, q: &Query, profile: &Profile) -> Result<Self> {
        let stamp = crate::ReadStamp::read(tx)?;
        ensure!(
            q.seq.is_none_or(|s| s == stamp.seq),
            "图库视图已变化，请重新定位"
        );
        Ok(Self {
            stamp,
            filter: q.filter.clone(),
            sort: q.sort.clone(),
            profile: profile.clone(),
        })
    }
}

impl PageIndex {
    fn page(
        &self,
        tx: &Connection,
        query: &Query,
        weights: Option<[f64; 3]>,
        projection: Projection<'_>,
    ) -> Result<(Vec<Row>, Vec<Group>)> {
        let mut rows = Vec::new();
        let mut groups = Vec::new();
        let visible = match projection {
            Projection::Swap(_, selected) => {
                let group = self
                    .data
                    .groups
                    .iter()
                    .find(|group| {
                        group
                            .indices
                            .iter()
                            .any(|&i| self.data.members[i].0 == selected[0].asset_id)
                    })
                    .context("候选组不在当前筛选内")?;
                std::slice::from_ref(group)
            }
            _ => {
                let remaining = self.data.groups.get(query.offset..).unwrap_or_default();
                &remaining[..remaining.len().min(query.limit)]
            }
        };
        for mut group in visible.iter().cloned() {
            for i in &mut group.indices {
                let (id, rank) = &self.data.members[*i];
                let asset = current_asset(tx, id)?;
                let mut row = Row::new(tx, asset, &self.scope.profile, weights)?;
                // FileModified fallback compares positions within the full
                // batch. A page-relative position would change representatives.
                if let (Some(scene), Some(rank)) = (&mut row.scene, rank) {
                    scene.ordinal = *rank;
                }
                *i = rows.len();
                rows.push(row);
            }
            groups.push(group);
        }
        Ok((rows, groups))
    }
}

impl Catalog {
    pub fn vision_candidates(&self, query: &Query, profile: &Profile) -> Result<CandidatePage> {
        self.candidate_page(query, profile, Projection::Page)
    }

    /// Revalidate exactly one ordered page, including all manual priorities,
    /// in a single grouping pass. A stale page never exposes the replacement
    /// groups or commits a partial result for the remaining snapshots.
    pub fn vision_page_with_preferences(
        &self,
        query: &Query,
        profile: &Profile,
        anchors: &[String],
        preferred: &HashMap<String, Vec<Revision>>,
    ) -> Result<Vec<CandidateGroup>> {
        ensure!(
            !anchors.is_empty() && anchors.len() <= query.limit && preferred.len() <= anchors.len(),
            "请核对候选页面范围"
        );
        Ok(self
            .candidate_page(query, profile, Projection::Frozen(anchors, preferred))?
            .groups)
    }

    /// Read-only projection of a cross-page selection. Group using the entire
    /// filter before restricting the view, so omitted frames neither join two
    /// separate bursts nor become implicit candidates. The projection has no
    /// swap token and only returned assets are exposed.
    pub fn vision_selection(
        &self,
        query: &Query,
        profile: &Profile,
        selected: &[Revision],
    ) -> Result<Vec<CandidateGroup>> {
        self.check_roots()?;
        profile.validate()?;
        ensure!(
            (1..=1024).contains(&selected.len()),
            "请明确勾选 1–1024 个成员"
        );
        let mut requested = HashMap::new();
        for r in selected {
            ensure!(
                requested.insert(&r.asset_id, r).is_none(),
                "不能重复勾选同一资产"
            );
        }
        let tx = self.conn.unchecked_transaction()?;
        let assets = self.matching(query)?;
        let mut included = HashSet::new();
        for (index, a) in assets.iter().enumerate() {
            if let Some(r) = requested.remove(&a.asset_id) {
                ensure!(
                    r.asset_rev == a.asset_rev && r.decision_rev == a.decision_rev,
                    "资产或决定已变化，请刷新后重试"
                );
                included.insert(index);
            }
        }
        ensure!(requested.is_empty(), "勾选成员不在当前筛选内");
        let (_, weights) = ranking::model(&tx, profile)?;
        let (mut rows, groups) = group_rows(&tx, assets, profile, weights, true)?;
        let personal = preference::apply_active(&tx, profile, &mut rows, &groups)?;
        let mut visible = Vec::new();
        for mut g in groups {
            if !g.indices.iter().any(|i| included.contains(i)) {
                continue;
            }
            let identity = g.identity(&rows)?;
            g.indices.retain(|i| included.contains(i));
            let mut view = project(&rows, g, weights.is_some() || personal)?;
            view.group_id = identity;
            visible.push(view);
        }
        trials::reveal(
            &tx,
            visible
                .iter()
                .flat_map(|g| g.members.iter().map(|m| &m.asset)),
        )?;
        tx.commit()?;
        Ok(visible)
    }

    /// Recheck an explicit replacement in the original filter. The anchor is
    /// selected by ID, so paging never grants access to any other group.
    pub fn vision_swap(
        &self,
        query: &Query,
        profile: &Profile,
        snapshot_id: &str,
        selected: &[Revision],
    ) -> Result<CandidateGroup> {
        ensure!(
            (1..=LIMIT).contains(&selected.len()),
            "请明确选择 1–4 个成员"
        );
        self.candidate_page(query, profile, Projection::Swap(snapshot_id, selected))?
            .groups
            .pop()
            .context("候选组已变化，请刷新")
    }

    fn candidate_page(
        &self,
        query: &Query,
        profile: &Profile,
        projection: Projection<'_>,
    ) -> Result<CandidatePage> {
        self.check_roots()?;
        profile.validate()?;
        ensure!((1..=256).contains(&query.limit), "页长应为 1–256");
        let tx = self.conn.unchecked_transaction()?;
        let index_scope = IndexScope::read(&tx, query, profile)?;
        let version = index_scope.stamp.seq;
        let (mut evaluation, weights) = ranking::model(&tx, profile)?;
        let mut previous = self
            .candidate_index
            .take()
            .filter(|i| i.scope == index_scope);
        if previous.is_none() {
            previous = grouping::membership(&tx, query, profile)?.map(|data| PageIndex {
                scope: index_scope.clone(),
                data,
            });
        }
        let (mut rows, groups) = if let Some(index) = &previous {
            index.page(&tx, query, weights, projection)?
        } else {
            group_rows(&tx, self.matching(query)?, profile, weights, true)?
        };
        let personal = preference::apply_active(&tx, profile, &mut rows, &groups)?;
        evaluation.personal_active |= personal;
        let (total, analyzed, assets) = if let Some(index) = &previous {
            (
                index.data.groups.len(),
                index.data.analyzed,
                index.data.members.len(),
            )
        } else {
            (
                groups.len(),
                rows.iter().filter(|r| r.card.score.is_some()).count(),
                rows.len(),
            )
        };
        let settings = settings(&tx)?;
        let scope = (
            &self.library_id,
            &self.epoch,
            &query.filter,
            &query.sort,
            version,
            settings,
            profile,
            weights,
            &evaluation.candidate_id,
        );
        let mut visible = Vec::new();
        for (index, g) in groups.iter().enumerate() {
            if let Projection::Swap(_, selected) = projection {
                if !g
                    .indices
                    .iter()
                    .any(|&i| rows[i].card.asset.asset_id == selected[0].asset_id)
                {
                    continue;
                }
            } else if previous.is_none()
                && (index < query.offset || index - query.offset >= query.limit)
            {
                continue;
            }
            let mut view = project(&rows, g.clone(), weights.is_some() || personal)?;
            let hashes = view
                .members
                .iter()
                .flat_map(|m| &m.asset.members)
                .map(|m| self.file_digest(&m.file_id))
                .collect::<Result<Vec<_>>>()?;
            view.snapshot_id = digest(&serde_json::to_vec(&(&scope, &view, hashes))?);
            if let Projection::Swap(snapshot, selected) = projection {
                ensure!(view.snapshot_id == snapshot, "候选组已变化，请刷新");
                view.replace(self, selected)?;
            }
            visible.push(view);
        }
        match projection {
            Projection::Swap(..) => ensure!(visible.len() == 1, "候选组不在当前筛选内"),
            Projection::Frozen(anchors, preferred) => {
                ensure!(
                    visible.iter().map(|g| &g.snapshot_id).eq(anchors),
                    "分组已变化，请刷新"
                );
                ensure!(
                    preferred
                        .iter()
                        .all(|(key, rows)| anchors.contains(key)
                            && (1..=LIMIT).contains(&rows.len())),
                    "优先项必须来自可见组，每组 1–4 项"
                );
                for group in &mut visible {
                    if let Some(selected) = preferred.get(&group.snapshot_id) {
                        group.replace(self, selected)?;
                    }
                }
            }
            Projection::Page => {}
        }
        trials::reveal(
            &tx,
            visible
                .iter()
                .flat_map(|g| g.members.iter().map(|m| &m.asset)),
        )?;
        tx.commit()?;
        // The only writes made by this transaction are exposure receipts.
        self.carry_stats_after_exposure(index_scope.stamp);
        // Keep a single bounded entry; do not retain decoded features.
        if assets <= 250_000 {
            let mut index = previous.unwrap_or_else(|| PageIndex {
                scope: index_scope,
                data: Membership {
                    groups,
                    members: rows
                        .into_iter()
                        .map(|r| (r.card.asset.asset_id, r.scene.map(|s| s.ordinal)))
                        .collect(),
                    analyzed,
                },
            });
            index.scope.stamp.local = self.conn.total_changes();
            self.candidate_index.set(Some(index));
        }
        Ok(CandidatePage {
            seq: version,
            total,
            analyzed,
            unavailable: assets - analyzed,
            paused: settings.0,
            groups: visible,
            evaluation,
        })
    }
}

/// Only the frozen pool crosses into prediction. No reference groups, votes,
/// manual changes, S03 profile weights or exposure writes participate.
pub(crate) fn trial_predictions(
    conn: &Connection,
    ids: &HashSet<String>,
    profile: &Profile,
) -> Result<Vec<Prediction>> {
    Ok(predictions(&trial_views(conn, ids, profile, None)?))
}

pub(super) fn trial_views(
    conn: &Connection,
    ids: &HashSet<String>,
    profile: &Profile,
    weights: Option<[f64; 3]>,
) -> Result<Vec<CandidateGroup>> {
    profile.validate()?;
    let mut assets = ids
        .iter()
        .map(|id| current_asset(conn, id))
        .collect::<Result<Vec<_>>>()?;
    assets.sort_by(|a, b| a.asset_id.cmp(&b.asset_id));
    let (rows, groups) = group_rows(conn, assets, profile, weights, false)?;
    groups
        .into_iter()
        .map(|group| project(&rows, group, weights.is_some()))
        .collect()
}

pub(super) fn predictions(views: &[CandidateGroup]) -> Vec<Prediction> {
    views
        .iter()
        .map(|view| {
            // Candidate slot order protects the technical winner. The actual
            // ranking can still prefer a different shortlisted member.
            let winner = view
                .members
                .iter()
                .find(|m| view.candidates.contains(&m.asset.asset_id))
                .filter(|winner| {
                    let still = semantic::still_id(winner);
                    // No keyframes in this protocol. An identical cover is insufficient
                    // evidence of which motion clip should win.
                    view.members
                        .iter()
                        .filter(|m| m.excluded.is_none() && semantic::still_id(m) == still)
                        .count()
                        == 1
                })
                .map(|m| m.asset.asset_id.clone());
            Prediction {
                group_id: view.group_id.clone(),
                members: view
                    .members
                    .iter()
                    .map(|m| m.asset.asset_id.clone())
                    .collect(),
                candidates: view.candidates.clone(),
                winner,
                unscored: view.unscored,
                ..Prediction::default()
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decisions::Member;

    fn image(id: &str, still: &str, clip: &str, score: f64, technical: f64) -> CandidateMember {
        let file = |role: &str, file_id: &str| Member {
            role: role.into(),
            ordinal: 0,
            file_id: file_id.into(),
            name: String::new(),
            ext: String::new(),
            owner_ext: String::new(),
            bytes: 1,
        };
        CandidateMember {
            asset: Asset {
                asset_id: id.into(),
                asset_rev: 1,
                decision_rev: 0,
                decision: "pending".into(),
                rating: 0,
                favorite: false,
                state: "complete".into(),
                capture_time: String::new(),
                evidence: String::new(),
                members: vec![
                    file("still", still),
                    file("motion", clip),
                    file("sidecar", id),
                ],
            },
            score: Some(score),
            technical_score: Some(technical),
            cached: true,
            reason: String::new(),
            selection: None,
            excluded: None,
            duplicate_of: None,
        }
    }

    #[test]
    fn pin_owns_identical_copies_and_different_clips_stay_visible() {
        let mut members = [
            image("a", "cover", "clip", 80., 80.),
            image("b", "cover", "clip", 80., 80.),
            image("c", "cover", "other", 80., 80.),
        ];
        let (picks, hint, _) = select(&mut members, Some("b"), false);
        assert_eq!(picks, ["b", "c"]);
        assert!(hint);
        assert_eq!(members[0].duplicate_of.as_deref(), Some("b"));
        assert!(members[0].excluded.is_some());
        assert!(
            members
                .iter()
                .all(|m| m.reason.contains("仅凭封面无法区分"))
        );
    }

    #[test]
    fn technical_tie_break_ignores_personal_order_after_pin() {
        let mut members = [
            image("personal", "1", "1", 92., 10.),
            image("b", "2", "2", 76., 90.),
            image("third", "3", "3", 73., 30.),
            image("fourth", "4", "4", 72., 50.),
            image("a", "5", "5", 20., 90.),
            image("pin", "6", "6", 10., 20.),
        ];
        let (picks, hint, _) = select(&mut members, Some("pin"), true);
        assert_eq!(picks, ["pin", "a", "personal", "b"]);
        assert!(hint);
        assert_eq!(members[0].selection.as_deref(), Some("个人首选"));
        assert_eq!(members[4].selection.as_deref(), Some("技术首选"));
        assert_eq!(members[5].selection.as_deref(), Some("手动固定"));
    }
}
