//! Pair against the original relative names. The names in Originals have
//! already been reserved independently of relationships between members.
use super::metadata::{self, Metadata};
use crate::Catalog;
use anyhow::{Result, ensure};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
};
use tidy_core::{
    MediaType, MemberRole, Observation, Policy,
    pairing::{self, Decision, Review},
};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub(super) struct Part {
    pub item_id: Option<String>,
    pub name: String,
    pub role: String,
    pub ext: String,
    pub owner_ext: String,
    pub file_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_file_id: Option<String>,
    pub sha256: Option<String>,
    pub bytes: i64,
    pub meta: Metadata,
    pub review: Option<String>,
}

impl Part {
    pub fn order(&self) -> (u8, &str, &str, &str, &str) {
        let priority = match self.role.as_str() {
            "photo" | "still" | "embedded" | "video" => 0,
            "motion" => 1,
            "raw" => 2,
            "sidecar" => 3,
            _ => 4,
        };
        (
            priority,
            &self.owner_ext,
            &self.ext,
            self.sha256.as_deref().unwrap_or_default(),
            &self.name,
        )
    }
    fn flag(&mut self, msg: &str) {
        self.review.get_or_insert_with(|| msg.into());
    }
}

fn ext(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}
fn local(path: &Path) -> (&Path, String) {
    (
        path.parent().unwrap_or(Path::new("")),
        path.file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .to_ascii_lowercase(),
    )
}

fn read(catalog: &Catalog, batch: &str, health: &mut HashMap<String, bool>) -> Result<Vec<Part>> {
    ensure!(
        catalog
            .conn
            .prepare("SELECT 1 FROM imports WHERE batch_id=?")?
            .exists([batch])?,
        "找不到导入批次"
    );
    let mut stmt = catalog.conn.prepare(
        "SELECT i.item_id,i.source_relpath,i.kind,i.file_id,i.bytes,f.sha256,i.mtime_ms
         FROM import_items i LEFT JOIN files f USING(file_id)
         WHERE i.batch_id=? AND i.kind IN ('photo','video','raw','sidecar','unknown')
           AND (i.file_id IS NOT NULL OR i.outcome IN ('candidate','error'))
         ORDER BY i.source_relpath",
    )?;
    let mut rows = stmt.query([batch])?;
    let mut parts = vec![];
    let mut cache = HashMap::new();
    while let Some(r) = rows.next()? {
        let mut p = Part {
            item_id: r.get(0)?,
            name: r.get(1)?,
            role: r.get(2)?,
            file_id: r.get(3)?,
            bytes: r.get(4)?,
            sha256: r.get(5)?,
            ..Part::default()
        };
        if let Some(file_id) = &p.file_id {
            let key = (file_id.clone(), p.role.clone());
            // No source read here. Reuse requires independent proof of the bytes.
            let observed = cache.entry(key).or_insert_with(|| {
                let verified = catalog.recheck_file(file_id);
                health.insert(file_id.clone(), verified.is_ok());
                verified.ok().map(|path| metadata::read(&path, &p.role))
            });
            if let Some(meta) = observed {
                p.meta = meta.clone().with_mtime(r.get(6)?);
            } else {
                // Keep an existing verified observation for stable grouping,
                // but never infer a new match from an unreadable member.
                let stored: Option<String> = catalog
                    .conn
                    .query_row(
                        "SELECT evidence FROM expected_members WHERE item_id=? AND file_id=?",
                        params![p.item_id, file_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                if let Some(json) = stored {
                    p.meta = serde_json::from_str::<Part>(&json)?.meta;
                } else {
                    p.unavailable_file_id = p.file_id.take();
                }
            }
        }
        p.ext = ext(Path::new(&p.name));
        if p.role == "unknown" {
            p.role = "other".into();
            p.flag("格式未知");
        }
        parts.push(p);
    }
    Ok(parts)
}

fn pairs(parts: &[Part]) -> Vec<(usize, Decision, MemberRole)> {
    let mut indices = vec![];
    let mut inputs = vec![];
    let mut valid = HashMap::new();
    for (i, part) in parts.iter().enumerate() {
        let media_type = match part.role.as_str() {
            "photo" if part.meta.embedded => MediaType::Lpo,
            "photo" => MediaType::Img,
            "video" => MediaType::Vdo,
            _ => continue,
        };
        let path = Path::new(&part.name);
        valid.insert(path, part.meta.valid_movie);
        indices.push(i);
        inputs.push(Observation {
            path,
            media_type,
            content_id: part.meta.content_id.as_deref(),
            make: None,
            duration: part.meta.duration,
        });
    }
    let result = pairing::pair(
        &inputs,
        pairing::Options::new(Policy::Catalog1),
        |path, _| valid.get(path) == Some(&true),
        || false,
        |_| {},
    )
    .expect("uncancellable");
    result
        .members
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let decision = match m.decision {
                Decision::Paired { partner, evidence } => Decision::Paired {
                    partner: indices[partner],
                    evidence,
                },
                other => other,
            };
            (indices[i], decision, m.role)
        })
        .collect()
}

fn review(reason: Review) -> &'static str {
    match reason {
        Review::AmbiguousId => "标识重复，需确认配对",
        Review::ConflictingIds => "同名文件的标识不一致",
        Review::MissingCompanion => "标识缺少对应成员",
        Review::AmbiguousName => "同名候选不唯一",
        Review::UnverifiedName => "仅同名，需确认配对",
        Review::InvalidCompanion => "无法验证配对视频",
    }
}

// Exact pairs can span directories. Keep their representative stable even
// when attaching a RAW or sidecar from either member's original directory.
fn assemble_local(parts: &mut [Part], owners: &mut [usize], idx: &[usize], name_only: &[bool]) {
    let matching = |role: &str| {
        idx.iter()
            .copied()
            .filter(|&i| parts[i].role == role)
            .collect::<Vec<_>>()
    };
    let (photos, videos, raws, sidecars) = (
        matching("photo"),
        matching("video"),
        matching("raw"),
        matching("sidecar"),
    );
    let pictures = idx
        .iter()
        .copied()
        .filter(|&i| matches!(parts[i].role.as_str(), "photo" | "still" | "embedded"))
        .collect::<Vec<_>>();
    if let ([p], [v]) = (photos.as_slice(), videos.as_slice()) {
        let (p, v) = (*p, *v);
        // A plausible name match is ONE provisional group. It must never
        // be deduplicated, selected or published until explicitly confirmed.
        if name_only[p]
            && name_only[v]
            && matches!(
                parts[p].ext.as_str(),
                "jpg" | "jpeg" | "jpe" | "heic" | "heif"
            )
            && matches!(parts[v].ext.as_str(), "mov" | "mp4")
            && (parts[v].file_id.is_none()
                || (parts[v].meta.valid_movie && parts[v].meta.duration.is_some_and(|d| d <= 5.0)))
        {
            owners[v] = p;
            parts[p].role = "still".into();
            parts[v].role = "motion".into();
        }
    }
    if let ([image], [raw]) = (pictures.as_slice(), raws.as_slice()) {
        owners[*raw] = owners[*image];
    } else if !pictures.is_empty() && !raws.is_empty() || raws.len() > 1 {
        for &i in pictures.iter().chain(&raws) {
            parts[i].flag("RAW 关联不唯一");
        }
    }
    for &sidecar in &sidecars {
        let owner = &parts[sidecar].owner_ext;
        let mut hosts = idx
            .iter()
            .filter(|&&i| {
                let host = &parts[i];
                !matches!(host.role.as_str(), "sidecar" | "other")
                    && (owner.is_empty() || *owner == host.ext)
            })
            .map(|&i| owners[i])
            .collect::<Vec<_>>();
        hosts.sort_unstable();
        hosts.dedup();
        if let [host] = hosts.as_slice() {
            owners[sidecar] = *host;
        } else {
            parts[sidecar].flag("侧车缺少唯一归属");
        }
    }
}

pub(super) fn collect(
    catalog: &Catalog,
    batch: &str,
    health: &mut HashMap<String, bool>,
) -> Result<Vec<Vec<Part>>> {
    let mut parts = read(catalog, batch, health)?;
    let mut owners = (0..parts.len()).collect::<Vec<_>>();
    let mut missing = BTreeMap::new();
    let mut name_only = vec![false; parts.len()];
    for (i, decision, role) in pairs(&parts) {
        match decision {
            Decision::Paired { partner, .. } if role == MemberRole::Motion => {
                owners[i] = partner;
                parts[i].role = "motion".into();
            }
            Decision::Paired { .. } => parts[i].role = "still".into(),
            Decision::NeedsReview(reason) => {
                parts[i].flag(review(reason));
                name_only[i] = reason == Review::UnverifiedName;
                if reason == Review::MissingCompanion {
                    let (actual, expected) = if role == MemberRole::Video {
                        ("motion", "still")
                    } else {
                        ("still", "motion")
                    };
                    parts[i].role = actual.into();
                    missing.insert(
                        i,
                        Part {
                            role: expected.into(),
                            review: Some(review(reason).into()),
                            ..Part::default()
                        },
                    );
                }
            }
            Decision::Independent => {}
        }
        if role == MemberRole::Embedded {
            parts[i].role = "embedded".into();
        }
    }
    let mut directories = BTreeMap::new();
    for (i, part) in parts.iter_mut().enumerate() {
        let mut path = Path::new(&part.name).to_owned();
        if part.role == "sidecar" {
            let inner = path.with_extension("");
            let owner = ext(&inner);
            if !owner.is_empty() && tidy_core::format::classify_extension(&owner).is_some() {
                part.owner_ext = owner;
                path = inner;
            }
        }
        let (dir, stem) = local(&path);
        directories
            .entry((dir.to_owned(), stem))
            .or_insert_with(Vec::new)
            .push(i);
    }
    for indices in directories.values() {
        assemble_local(&mut parts, &mut owners, indices, &name_only);
    }
    let mut groups = BTreeMap::<usize, Vec<Part>>::new();
    for (i, part) in parts.into_iter().enumerate() {
        let group = groups.entry(owners[i]).or_default();
        group.push(part);
        if let Some(expected) = missing.remove(&i) {
            group.push(expected);
        }
    }
    for group in groups.values_mut() {
        group.sort_by(|a, b| a.order().cmp(&b.order()));
    }
    Ok(groups.into_values().collect())
}
