use anyhow::Result;
use rusqlite::{Connection, OpenFlags};
use std::{fs, path::Path};
mod common;
use common::tempdir;
use tempfile::TempDir;
use tidy_catalog::{
    Catalog,
    decisions::{Asset, Change, Query, Revision},
    id,
};
use tidy_fixtures::populate;

fn setup() -> Result<(TempDir, Catalog)> {
    let dir = tempdir()?;
    for p in ["media", "index"] {
        fs::create_dir(dir.path().join(p))?;
    }
    let catalog = Catalog::create(&dir.path().join("index"), &dir.path().join("media"))?;
    Ok((dir, catalog))
}
fn accept(c: &mut Catalog, path: &Path) -> Result<String> {
    let batch = c
        .inventory_source(&id(), path, &Default::default())?
        .batch_id;
    c.start_import(&id(), &batch, path)?;
    Ok(batch)
}
fn rev(a: &Asset) -> Revision {
    Revision {
        asset_id: a.asset_id.clone(),
        asset_rev: a.asset_rev,
        decision_rev: a.decision_rev,
    }
}
fn select(c: &mut Catalog, a: &Asset) -> Result<bool> {
    Ok(c.apply_decision(
        &id(),
        &[Change {
            asset_id: a.asset_id.clone(),
            asset_rev: a.asset_rev,
            decision_rev: a.decision_rev,
            action: "select".into(),
            rating: None,
        }],
    )?
    .results[0]
        .applied)
}
fn count(c: &Catalog, sql: &str) -> Result<usize> {
    let db = Connection::open_with_flags(
        c.root().join("catalog.sqlite"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    Ok(db.query_row(sql, [], |r| r.get(0))?)
}

#[test]
fn g01_unique_bytes_distinct_assets_and_review_confirmation() -> Result<()> {
    let (_dir, mut c) = setup()?;
    let src = tempdir()?;
    populate("G01", src.path());
    let batch = accept(&mut c, src.path())?;
    assert_eq!(c.unassembled_batches()?, [batch.as_str()]);
    let report = c.assemble(&batch)?;
    assert!(c.unassembled_batches()?.is_empty());
    assert_eq!(report.groups, 5);
    assert_eq!(report.assets, 4);
    assert_eq!(report.review, 1);
    assert_eq!(count(&c, "SELECT count(*) FROM files")?, 5);
    assert_eq!(count(&c, "SELECT count(*) FROM expected_members")?, 6);
    assert_eq!(count(&c, "SELECT count(*) FROM backup_pending")?, 5);
    let page = c.page(&Query::default())?;
    assert_eq!(page.total, 4);
    assert!(
        page.items
            .iter()
            .any(|a| a.members[0].role == "embedded" && a.members.len() == 1)
    );
    let pair = page.items.iter().find(|a| a.members.len() == 2).unwrap();
    assert_eq!(pair.state, "needs_review");
    assert_eq!(pair.members[0].role, "still");
    assert_eq!(pair.members[1].role, "motion");
    assert!(!select(&mut c, pair)?);
    let next = c.revise_assets("confirm", &[rev(pair)])?;
    assert_eq!(next.asset_rev, 2);
    assert_eq!(next.state, "complete");
    assert_eq!(next, c.revise_assets("confirm", &[rev(pair)])?);
    assert!(select(&mut c, &next)?);
    let seq = c.change_seq()?;
    assert_eq!(report, c.assemble(&batch)?);
    assert_eq!(seq, c.change_seq()?);
    assert_eq!(c.page(&Query::default())?.selected, 1);
    Ok(())
}

#[test]
fn g02_ambiguous_ids_and_shared_still_with_distinct_motion() -> Result<()> {
    let (_dir, mut c) = setup()?;
    let src = tempdir()?;
    populate("G02", src.path());
    let batch = accept(&mut c, src.path())?;
    c.assemble(&batch)?;
    let items = c.matching(&Query::default())?;
    let certain = items
        .iter()
        .filter(|a| a.state == "complete")
        .collect::<Vec<_>>();
    assert_eq!(certain.len(), 1);
    assert_eq!(certain[0].members[0].name, "shot.jpg");
    assert_eq!(certain[0].members[1].name, "renamed.mov");
    let pairs = items
        .iter()
        .filter(|a| a.state == "needs_review" && a.members.len() == 2)
        .collect::<Vec<_>>();
    assert_eq!(pairs.len(), 2);
    assert_eq!(pairs[0].members[0].file_id, pairs[1].members[0].file_id);
    assert_ne!(pairs[0].members[1].file_id, pairs[1].members[1].file_id);
    let lone = tempdir()?;
    fs::copy(
        src.path().join("alpha.mov"),
        lone.path().join("independent.mov"),
    )?;
    let batch = accept(&mut c, lone.path())?;
    c.assemble(&batch)?;
    let video = c
        .matching(&Query::default())?
        .into_iter()
        .find(|a| a.members[0].name == "independent.mov")
        .unwrap();
    assert_eq!(video.state, "complete");
    assert_eq!(video.members[0].role, "video");
    assert!(
        pairs
            .iter()
            .any(|a| a.members[1].file_id == video.members[0].file_id)
    );
    Ok(())
}

#[test]
fn provisional_subset_never_inherits_selection_and_retry_has_lineage() -> Result<()> {
    let (_dir, mut c) = setup()?;
    let src = tempdir()?;
    let item = tempdir()?;
    populate("G04", src.path());
    fs::copy(
        src.path().join("live.jpg"),
        item.path().join("original.jpg"),
    )?;
    let first = accept(&mut c, item.path())?;
    c.assemble(&first)?;
    let original = c.matching(&Query::default())?.pop().unwrap();
    assert!(select(&mut c, &original)?);
    let batch = c
        .inventory_source("scan", src.path(), &Default::default())?
        .batch_id;
    let partial = c.start_import_with("initial", &batch, src.path(), |n| n == 0)?;
    assert_eq!(partial.reused, 1);
    assert_eq!(c.assemble(&batch)?.incomplete, 1);
    let provisional = c
        .matching(&Query {
            filter: "review".into(),
            ..Default::default()
        })?
        .pop()
        .unwrap();
    assert_eq!(provisional.members.len(), 1);
    assert_ne!(provisional.asset_id, original.asset_id);
    assert_eq!(provisional.decision, "pending");
    assert!(!select(&mut c, &provisional)?);
    assert_eq!(
        count(
            &c,
            "SELECT count(*) FROM expected_members WHERE file_id IS NULL"
        )?,
        1
    );
    assert_eq!(c.start_import("retry", &batch, src.path())?.copied, 1);
    assert_eq!(c.unassembled_batches()?, [batch.as_str()]);
    assert_eq!(c.assemble(&batch)?.incomplete, 0);
    let pair = c.asset(&provisional.asset_id)?;
    assert_eq!(pair.asset_rev, 2);
    assert_eq!(pair.members.len(), 2);
    assert_eq!(pair.state, "needs_review");
    let current = c.asset(&original.asset_id)?;
    assert_eq!(current.decision, "select");
    let merged = c.revise_assets("merge", &[rev(&current), rev(&pair)])?;
    assert_eq!(merged.asset_id, original.asset_id);
    assert_eq!(merged.decision, "pending");
    assert_eq!(merged.members.len(), 2);
    assert!(c.asset(&pair.asset_id).is_err());
    assert_eq!(count(&c, "SELECT count(*) FROM asset_lineage")?, 3);
    assert_eq!(
        count(&c, "SELECT count(*) FROM decisions WHERE decision='select'")?,
        1
    );
    let seq = c.change_seq()?;
    c.assemble(&batch)?;
    assert_eq!(c.change_seq()?, seq);
    assert_eq!(c.page(&Query::default())?.total, 1);
    Ok(())
}

#[test]
fn raw_sidecar_bindings_and_late_member_do_not_silently_change_selection() -> Result<()> {
    let (_dir, mut c) = setup()?;
    let src = tempdir()?;
    for f in ["A.dng", "A.jpg", "A.dng.xmp", "A.jpg.xmp"] {
        fs::write(src.path().join(f), f)?;
    }
    let batch = accept(&mut c, src.path())?;
    c.assemble(&batch)?;
    let page = c.page(&Query::default())?;
    assert_eq!(page.total, 1);
    let group = &page.items[0];
    assert_eq!(group.members.len(), 4);
    assert_eq!(group.members[0].role, "photo");
    assert_eq!(group.members[1].role, "raw");
    assert_eq!(group.members[2].owner_ext, "dng");
    assert_eq!(group.members[3].owner_ext, "jpg");
    assert!(select(&mut c, group)?);
    let late = tempdir()?;
    fs::write(late.path().join("A.aae"), b"adjustments")?;
    let batch = accept(&mut c, late.path())?;
    c.assemble(&batch)?;
    let page = c.page(&Query::default())?;
    let orphan = page
        .items
        .iter()
        .find(|a| a.members[0].role == "sidecar")
        .unwrap();
    assert!(c.revise_assets("solo", &[rev(orphan)]).is_err());
    assert!(
        c.revise_assets("stale", &[rev(group), rev(orphan)])
            .is_err()
    );
    let current = c.asset(&group.asset_id)?;
    assert_eq!(current.decision, "select");
    let next = c.revise_assets("attach", &[rev(&current), rev(orphan)])?;
    assert_eq!(next.members.len(), 5);
    assert_eq!(next.decision, "pending");
    assert_eq!(count(&c, "SELECT count(*) FROM asset_lineage")?, 2);
    Ok(())
}

#[test]
fn time_is_camera_local_and_fallback_survives_invalid_media() -> Result<()> {
    let (_dir, mut c) = setup()?;
    let src = tempdir()?;
    populate("G03", src.path());
    let batch = accept(&mut c, src.path())?;
    c.assemble(&batch)?;
    let all = c.matching(&Query::default())?;
    let edge = all
        .iter()
        .find(|a| a.members[0].name == "edge.mp4")
        .unwrap();
    assert_eq!(edge.capture_time, "2024-02-01 00:00:00");
    assert!(all.iter().all(|a| !a.capture_time.is_empty()));
    Ok(())
}

#[test]
fn a_missing_copy_does_not_block_unrelated_assets_or_hide_the_gap() -> Result<()> {
    let (dir, mut c) = setup()?;
    let src = tempdir()?;
    fs::write(src.path().join("a.jpg"), b"first")?;
    fs::write(src.path().join("b.jpg"), b"second")?;
    let batch = accept(&mut c, src.path())?;
    let file = c.items(&batch, 0, 10)?[0].file_id.clone().unwrap();
    let path = c.file_path(&file)?;
    let away = dir.path().join("away");
    fs::rename(&path, &away)?;
    drop(c);
    let mut c = Catalog::open(&dir.path().join("index"), &dir.path().join("media"))?;
    let partial = c.assemble(&batch)?;
    assert_eq!(partial.incomplete, 1);
    assert_eq!(partial.assets, 1);
    assert_eq!(c.page(&Query::default())?.items[0].members[0].name, "b.jpg");
    assert_eq!(c.unassembled_batches()?, [batch.as_str()]);
    fs::rename(&away, &path)?;
    assert_eq!(c.assemble(&batch)?.assets, 2);
    assert!(c.unassembled_batches()?.is_empty());
    let a = c
        .matching(&Query::default())?
        .into_iter()
        .find(|a| a.members[0].name == "a.jpg")
        .unwrap();
    fs::write(&path, b"wrong")?;
    assert_eq!(c.assemble(&batch)?.incomplete, 1);
    assert_eq!(c.asset(&a.asset_id)?.state, "incomplete");
    assert!(!select(&mut c, &a)?);
    fs::write(&path, b"first")?;
    assert_eq!(c.assemble(&batch)?.incomplete, 0);
    assert_eq!(c.asset(&a.asset_id)?, a);
    assert_eq!(count(&c, "SELECT count(*) FROM asset_versions")?, 2);
    Ok(())
}

#[test]
fn retry_after_manually_replacing_a_provisional_pair_does_not_rewrite_it() -> Result<()> {
    let (_dir, mut c) = setup()?;
    let src = tempdir()?;
    populate("G04", src.path());
    let batch = c
        .inventory_source("scan", src.path(), &Default::default())?
        .batch_id;
    c.start_import_with("partial", &batch, src.path(), |n| n == 0)?;
    c.assemble(&batch)?;
    let clip = tempdir()?;
    fs::copy(src.path().join("live.mov"), clip.path().join("late.mov"))?;
    let late = accept(&mut c, clip.path())?;
    c.assemble(&late)?;
    let items = c.matching(&Query::default())?;
    let video = items.iter().find(|a| a.state == "complete").unwrap();
    let provisional = items.iter().find(|a| a.state == "incomplete").unwrap();
    let combined = c.revise_assets("manual", &[rev(video), rev(provisional)])?;
    assert!(select(&mut c, &combined)?);
    c.start_import("finish", &batch, src.path())?;
    let report = c.assemble(&batch)?;
    assert_eq!(report, c.assemble(&batch)?);
    assert_eq!(c.asset(&combined.asset_id)?.decision, "select");
    assert!(c.asset(&provisional.asset_id).is_err());
    Ok(())
}

#[test]
fn only_the_complete_identified_pair_can_reuse_a_previous_selection() -> Result<()> {
    let (_dir, mut c) = setup()?;
    let fixture = tempdir()?;
    populate("G02", fixture.path());
    let first = tempdir()?;
    let again = tempdir()?;
    for (dir, stem) in [(first.path(), "original"), (again.path(), "renamed")] {
        fs::copy(
            fixture.path().join("a/shot.jpg"),
            dir.join(format!("{stem}.jpg")),
        )?;
        fs::copy(
            fixture.path().join("b/renamed.mov"),
            dir.join(format!("{stem}.mov")),
        )?;
    }
    let original = accept(&mut c, first.path())?;
    c.assemble(&original)?;
    let selected = c.matching(&Query::default())?.pop().unwrap();
    assert!(select(&mut c, &selected)?);
    let batch = c
        .inventory_source("scan", again.path(), &Default::default())?
        .batch_id;
    c.start_import_with("partial", &batch, again.path(), |n| n == 0)?;
    assert_eq!(c.assemble(&batch)?.incomplete, 1);
    assert_eq!(c.page(&Query::default())?.total, 2);
    assert_eq!(c.page(&Query::default())?.selected, 1);
    c.start_import("retry", &batch, again.path())?;
    let complete = c.assemble(&batch)?;
    assert_eq!(complete.incomplete, 0);
    assert_eq!(complete.review, 0);
    let active = c.page(&Query::default())?;
    assert_eq!(active.total, 1);
    assert_eq!(active.items[0].asset_id, selected.asset_id);
    assert_eq!(active.items[0].decision, "select");
    assert_eq!(count(&c, "SELECT count(*) FROM asset_lineage")?, 1);
    assert_eq!(count(&c, "SELECT count(*) FROM files")?, 2);
    assert_eq!(count(&c, "SELECT count(*) FROM expected_members")?, 4);
    let before = c.change_seq()?;
    c.assemble(&batch)?;
    assert_eq!(before, c.change_seq()?);
    Ok(())
}

#[test]
fn video_first_is_not_an_independent_asset_until_the_still_is_confirmed() -> Result<()> {
    let (_dir, mut c) = setup()?;
    let fixture = tempdir()?;
    populate("G02", fixture.path());
    let motion = accept(&mut c, &fixture.path().join("b"))?;
    assert_eq!(c.assemble(&motion)?.incomplete, 1);
    let movie = c.page(&Query::default())?.items.pop().unwrap();
    assert_eq!(movie.members[0].role, "motion");
    assert!(!select(&mut c, &movie)?);
    let still = accept(&mut c, &fixture.path().join("a"))?;
    assert_eq!(c.assemble(&still)?.incomplete, 1);
    let photo = c
        .matching(&Query::default())?
        .into_iter()
        .find(|a| a.members[0].role == "still")
        .unwrap();
    let merged = c.revise_assets("confirm", &[rev(&movie), rev(&photo)])?;
    assert_eq!(merged.state, "complete");
    assert_eq!(merged.members.len(), 2);
    assert_eq!(merged.members[0].role, "still");
    assert_eq!(merged.members[1].role, "motion");
    assert_eq!(c.page(&Query::default())?.total, 1);
    Ok(())
}
