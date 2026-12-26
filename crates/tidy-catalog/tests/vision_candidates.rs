//! Disposable managed bytes and synthetic decoded frames. No model or network.
mod common;
use anyhow::Result;
use common::tempdir;
use rusqlite::{Connection, types::Value};
use serde::Deserialize;
use std::{
    fs,
    time::{Duration, UNIX_EPOCH},
};
use tempfile::TempDir;
use tidy_catalog::{
    Catalog,
    analysis::{
        AnalysisEdit, Frame, Profile,
        evaluation::{Prediction, ReferenceGroup},
    },
    decisions::{Asset, Change, Query, Revision},
    id,
};

#[derive(Deserialize)]
struct Baseline {
    protocol: String,
    profile: Profile,
    s03_active: bool,
    asset_rev: i64,
    decision_rev: i64,
    deltas: Vec<u8>,
    technical_scores: Vec<f64>,
    references: Vec<ReferenceGroup>,
    predictions: Vec<Prediction>,
}

fn revision(a: &Asset) -> Revision {
    Revision {
        asset_id: a.asset_id.clone(),
        asset_rev: a.asset_rev,
        decision_rev: a.decision_rev,
    }
}

fn edit(c: &mut Catalog, action: &str, assets: &[Asset], pin: Option<&Asset>) -> Result<()> {
    c.review_analysis(
        &id(),
        &AnalysisEdit {
            action: action.into(),
            seq: c.change_seq()?,
            revisions: assets.iter().map(revision).collect(),
            choice: pin.map(|a| a.asset_id.clone()),
            elapsed_ms: None,
        },
    )?;
    Ok(())
}

fn library(names: &[String]) -> Result<(TempDir, Catalog, Vec<Asset>)> {
    let root = tempdir()?;
    let index = root.path().join("index");
    let media = root.path().join("media");
    fs::create_dir(&index)?;
    fs::create_dir(&media)?;
    let mut c = Catalog::create(&index, &media)?;
    let source = tempdir()?;
    for name in names {
        let path = source.path().join(name);
        fs::write(&path, name)?;
        fs::File::options()
            .write(true)
            .open(path)?
            .set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_000))?;
    }
    let batch = c
        .inventory_source(&id(), source.path(), &Default::default())?
        .batch_id;
    c.start_import(&id(), &batch, source.path())?;
    c.assemble(&batch)?;
    let mut assets = c.matching(&Query::default())?;
    assets.sort_by_key(|a| {
        names
            .iter()
            .position(|name| name == &a.members[0].name)
            .unwrap()
    });
    assert_eq!(assets.len(), names.len());
    Ok((root, c, assets))
}

fn frame(delta: u8, device: &str) -> Frame {
    Frame {
        width: 36,
        height: 32,
        orientation: 1,
        device: Some(device.into()),
        embedding: vec![],
        luma: (0..32)
            .flat_map(|y| {
                (0..36).map(move |x| {
                    if (x / 4 + y / 4) % 2 == 0 {
                        127 - delta
                    } else {
                        127 + delta
                    }
                })
            })
            .collect(),
    }
}

fn analyze(c: &mut Catalog, a: &Asset, image: Option<&Frame>) -> Result<()> {
    let task = c.analysis_task(&revision(a), &Profile::default())?.unwrap();
    c.finish_analysis(&task, image)
}

fn state(db: &Connection) -> Result<Vec<Vec<Vec<Value>>>> {
    let mut tables = Vec::new();
    for table in [
        "decisions",
        "decision_events",
        "analysis_groups",
        "analysis_members",
        "analysis_preferences",
        "publish_plans",
        "publish_items",
        "publish_attempts",
        "publish_mappings",
        "ai_plans",
        "ai_requests",
    ] {
        let mut q = db.prepare(&format!("SELECT * FROM {table} ORDER BY rowid"))?;
        let columns = q.column_count();
        tables.push(
            q.query_map([], |r| {
                (0..columns)
                    .map(|i| r.get::<_, Value>(i))
                    .collect::<rusqlite::Result<Vec<_>>>()
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?,
        );
    }
    Ok(tables)
}

#[test]
fn frozen_baseline_agrees_with_actual_scores_groups_and_candidates() -> Result<()> {
    let sample: Baseline = serde_json::from_str(include_str!(
        "../../../tests/fixtures/vision-v1/baseline.json"
    ))?;
    assert_eq!(sample.protocol, "vision-v1");
    assert_eq!(sample.profile, Profile::default());
    let names = sample
        .references
        .iter()
        .flat_map(|r| r.members.iter().map(|id| format!("{id}.jpg")))
        .collect::<Vec<_>>();
    let (root, mut c, assets) = library(&names)?;
    for (i, a) in assets.iter().enumerate() {
        assert_eq!(
            (a.asset_rev, a.decision_rev),
            (sample.asset_rev, sample.decision_rev)
        );
        let group = &sample.references[i / sample.deltas.len()];
        analyze(
            &mut c,
            a,
            Some(&frame(
                sample.deltas[i % sample.deltas.len()],
                &group.event_id,
            )),
        )?;
    }
    let version = c.change_seq()?;
    let db = Connection::open(root.path().join("index/catalog.sqlite"))?;
    // Opaque, unconfirmed publication sentinel in this disposable catalog.
    db.execute_batch(
        "INSERT INTO publish_targets VALUES ('test','mock','epoch','{}',0,0);
        INSERT INTO publish_plans VALUES ('plan','test','{}','digest',1,NULL);",
    )?;
    let before = state(&db)?;
    let baseline = c.suggestions(&Query::default(), &sample.profile)?;
    let page = c.vision_candidates(&Query::default(), &sample.profile)?;
    assert_eq!(page.evaluation.active, sample.s03_active);
    assert_eq!((page.total, page.analyzed, page.unavailable), (5, 25, 0));
    for (g, old) in page.groups.iter().zip(&baseline.groups) {
        assert_eq!(g.group_id, old.group_id);
        assert_eq!(g.representative, old.representative);
        assert!(!g.manual && g.pinned_id.is_none() && g.review_hint);
        let names = g
            .members
            .iter()
            .map(|m| m.asset.members[0].name.trim_end_matches(".jpg"))
            .collect::<Vec<_>>();
        let expected = sample
            .predictions
            .iter()
            .find(|p| p.members[0] == names[0])
            .unwrap();
        assert_eq!(names, expected.members);
        let picks = g
            .candidates
            .iter()
            .map(|id| {
                g.members
                    .iter()
                    .find(|m| m.asset.asset_id == *id)
                    .unwrap()
                    .asset
                    .members[0]
                    .name
                    .trim_end_matches(".jpg")
            })
            .collect::<Vec<_>>();
        assert_eq!(picks, expected.candidates);
        for (i, m) in g.members.iter().enumerate() {
            assert_eq!(m.technical_score, Some(sample.technical_scores[i]));
            assert_eq!(m.score, m.technical_score);
            assert_eq!(m.selection.is_some(), i < 4);
            assert!(m.excluded.is_none() && m.duplicate_of.is_none());
        }
    }
    assert_eq!(before, state(&db)?);
    assert_eq!(version, c.change_seq()?);
    for a in &assets {
        assert_eq!(a, &c.asset(&a.asset_id)?);
        let m = &a.members[0];
        assert_eq!(fs::read(c.verify_file(&m.file_id)?)?, m.name.as_bytes());
    }
    Ok(())
}

#[test]
fn manual_swaps_are_versioned_and_never_change_automatic_or_hidden_membership() -> Result<()> {
    let names = (0..11)
        .map(|i| format!("photo-{i:02}.jpg"))
        .collect::<Vec<_>>();
    let (root, mut c, assets) = library(&names)?;
    for (i, a) in assets.iter().enumerate() {
        analyze(&mut c, a, Some(&frame(25 - i as u8, "device")))?;
    }
    let q = Query::default();
    let p = Profile::default();
    let page = c.vision_candidates(&q, &p)?;
    assert_eq!(page.total, 1);
    let eye_open = &assets[10];
    let g = &page.groups[0];
    assert_eq!(g.members.len(), 11);
    assert_eq!(g.members[10].asset, *eye_open);
    assert!(!g.candidates.contains(&eye_open.asset_id));
    let swapped = c.vision_swap(&q, &p, &g.snapshot_id, &[revision(eye_open)])?;
    assert_eq!(swapped.candidates[0], eye_open.asset_id);
    assert_eq!(swapped.candidates[1..], g.candidates[..3]);
    assert_eq!(swapped.snapshot_id, g.snapshot_id);
    assert_eq!(
        c.vision_candidates(&q, &p)?.groups[0].candidates,
        g.candidates
    );
    let mut stale = revision(eye_open);
    stale.asset_rev += 1;
    assert!(c.vision_swap(&q, &p, &g.snapshot_id, &[stale]).is_err());
    assert!(c.vision_swap(&q, &p, &g.snapshot_id, &[]).is_err());
    assert!(
        c.vision_swap(
            &q,
            &p,
            &g.snapshot_id,
            &[revision(eye_open), revision(eye_open)]
        )
        .is_err()
    );
    assert!(
        c.vision_swap(
            &q,
            &p,
            &g.snapshot_id,
            &assets[..5].iter().map(revision).collect::<Vec<_>>()
        )
        .is_err()
    );
    edit(&mut c, "merge", &assets, None)?;
    let merged = c.vision_candidates(&q, &p)?.groups.remove(0);
    assert!(merged.manual && merged.pinned_id.is_none());
    edit(&mut c, "pin", &assets, Some(eye_open))?;
    assert!(
        c.vision_swap(&q, &p, &merged.snapshot_id, &[revision(eye_open)])
            .is_err()
    );
    let db = Connection::open(root.path().join("index/catalog.sqlite"))?;
    let before = state(&db)?;
    let pinned = c.vision_candidates(&q, &p)?.groups.remove(0);
    assert_eq!(pinned.pinned_id.as_ref(), Some(&eye_open.asset_id));
    assert_eq!(pinned.candidates[0], eye_open.asset_id);
    assert_eq!(pinned.candidates[1], assets[0].asset_id);
    let preferred = c.vision_swap(&q, &p, &pinned.snapshot_id, &[revision(&assets[5])])?;
    assert_eq!(preferred.candidates[1], eye_open.asset_id);
    assert_eq!(state(&db)?, before);
    c.apply_decision(
        &id(),
        &[Change {
            asset_id: eye_open.asset_id.clone(),
            asset_rev: eye_open.asset_rev,
            decision_rev: 0,
            action: "keep".into(),
            rating: None,
        }],
    )?;
    let hidden = revision(&c.asset(&eye_open.asset_id)?);
    let pending = Query {
        filter: "pending".into(),
        ..Query::default()
    };
    let filtered = c.vision_candidates(&pending, &p)?.groups.remove(0);
    assert_eq!(filtered.members.len(), 10);
    assert!(filtered.pinned_id.is_none());
    assert!(
        c.vision_swap(&pending, &p, &filtered.snapshot_id, &[hidden])
            .is_err()
    );
    assert!(
        c.vision_swap(&q, &p, &filtered.snapshot_id, &[revision(&assets[0])])
            .is_err()
    );
    assert!(
        c.vision_swap(&q, &p, &pinned.snapshot_id, &[revision(&assets[0])])
            .is_err()
    );
    Ok(())
}

#[test]
fn undecodable_unscored_and_unanalyzed_are_distinct_and_never_invent_a_zero_score() -> Result<()> {
    let names = [
        "frame.jpg",
        "blur.jpg",
        "bad.jpg",
        "pending.jpg",
        "clip.mp4",
        "raw.dng",
    ]
    .map(str::to_owned);
    let (_root, mut c, a) = library(&names)?;
    let p = Profile::default();
    let q = Query::default();
    analyze(&mut c, &a[0], Some(&frame(20, "c")))?;
    analyze(&mut c, &a[1], Some(&frame(0, "c")))?;
    analyze(&mut c, &a[2], None)?;
    let auto = c.vision_candidates(&q, &p)?;
    assert_eq!(auto.total, 6);
    let blur = auto
        .groups
        .iter()
        .find(|g| g.members[0].asset == a[1])
        .unwrap();
    assert!(blur.candidates.is_empty() && blur.members[0].excluded.is_some());
    assert!(
        c.vision_swap(&q, &p, &blur.snapshot_id, &[revision(&a[1])])
            .is_err()
    );
    edit(&mut c, "merge", &a, None)?;
    let group = c.vision_candidates(&q, &p)?.groups.remove(0);
    assert_eq!((group.members.len(), group.unscored), (6, 5));
    assert_eq!(group.candidates, [a[0].asset_id.clone()]);
    assert!(
        group
            .members
            .iter()
            .filter(|m| m.asset != a[0])
            .all(|m| m.technical_score.is_none() && m.score.is_none())
    );
    let swapped = c.vision_swap(&q, &p, &group.snapshot_id, &[revision(&a[1])])?;
    assert_eq!(
        swapped.candidates,
        [a[1].asset_id.clone(), a[0].asset_id.clone()]
    );
    for other in &a[2..] {
        assert!(
            c.vision_swap(&q, &p, &group.snapshot_id, &[revision(other)])
                .is_err()
        );
    }
    analyze(&mut c, &a[3], Some(&frame(24, "c")))?;
    assert!(
        c.vision_swap(&q, &p, &group.snapshot_id, &[revision(&a[0])])
            .is_err()
    );
    Ok(())
}

#[test]
fn page_index_matches_reopen_and_invalidates_for_both_kinds_of_cache_write() -> Result<()> {
    let names = (0..8).map(|n| format!("s{n}.jpg")).collect::<Vec<_>>();
    let (root, mut c, a) = library(&names)?;
    let p = Profile::default();
    let q = Query {
        limit: 2,
        seq: Some(c.change_seq()?),
        ..Query::default()
    };
    let first = c.vision_candidates(&q, &p)?;
    assert_eq!((first.total, first.analyzed), (8, 0));
    // Analysis updates the derived cache without advancing the library seq.
    for (i, asset) in a.iter().enumerate() {
        analyze(&mut c, asset, Some(&frame(25, &format!("cam-{}", i / 2))))?;
    }
    let page = c.vision_candidates(&q, &p)?;
    assert_eq!((page.total, page.analyzed), (4, 8));
    let last = Query {
        offset: 2,
        ..q.clone()
    };
    let warm = c.vision_candidates(&last, &p)?;
    assert_eq!(warm.groups.len(), 2);
    let g = &page.groups[0];
    let swap = c.vision_swap(&last, &p, &g.snapshot_id, &[revision(&g.members[1].asset)])?;
    assert_eq!(swap.candidates[0], g.members[1].asset.asset_id);
    assert_eq!(
        serde_json::to_value(c.vision_candidates(&q, &p)?)?,
        serde_json::to_value(&page)?
    );
    drop(c);
    let index = root.path().join("index");
    let mut c = Catalog::open(&index, &root.path().join("media"))?;
    let cold = c.vision_candidates(&last, &p)?;
    assert_eq!(serde_json::to_value(&warm)?, serde_json::to_value(&cold)?);
    let oldest = Query {
        sort: "oldest".into(),
        ..q.clone()
    };
    let minimum = a.iter().map(|a| &a.asset_id).min().unwrap();
    assert!(
        c.vision_candidates(&oldest, &p)?.groups[0]
            .members
            .iter()
            .any(|m| &m.asset.asset_id == minimum)
    );
    let favorite = Query {
        filter: "favorite".into(),
        ..q.clone()
    };
    assert_eq!(c.vision_candidates(&favorite, &p)?.total, 0);
    assert_eq!(c.vision_candidates(&q, &p)?.analyzed, 8);
    let external = Connection::open(index.join("catalog.sqlite"))?;
    external.execute("DELETE FROM analysis_cache", [])?;
    let stale = c.vision_candidates(&q, &p)?;
    assert_eq!((stale.total, stale.analyzed), (8, 0));
    edit(&mut c, "merge", &a[..2], None)?;
    assert!(c.vision_candidates(&q, &p).is_err());
    let updated = c.vision_candidates(&Query::default(), &p)?;
    assert_eq!(updated.total, 7);
    assert!(
        updated
            .groups
            .iter()
            .any(|g| g.manual && g.members.len() == 2)
    );
    Ok(())
}

#[test]
fn thirteenth_group_is_not_exposed_by_previous_page_or_by_failed_swaps() -> Result<()> {
    let names = (0..13).map(|n| format!("{n:02}.jpg")).collect::<Vec<_>>();
    let (root, mut c, a) = library(&names)?;
    for (i, asset) in a.iter().enumerate() {
        analyze(&mut c, asset, Some(&frame(20, &format!("cam-{i}"))))?;
    }
    let db = Connection::open(root.path().join("index/catalog.sqlite"))?;
    let seen = || {
        db.query_row("SELECT count(*) FROM ai_exposures", [], |r| {
            r.get::<_, usize>(0)
        })
    };
    let p = Profile::default();
    let first = Query {
        limit: 12,
        seq: Some(c.change_seq()?),
        ..Query::default()
    };
    let page = c.vision_candidates(&first, &p)?;
    assert_eq!((page.total, page.groups.len(), seen()?), (13, 12, 12));
    let last = c.matching(&first)?.pop().unwrap();
    let g = &page.groups[0];
    assert!(
        c.vision_swap(&first, &p, &g.snapshot_id, &[revision(&last)])
            .is_err()
    );
    c.suggestions(&first, &p)?;
    assert_eq!(seen()?, 12);
    let next = Query {
        offset: 12,
        ..first.clone()
    };
    let cross = c.vision_swap(&next, &p, &g.snapshot_id, &[revision(&g.members[0].asset)])?;
    assert_eq!(cross.snapshot_id, g.snapshot_id);
    assert_eq!(seen()?, 12);
    let final_page = c.vision_candidates(&next, &p)?;
    assert_eq!(final_page.groups[0].members[0].asset, last);
    assert_eq!(seen()?, 13);
    assert_eq!(c.change_seq()?, page.seq);
    Ok(())
}

#[test]
fn swapping_rechecks_both_the_cover_and_motion_before_returning_a_recommendation() -> Result<()> {
    let (root, mut c, assets) = library(&["other.jpg".to_owned()])?;
    let source = tempdir()?;
    tidy_fixtures::populate("G01", source.path());
    let batch = c
        .inventory_source(&id(), source.path(), &Default::default())?
        .batch_id;
    c.start_import(&id(), &batch, source.path())?;
    c.assemble(&batch)?;
    let q = Query::default();
    let p = Profile::default();
    let provisional = c
        .matching(&q)?
        .into_iter()
        .find(|a| a.members.iter().any(|m| m.role == "motion"))
        .unwrap();
    let pair = c.revise_assets(&id(), &[revision(&provisional)])?;
    analyze(&mut c, &pair, Some(&frame(22, "test")))?;
    analyze(&mut c, &assets[0], Some(&frame(24, "test")))?;
    edit(&mut c, "merge", &[assets[0].clone(), pair.clone()], None)?;
    let group = c
        .vision_candidates(&q, &p)?
        .groups
        .into_iter()
        .find(|g| g.manual)
        .unwrap();
    let db = Connection::open(root.path().join("index/catalog.sqlite"))?;
    let exposure = || {
        db.query_row("SELECT exposure_seq,(SELECT count(*) FROM ai_exposures) FROM ai_clear_history WHERE singleton=1",[],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,usize>(1)?)))
    };
    let baseline = (state(&db)?, exposure()?, c.change_seq()?);
    let swap = || c.vision_swap(&q, &p, &group.snapshot_id, &[revision(&pair)]);
    assert_eq!(swap()?.candidates[0], pair.asset_id);
    assert_eq!(pair.members.len(), 2);
    for member in &pair.members {
        let file = c.verify_file(&member.file_id)?;
        let original = fs::read(&file)?;
        let mut altered = original.clone();
        altered[0] ^= 1;
        fs::write(&file, altered)?;
        assert!(swap().is_err());
        fs::remove_file(&file)?;
        assert!(swap().is_err());
        assert_eq!(baseline, (state(&db)?, exposure()?, c.change_seq()?));
        fs::write(&file, original)?;
        assert_eq!(swap()?.candidates[0], pair.asset_id);
    }
    Ok(())
}

#[test]
fn explicit_selection_limits_candidates_and_exposure_across_pages() -> Result<()> {
    let names = (0..15)
        .map(|i| format!("item-{i:02}.jpg"))
        .collect::<Vec<_>>();
    let (root, mut c, a) = library(&names)?;
    for (i, asset) in a.iter().enumerate() {
        analyze(
            &mut c,
            asset,
            Some(&frame(25 - i as u8, &format!("device-{i}"))),
        )?;
    }
    // The strongest item is also pinned but never selected.
    edit(&mut c, "merge", &a[..3], None)?;
    edit(&mut c, "pin", &a[..3], Some(&a[0]))?;
    let db = Connection::open(root.path().join("index/catalog.sqlite"))?;
    let exposed = || -> Result<Vec<String>> {
        let mut ids = db.prepare("SELECT asset_id FROM ai_exposures ORDER BY asset_id")?;
        Ok(ids
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    };
    let p = Profile::default();
    let version = c.change_seq()?;
    let q = Query {
        limit: 1,
        offset: 12,
        seq: Some(version),
        ..Query::default()
    };
    let selected = [revision(&a[1]), revision(&a[2]), revision(&a[14])];
    let mut stale = selected.clone();
    stale[2].decision_rev += 1;
    assert!(c.vision_selection(&q, &p, &stale).is_err());
    stale[2].decision_rev -= 1;
    stale[2].asset_rev += 1;
    assert!(c.vision_selection(&q, &p, &stale).is_err());
    assert!(c.vision_selection(&q, &p, &[]).is_err());
    assert!(
        c.vision_selection(&q, &p, &[selected[0].clone(), selected[0].clone()])
            .is_err()
    );
    assert!(
        c.vision_selection(&q, &p, &vec![selected[0].clone(); 1025])
            .is_err()
    );
    let outside = Query {
        filter: "keep".into(),
        ..q.clone()
    };
    assert!(c.vision_selection(&outside, &p, &selected).is_err());
    assert!(exposed()?.is_empty());
    let groups = c.vision_selection(&q, &p, &selected)?;
    assert_eq!(groups.len(), 2);
    let projected = groups.iter().find(|g| g.manual).unwrap();
    assert!(projected.pinned_id.is_none());
    assert_eq!(projected.members.len(), 2);
    assert_eq!(projected.representative, a[1].asset_id);
    assert_eq!(
        projected.candidates,
        [a[1].asset_id.clone(), a[2].asset_id.clone()]
    );
    assert!(groups.iter().all(|g| g.snapshot_id.is_empty()));
    assert!(
        c.vision_swap(&q, &p, &projected.snapshot_id, &selected[..1])
            .is_err()
    );
    let mut expected = selected
        .iter()
        .map(|r| r.asset_id.clone())
        .collect::<Vec<_>>();
    expected.sort();
    assert_eq!(exposed()?, expected);
    assert_eq!(c.change_seq()?, version);
    Ok(())
}

#[test]
fn selection_does_not_regroup_an_automatic_burst_or_change_its_identity() -> Result<()> {
    let names = (0..5).map(|i| format!("item-{i}.jpg")).collect::<Vec<_>>();
    let (_root, mut c, a) = library(&names)?;
    for (i, asset) in a.iter().enumerate() {
        analyze(&mut c, asset, Some(&frame(25 - i as u8, "device")))?;
    }
    let p = Profile::default();
    let q = Query::default();
    let projection = c.vision_selection(&q, &p, &[revision(&a[4]), revision(&a[2])])?;
    let full = c.vision_candidates(&q, &p)?;
    assert_eq!((projection.len(), full.total), (1, 1));
    assert_eq!(projection[0].group_id, full.groups[0].group_id);
    assert_eq!(projection[0].members.len(), 2);
    assert_eq!(
        projection[0].candidates,
        [a[2].asset_id.clone(), a[4].asset_id.clone()]
    );
    Ok(())
}

#[test]
fn semantic_page_revalidates_all_preferences_before_any_exposure() -> Result<()> {
    use std::collections::HashMap;
    let names = (0..18).map(|i| format!("p{i:02}.jpg")).collect::<Vec<_>>();
    let (_root, mut c, assets) = library(&names)?;
    for (i, item) in assets.iter().enumerate() {
        analyze(
            &mut c,
            item,
            Some(&frame(25 - (i % 6) as u8, &format!("cam-{}", i / 6))),
        )?;
    }
    let q = Query {
        limit: 2,
        ..Default::default()
    };
    let p = Profile::default();
    let page = c.vision_candidates(&q, &p)?;
    assert_eq!(page.total, 3);
    let anchors = page
        .groups
        .iter()
        .map(|g| g.snapshot_id.clone())
        .collect::<Vec<_>>();
    let tail = |i: usize| revision(&page.groups[i].members[5].asset);
    let prefs = HashMap::from([
        (anchors[0].clone(), vec![tail(0)]),
        (anchors[1].clone(), vec![tail(1)]),
    ]);
    let result = c.vision_page_with_preferences(&q, &p, &anchors, &prefs)?;
    for (i, g) in result.iter().enumerate() {
        assert_eq!(g.snapshot_id, anchors[i]);
        assert_eq!(g.candidates[0], tail(i).asset_id);
        let old = c.vision_swap(&q, &p, &anchors[i], &[tail(i)])?;
        assert_eq!(serde_json::to_value(g)?, serde_json::to_value(old)?);
    }
    let before = c.stats()?.exposure_seq;
    let other = Query {
        offset: 1,
        ..q.clone()
    };
    assert!(
        c.vision_page_with_preferences(&other, &p, &anchors, &prefs)
            .is_err()
    );
    assert_eq!(before, c.stats()?.exposure_seq);
    let reversed = [anchors[1].clone(), anchors[0].clone()];
    assert!(
        c.vision_page_with_preferences(&q, &p, &reversed, &prefs)
            .is_err()
    );
    assert!(
        c.vision_page_with_preferences(&q, &p, &[], &HashMap::new())
            .is_err()
    );
    let invalid = |key: String, rows: Vec<Revision>| {
        c.vision_page_with_preferences(&q, &p, &anchors, &HashMap::from([(key, rows)]))
            .is_err()
    };
    assert!(invalid("hidden".into(), vec![tail(0)]));
    assert!(invalid(anchors[0].clone(), vec![]));
    assert!(invalid(anchors[0].clone(), vec![tail(0); 5]));
    assert!(invalid(anchors[1].clone(), vec![tail(0)]));
    let mut stale = tail(1);
    stale.decision_rev += 1;
    assert!(invalid(anchors[1].clone(), vec![stale]));
    let last = &page.groups[1].members[5].asset.members[0];
    fs::write(c.file_path(&last.file_id)?, vec![0; last.bytes as usize])?;
    assert!(
        c.vision_page_with_preferences(&q, &p, &anchors, &prefs)
            .is_err()
    );
    assert_eq!(before, c.stats()?.exposure_seq);
    Ok(())
}

#[test]
fn semantic_output_rejects_malformed_or_unnormalized_values() -> Result<()> {
    use tidy_catalog::analysis::semantic::{DIMENSIONS, Embedding};
    let key = "1".repeat(64);
    assert_eq!(DIMENSIONS, 384);
    let mut vector = [0f32; DIMENSIONS];
    for value in [0., 1e-25, 2., f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        vector[0] = value;
        assert!(Embedding::new(&key, &vector).is_err());
    }
    vector[0] = 1.;
    assert!(Embedding::new(&key, &vector[0..383]).is_err());
    assert!(Embedding::new(&key, &[1.; 385]).is_err());
    assert!(Embedding::new("wrong", &vector).is_err());
    assert!(Embedding::new(&"z".repeat(64), &vector).is_err());
    let valid = Embedding::new(&key, &vector)?;
    assert_eq!(valid.values(), &vector);
    assert_eq!(valid.contract(), key);
    Ok(())
}

#[test]
fn semantic_cache_commit_requires_live_generation_and_exact_payload() -> Result<()> {
    let (root, mut c, assets) = library(&["a.jpg".into(), "b.jpg".into()])?;
    let file = &assets[0].members[0].file_id;
    let sha = c.file_digest(file)?;
    let key = &"a".repeat(64);
    let payload = &"b".repeat(64);
    let version = c.change_seq()?;
    let generation = c.vision_clear_generation()?;
    let (paused, fence) = c.analysis_generation()?;
    assert!(!paused);
    let accepted = |c: &Catalog| c.vision_cache_accepted(file, &sha, key, payload, generation);
    assert!(!accepted(&c)?);
    assert!(
        c.accept_vision_cache(file, key, key, payload, fence, generation)
            .is_err()
    );
    assert!(
        c.accept_vision_cache(file, &sha, key, "", fence, generation)
            .is_err()
    );
    c.accept_vision_cache(file, &sha, key, payload, fence, generation)?;
    assert!(accepted(&c)?);
    assert!(!c.vision_cache_accepted(file, &sha, key, key, generation)?);
    assert!(!c.vision_cache_accepted(file, &sha, payload, payload, generation)?);
    assert!(!c.vision_cache_accepted(file, &sha, key, payload, generation + 1)?);
    // The legacy descriptor is not accidentally satisfied by a semantic reference.
    analyze(&mut c, &assets[0], Some(&frame(22, "camera")))?;
    assert!(
        c.analysis_task(&revision(&assets[0]), &Profile::default())?
            .is_none()
    );
    assert!(accepted(&c)?);
    let namespace = Profile {
        model_id: "\u{1f}semantic-ref-v1".into(),
        preprocessing_rev: key.clone(),
    };
    assert!(c.analysis_task(&revision(&assets[0]), &namespace).is_err());
    edit(&mut c, "pause", &[], None)?;
    assert!(c.analysis_generation()?.0);
    assert!(
        c.accept_vision_cache(file, &sha, key, payload, fence, generation)
            .is_err()
    );
    edit(&mut c, "resume", &[], None)?;
    assert!(
        c.accept_vision_cache(file, &sha, key, payload, fence, generation)
            .is_err()
    );
    assert!(accepted(&c)?);
    assert_eq!(generation, c.vision_clear_generation()?);
    drop(c);
    let mut c = Catalog::open(&root.path().join("index"), &root.path().join("media"))?;
    assert!(accepted(&c)?);
    let backup = tempdir()?;
    let snap = c.snapshot("cut", backup.path())?;
    let root2 = tempdir()?;
    let media2 = tempdir()?;
    let restored = Catalog::restore(
        backup.path(),
        &snap.digest,
        root2.path(),
        media2.path(),
        false,
    )?;
    assert!(!accepted(&restored)?);
    let stale = c.analysis_generation()?.1;
    edit(&mut c, "clear", &[], None)?;
    assert!(!accepted(&c)?);
    let current = c.vision_clear_generation()?;
    assert_eq!(current, generation + 1);
    assert!(
        c.accept_vision_cache(file, &sha, key, payload, stale, current)
            .is_err()
    );
    assert!(
        c.accept_vision_cache(
            file,
            &sha,
            key,
            payload,
            c.analysis_generation()?.1,
            generation
        )
        .is_err()
    );
    assert!(!c.vision_cache_accepted(file, &sha, key, payload, current)?);
    assert_eq!(version, c.change_seq()?);
    Ok(())
}

#[test]
fn semantic_candidates_keep_priorities_and_fall_back_atomically() -> Result<()> {
    use tidy_catalog::analysis::semantic::{Embedding, Features, Strategy, diversify};
    let names = (0..11).map(|i| format!("p{i:02}.jpg")).collect::<Vec<_>>();
    let (_root, mut c, assets) = library(&names)?;
    let contract = "1".repeat(64);
    let mut features = Features::new();
    for (i, a) in assets.iter().enumerate() {
        analyze(&mut c, a, Some(&frame(25 - i as u8, "camera")))?;
        let mut v = [0.; 384];
        v[if i == 4 {
            1
        } else if i == 10 {
            2
        } else {
            0
        }] = 1.;
        features.insert(a.members[0].file_id.clone(), Embedding::new(&contract, &v)?);
    }
    let q = Query::default();
    let p = Profile::default();
    let mut group = c.vision_candidates(&q, &p)?.groups.remove(0);
    let ids = |indices: &[usize]| {
        indices
            .iter()
            .map(|&i| assets[i].asset_id.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(group.candidates, ids(&[0, 1, 2, 3]));
    let original = serde_json::to_value(&group)?;
    let mut incomplete = features.clone();
    let file = &assets[10].members[0].file_id;
    let original_vector = incomplete.remove(file).unwrap();
    assert!(!diversify(&mut group, &incomplete, Strategy::QualityPool));
    assert_eq!(serde_json::to_value(&group)?, original);
    incomplete.insert(
        file.clone(),
        Embedding::new(&"2".repeat(64), original_vector.values())?,
    );
    assert!(!diversify(&mut group, &incomplete, Strategy::ExploreLast));
    assert_eq!(serde_json::to_value(&group)?, original);
    assert!(diversify(&mut group, &features, Strategy::QualityPool));
    assert_eq!(group.candidates, ids(&[0, 4, 1, 2]));
    assert!(diversify(&mut group, &features, Strategy::ExploreLast));
    assert_eq!(group.candidates, ids(&[0, 4, 1, 10]));
    assert_eq!(
        group
            .members
            .iter()
            .filter(|m| m.selection.is_some())
            .count(),
        4
    );
    assert_eq!(
        serde_json::to_value(&c.vision_candidates(&q, &p)?.groups[0])?,
        original
    );
    edit(&mut c, "merge", &assets, None)?;
    edit(&mut c, "pin", &assets, Some(&assets[8]))?;
    let pinned = c.vision_candidates(&q, &p)?.groups.remove(0);
    let mut swapped = c.vision_swap(&q, &p, &pinned.snapshot_id, &[revision(&assets[9])])?;
    assert!(diversify(&mut swapped, &features, Strategy::QualityPool));
    assert_eq!(swapped.candidates, ids(&[9, 8, 0, 4]));
    assert_eq!(swapped.priority, 3);
    let chosen = assets[5..9].iter().map(revision).collect::<Vec<_>>();
    let mut forced = c.vision_swap(&q, &p, &pinned.snapshot_id, &chosen)?;
    assert!(!diversify(&mut forced, &features, Strategy::ExploreLast));
    assert_eq!(forced.candidates, ids(&[5, 6, 7, 8]));
    let explicit = assets[..7].iter().map(revision).collect::<Vec<_>>();
    let mut scoped = c.vision_selection(&q, &p, &explicit)?.remove(0);
    assert!(scoped.pinned_id.is_none());
    assert!(diversify(&mut scoped, &features, Strategy::ExploreLast));
    assert_eq!(scoped.candidates, ids(&[0, 1, 2, 4]));
    assert_eq!(scoped.members.len(), 7);
    let mut small = c.vision_selection(&q, &p, &explicit[..4])?.remove(0);
    assert!(!diversify(&mut small, &features, Strategy::QualityPool));
    assert_eq!(small.candidates, ids(&[0, 1, 2, 3]));
    Ok(())
}
