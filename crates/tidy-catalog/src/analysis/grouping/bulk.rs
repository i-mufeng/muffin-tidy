//! Dense views read each input relation once. Keep the exact asset revision,
//! primary file and profile as join keys, inside the caller's read transaction.
use super::*;
use serde::de::{Deserializer, SeqAccess, Visitor};

pub(super) fn worth_scan(db: &Connection, count: usize) -> Result<bool> {
    if count < 512 {
        return Ok(false);
    }
    // Don't scan an unlimited history of old revisions or other
    // profiles just to group a narrow selection. These probes stop early.
    let sparse = db
        .prepare_cached("SELECT 1 FROM asset_versions LIMIT 1 OFFSET ?1")?
        .exists([count.saturating_mul(4)])?
        || db
            .prepare_cached("SELECT 1 FROM analysis_cache LIMIT 1 OFFSET ?1")?
            .exists([count.saturating_mul(4)])?;
    Ok(!sparse)
}

#[derive(Deserialize)]
struct Evidence<'a> {
    file_id: Option<&'a str>,
    #[serde(borrow)]
    meta: Option<Meta<'a>>,
}

#[derive(Deserialize, Default)]
struct Meta<'a> {
    source: Option<&'a str>,
    offset: Option<i64>,
}

// Photos, RAW pairs, sidecars and motion captures all share this representation.
// Read the primary file's metadata without allocating a Vec for every asset.
struct FindPrimary<'a>(&'a str);

impl<'de> Visitor<'de> for FindPrimary<'_> {
    type Value = Option<Meta<'de>>;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("an array of capture evidence")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut parts: A) -> Result<Self::Value, A::Error> {
        let mut found = None;
        while let Some(part) = parts.next_element::<Evidence<'de>>()? {
            if found.is_none() && part.file_id == Some(self.0) {
                found = Some(part.meta.unwrap_or_default());
            }
        }
        Ok(found)
    }
}

fn metadata<'a>(bytes: &'a [u8], file: &str) -> serde_json::Result<Option<Meta<'a>>> {
    let mut de = serde_json::Deserializer::from_slice(bytes);
    let meta = de.deserialize_seq(FindPrimary(file))?;
    de.end()?;
    Ok(meta)
}

pub(super) struct Source<'a> {
    pub id: &'a str,
    pub revision: i64,
    pub capture_time: &'a str,
    pub file: Option<&'a str>,
}

type Revisions<'a> = HashMap<(&'a str, i64), usize>;
type FileIds<'a> = HashMap<&'a str, usize>;

fn clocks(
    db: &Connection,
    revisions: &Revisions<'_>,
    assets: &[Source<'_>],
) -> Result<Vec<Option<Clock>>> {
    let mut clocks: Vec<_> = (0..assets.len()).map(|_| None).collect();
    let mut stmt = db.prepare("SELECT asset_id,asset_rev,capture_evidence FROM asset_versions")?;
    let mut cursor = stmt.query([])?;
    let mut fallback = db.prepare(
        "SELECT json_extract(p.value,'$.meta.source'),json_extract(p.value,'$.meta.offset')
         FROM json_each(?1) p WHERE json_extract(p.value,'$.file_id')=?2 LIMIT 1",
    )?;
    while let Some(row) = cursor.next()? {
        let Some(&i) = revisions.get(&(row.get_ref(0)?.as_str()?, row.get(1)?)) else {
            continue;
        };
        let asset = &assets[i];
        let Some(file) = asset.file else { continue };
        let json = row.get_ref(2)?;
        // Use SQLite's original extraction for escaped or irregular evidence.
        clocks[i] = if let Ok(meta) = metadata(json.as_bytes()?, file) {
            meta.map(|m| Clock::new(asset.capture_time, m.source, m.offset))
        } else {
            fallback
                .query_row(
                    params![rusqlite::types::ToSqlOutput::Borrowed(json), file],
                    |r| {
                        let source = r.get::<_, Option<String>>(0)?;
                        Ok(Clock::new(asset.capture_time, source.as_deref(), r.get(1)?))
                    },
                )
                .optional()?
        };
    }
    Ok(clocks)
}

#[derive(Default)]
pub(super) struct File {
    uses: usize,
    location: Option<(usize, i64, i64)>,
    entry: Option<Option<Visual>>,
}

pub(super) fn imports(
    db: &Connection,
    ids: &FileIds<'_>,
    files: &mut [File],
) -> Result<Vec<(String, String)>> {
    let mut batches = Vec::new();
    // Import creation order picks the first provenance, source_relpath
    // provides deterministic adjacency. Count *all* intervening files,
    // including filtered and unassigned items, before dropping duplicates.
    let mut stmt = db.prepare(
        "SELECT i.rowid,i.batch_id,i.source_identity,t.rowid,t.file_id
         FROM imports i CROSS JOIN import_items t ON t.batch_id=i.batch_id
         ORDER BY i.rowid,t.source_relpath",
    )?;
    let mut cursor = stmt.query([])?;
    let mut current = None;
    let mut retained = false;
    let mut rank = 0;
    let mut remaining = ids.len();
    while let Some(row) = cursor.next()? {
        let batch: i64 = row.get(0)?;
        if current != Some(batch) {
            current = Some(batch);
            retained = false;
            rank = 0;
        }
        let file = row.get_ref(4)?.as_str_or_null()?;
        if let Some(&i) = file.and_then(|f| ids.get(f)) {
            if files[i].location.is_none() {
                // A missing provenance may require scanning a long history.
                // Retain at most one batch per requested file, never all of it.
                if !retained {
                    batches.push((row.get(1)?, row.get(2)?));
                    retained = true;
                }
                files[i].location = Some((batches.len() - 1, rank, row.get(3)?));
                remaining -= 1;
                // A later reimport cannot change first provenance or an
                // earlier file's rank. Avoid walking duplicate history.
                if remaining == 0 {
                    break;
                }
            }
        }
        rank += 1;
    }
    Ok(batches)
}

fn features(
    db: &Connection,
    ids: &FileIds<'_>,
    files: &mut [File],
    profile: &Profile,
) -> Result<()> {
    let mut stmt = db.prepare(
        "SELECT c.file_id,c.features FROM analysis_cache c
         JOIN files f ON c.file_id=f.file_id AND c.sha256=f.sha256
         WHERE c.model_id=?1 AND c.preprocessing_rev=?2",
    )?;
    let mut cursor = stmt.query(params![profile.model_id, profile.preprocessing_rev])?;
    while let Some(row) = cursor.next()? {
        if let Some(&i) = ids.get(row.get_ref(0)?.as_str()?) {
            files[i].entry = Visual::cached(row.get_ref(1)?);
        }
    }
    Ok(())
}

fn registrations(db: &Connection, revisions: &Revisions<'_>) -> Result<Registrations> {
    let mut registered = Registrations::new();
    let mut stmt = db.prepare(
        "SELECT m.asset_id,m.asset_rev,m.group_id,g.representative
         FROM analysis_members m JOIN analysis_groups g USING(group_id)",
    )?;
    let mut cursor = stmt.query([])?;
    while let Some(row) = cursor.next()? {
        if let Some(&i) = revisions.get(&(row.get_ref(0)?.as_str()?, row.get(1)?)) {
            registered.insert(i, (row.get(2)?, row.get(3)?));
        }
    }
    Ok(registered)
}

pub(super) fn load(
    db: &Connection,
    assets: Vec<Asset>,
    profile: &Profile,
    weights: Option<[f64; 3]>,
    use_manual: bool,
) -> Result<(Vec<Row>, Registrations)> {
    let sources = assets
        .iter()
        .map(|a| Source {
            id: &a.asset_id,
            revision: a.asset_rev,
            capture_time: &a.capture_time,
            file: primary(a),
        })
        .collect::<Vec<_>>();
    let Some((scenes, registered)) = load_scenes(db, &sources, profile, use_manual)? else {
        return indexed(db, assets, profile, weights, use_manual);
    };
    let rows = assets
        .into_iter()
        .zip(scenes)
        .map(|(asset, scene)| Row::from_scene(asset, scene, weights))
        .collect();
    Ok((rows, registered))
}

type Scenes = (Vec<Option<Scene>>, Registrations);

pub(super) fn load_scenes(
    db: &Connection,
    assets: &[Source<'_>],
    profile: &Profile,
    use_manual: bool,
) -> Result<Option<Scenes>> {
    let revisions: Revisions = assets
        .iter()
        .enumerate()
        .map(|(i, a)| ((a.id, a.revision), i))
        .collect();
    if revisions.len() != assets.len() {
        return Ok(None);
    }
    let registered = if use_manual {
        registrations(db, &revisions)?
    } else {
        Registrations::new()
    };
    let clocks = clocks(db, &revisions, assets)?;
    drop(revisions);

    let mut ids = FileIds::with_capacity(assets.len());
    let mut files = Vec::with_capacity(assets.len());
    let inputs = assets
        .iter()
        .zip(clocks)
        .map(|(asset, clock)| {
            let clock = clock?;
            let i = *ids.entry(asset.file?).or_insert_with(|| {
                files.push(File::default());
                files.len() - 1
            });
            files[i].uses += 1;
            Some((clock, i))
        })
        .collect::<Vec<_>>();
    let batches = if ids.is_empty() {
        Vec::new()
    } else {
        let batches = imports(db, &ids, &mut files)?;
        features(db, &ids, &mut files, profile)?;
        batches
    };
    drop(ids);

    let scenes = inputs
        .into_iter()
        .map(|input| {
            input.and_then(|(clock, i)| {
                let file = &mut files[i];
                let (index, rank, rowid) = file.location?;
                let (batch, origin) = &batches[index];
                // Different live assets may share one still. Keep distinct clocks,
                // but decode its descriptor once and move it on the last use.
                file.uses -= 1;
                let entry = if file.uses == 0 {
                    file.entry.take()
                } else {
                    file.entry.clone()
                };
                let scored = entry
                    .as_ref()
                    .and_then(|e| e.as_ref())
                    .is_some_and(|v| v.factors.is_some());
                Some(Scene::new(
                    clock,
                    origin,
                    batch,
                    if scored { rank } else { rowid },
                    entry,
                ))
            })
        })
        .collect();
    Ok(Some((scenes, registered)))
}
