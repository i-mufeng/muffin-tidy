use anyhow::Result;
use std::{fs, path::Path};
mod common;
use common::tempdir;
use tempfile::TempDir;
use tidy_catalog::export::ExportRequest;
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

fn decide(c: &mut Catalog, a: &Asset, action: &str) -> Result<Asset> {
    let receipt = c.apply_decision(
        &id(),
        &[Change {
            asset_id: a.asset_id.clone(),
            asset_rev: a.asset_rev,
            decision_rev: a.decision_rev,
            action: action.into(),
            rating: (action == "rate").then_some(5),
        }],
    )?;
    assert!(receipt.results[0].applied);
    c.asset(&a.asset_id)
}

#[test]
fn cross_page_delivery_preserves_sidecars_stops_stale_plans_and_replays() -> Result<()> {
    let (_dir, mut c) = setup()?;
    let src = tempdir()?;
    let out = tempdir()?;
    for name in ["A.dng", "A.jpg", "A.dng.xmp", "A.jpg.xmp", "B.jpg", "C.jpg"] {
        fs::write(src.path().join(name), name)?;
    }
    let batch = accept(&mut c, src.path())?;
    c.assemble(&batch)?;
    let mut req = ExportRequest {
        query: Query {
            limit: 1,
            ..Default::default()
        },
        scope: "all".into(),
        representation: "originals".into(),
        checked: vec![],
    };
    let plan = c.plan_export("preview", out.path(), &req)?;
    assert_eq!((plan.assets, plan.files), (3, 6));
    assert!(
        plan.entries
            .iter()
            .any(|e| e.relative_target.ends_with(".dng.xmp"))
    );
    assert!(
        plan.entries
            .iter()
            .any(|e| e.relative_target.ends_with(".jpg.xmp"))
    );
    assert_eq!(fs::read_dir(out.path())?.count(), 0);
    let raw = c.asset(
        &plan
            .entries
            .iter()
            .find(|e| e.role == "raw")
            .unwrap()
            .asset_id,
    )?;
    let selected = decide(&mut c, &raw, "select")?;
    let first = c.commit_export("send", &plan.plan_id, &plan.digest)?;
    assert_eq!((first.copied, first.errors.len()), (2, 1));
    assert_eq!(
        c.commit_export("send", &plan.plan_id, &plan.digest)?.copied,
        2
    );
    assert!(
        c.commit_export("twice", &plan.plan_id, &plan.digest)
            .is_err()
    );
    req.scope = "selected".into();
    let plan = c.plan_export("second", out.path(), &req)?;
    assert_eq!(plan.files, 4);
    let conflict = out.path().join(&plan.entries[0].relative_target);
    fs::create_dir_all(conflict.parent().unwrap())?;
    fs::write(&conflict, b"foreign")?;
    assert_eq!(
        c.commit_export("two", &plan.plan_id, &plan.digest)?.copied,
        0
    );
    let plan = c.plan_export("third", out.path(), &req)?;
    assert_eq!(
        c.commit_export("three", &plan.plan_id, &plan.digest)?
            .copied,
        4
    );
    for e in &plan.entries {
        assert_eq!(
            fs::read(out.path().join(&e.relative_target))?,
            fs::read(c.verify_file(&e.file_id)?)?
        );
    }
    assert_eq!(fs::read(conflict)?, b"foreign");
    assert_eq!(c.plan_export("repeat", out.path(), &req)?.existing, 4);
    req.scope = "checked".into();
    req.checked = vec![rev(&selected)];
    req.representation = "primary".into();
    let primary = c.plan_export("primary", out.path(), &req)?;
    assert_eq!(primary.files, 1);
    assert_eq!(primary.entries[0].role, "photo");
    let path = c.verify_file(&primary.entries[0].file_id)?;
    fs::write(path, b"Z.jpg")?;
    assert_eq!(
        c.commit_export("changed", &primary.plan_id, &primary.digest)?
            .errors
            .len(),
        1
    );
    Ok(())
}

#[test]
fn two_generations_json_only_recovery_and_no_task_replay() -> Result<()> {
    let (dir, mut c) = setup()?;
    let src = tempdir()?;
    populate("G01", src.path());
    let batch = accept(&mut c, src.path())?;
    c.assemble(&batch)?;
    let pair = c
        .matching(&Query::default())?
        .into_iter()
        .find(|x| x.members.len() == 2)
        .unwrap();
    let a = c.revise_assets("review", &[rev(&pair)])?;
    let a = decide(&mut c, &a, "select")?;
    let a = decide(&mut c, &a, "rate")?;
    let extra = tempdir()?;
    fs::write(extra.path().join("orphan.xmp"), b"XMP")?;
    accept(&mut c, extra.path())?;
    let missing = tempdir()?;
    populate("G04", missing.path());
    let partial = c
        .inventory_source("live-partial", missing.path(), &Default::default())?
        .batch_id;
    c.start_import_with("still", &partial, missing.path(), |n| n == 0)?;
    let incomplete = c.assemble(&partial)?;
    assert_eq!(incomplete.incomplete, 1);
    let detached = tempdir()?;
    for name in [
        "raw.dng",
        "raw.jpg",
        "raw.dng.xmp",
        "raw.jpg.xmp",
        "alone.aae",
    ] {
        fs::write(detached.path().join(name), name)?;
    }
    let batch = accept(&mut c, detached.path())?;
    c.assemble(&batch)?;
    let check = c.matching(&Query::default())?;
    let expected_count = c.stats()?.files;
    let secondary = || match std::env::var_os("MTIDY_SECOND_DISK_TEST") {
        Some(path) => tempfile::tempdir_in(path),
        None => tempdir(),
    };
    let one = secondary()?;
    let two = secondary()?;
    let s = c.snapshot("one", one.path())?;
    assert_eq!(s.files as u64, expected_count);
    assert_eq!(c.stats()?.last_snapshot, Some(s.clone()));
    assert_eq!(c.stats()?.pending_backup, 0);
    assert_eq!(s, c.snapshot("one", one.path())?);
    let rejected = decide(&mut c, &a, "reject")?;
    assert!(c.stats()?.pending_decisions > 0);
    let new = c.snapshot("two", two.path())?;
    assert_ne!(s.digest, new.digest);
    assert!(s.through_seq < new.through_seq);
    assert_eq!(s.files, new.files);
    assert_eq!(c.stats()?.pending_decisions, 0);
    let epoch = c.epoch().to_owned();
    let library = c.library_id().to_owned();
    drop(c);
    drop(dir);
    drop(src);
    drop(extra);
    drop(detached);
    drop(missing);
    for (folder, digest, json, expected) in [
        (one.path(), &s.digest, false, &a),
        (two.path(), &new.digest, true, &rejected),
    ] {
        let index = tempdir()?;
        let media = tempdir()?;
        if json {
            fs::remove_file(folder.join("catalog.sqlite"))?;
        }
        let started = std::time::Instant::now();
        let mut restored = Catalog::restore(folder, digest, index.path(), media.path(), json)?;
        assert_ne!(restored.epoch(), epoch);
        assert_eq!(restored.library_id(), library);
        eprintln!(
            "json_only={json} files={} restore={:?}",
            s.files,
            started.elapsed()
        );
        assert_eq!(restored.stats()?.pending_backup, expected_count);
        assert!(restored.stats()?.last_snapshot.is_none());
        for original in &check {
            if original.asset_id != a.asset_id {
                assert_eq!(&restored.asset(&original.asset_id)?, original);
            }
        }
        let recovered = restored.items(&partial, 0, 128)?;
        assert!(recovered.iter().any(|item| item.file_id.is_none()));
        assert_eq!(restored.stats()?.unassembled, 1);
        assert!(restored.batches()?.iter().all(|b| b.state == "restored"));
        assert_eq!(&restored.asset(&expected.asset_id)?, expected);
        if json {
            assert_eq!(
                decide(&mut restored, expected, "restore")?.decision,
                "select"
            );
        }
        drop(restored);
        Catalog::open(index.path(), media.path())?;
    }
    Ok(())
}

#[test]
fn invalid_backup_never_writes_originals_or_restores_over_existing_data() -> Result<()> {
    let (_dir, mut c) = setup()?;
    let src = tempdir()?;
    fs::write(src.path().join("a.jpg"), b"good")?;
    accept(&mut c, src.path())?;
    let copy = tempdir()?;
    let s = c.snapshot("copy", copy.path())?;
    let a = tempdir()?;
    let b = tempdir()?;
    assert!(Catalog::restore(copy.path(), "bad", a.path(), b.path(), false).is_err());
    assert!(Catalog::restore(copy.path(), &s.digest, a.path(), copy.path(), false).is_err());
    let mut path = copy.path().join("Originals");
    while path.is_dir() {
        path = fs::read_dir(path)?.next().unwrap()?.path();
    }
    fs::write(path, b"evil")?;
    assert!(Catalog::verify_snapshot(copy.path(), &s.digest).is_err());
    assert!(Catalog::restore(copy.path(), &s.digest, a.path(), b.path(), true).is_err());
    assert_eq!(
        fs::read_dir(a.path())?.count() + fs::read_dir(b.path())?.count(),
        0
    );
    Ok(())
}

#[test]
fn export_rechecks_generated_subdirectories_for_other_libraries() -> Result<()> {
    let (_base, mut c) = setup()?;
    let src = tempdir()?;
    fs::write(src.path().join("picture.jpg"), b"picture")?;
    let batch = accept(&mut c, src.path())?;
    c.assemble(&batch)?;
    let target = tempdir()?;
    let request = ExportRequest {
        query: Default::default(),
        scope: "all".into(),
        representation: "originals".into(),
        checked: vec![],
    };
    let plan = c.plan_export(&id(), target.path(), &request)?;
    let file = target.path().join(&plan.entries[0].relative_target);
    let folder = file.parent().unwrap();
    fs::create_dir_all(folder)?;
    let index = tempdir()?;
    let _other = Catalog::create(index.path(), folder)?;
    let result = c.commit_export(&id(), &plan.plan_id, &plan.digest)?;
    assert_eq!((result.copied, result.errors.len()), (0, 1));
    assert!(!file.exists());
    assert!(c.plan_export(&id(), target.path(), &request).is_err());
    Ok(())
}

#[test]
fn new_and_restored_libraries_cannot_write_inside_existing_originals() -> Result<()> {
    let (_dir, mut c) = setup()?;
    let src = tempdir()?;
    fs::write(src.path().join("asset.jpg"), b"photo")?;
    accept(&mut c, src.path())?;
    let backup = tempdir()?;
    let s = c.snapshot("copy", backup.path())?;
    let other = tempdir()?;
    let old = c.snapshot("previous", other.path())?;
    let free = tempdir()?;
    for parent in [other.path(), c.media()] {
        let nested = parent.join("Originals/nested");
        fs::create_dir(&nested)?;
        assert!(Catalog::create(free.path(), &nested).is_err());
        assert!(Catalog::restore(backup.path(), &s.digest, &nested, free.path(), false).is_err());
        assert_eq!(fs::read_dir(&nested)?.count(), 0);
        assert_eq!(fs::read_dir(free.path())?.count(), 0);
    }
    Catalog::verify_snapshot(other.path(), &old.digest)?;
    Ok(())
}

#[test]
fn recovery_isolation_and_media_rebinding() -> Result<()> {
    let (base, mut c) = setup()?;
    let src = tempdir()?;
    fs::write(src.path().join("asset.jpg"), b"image")?;
    let batch = accept(&mut c, src.path())?;
    c.assemble(&batch)?;
    let backup = tempdir()?;
    let s = c.snapshot("keep", backup.path())?;
    let req = ExportRequest {
        query: Default::default(),
        scope: "all".into(),
        representation: "originals".into(),
        checked: vec![],
    };
    assert!(c.plan_export("extra", backup.path(), &req).is_err());
    let originals = backup.path().join("Originals");
    assert!(c.plan_export("extra", &originals, &req).is_err());
    fs::write(originals.join("extra.jpg"), b"unexpected")?;
    assert!(Catalog::verify_snapshot(backup.path(), &s.digest).is_err());
    let index = c.root().to_owned();
    let media = c.media().to_owned();
    drop(c);
    let next = base.path().join("disk");
    fs::rename(&media, &next)?;
    drop(Catalog::open(&index, &next)?);
    let db = rusqlite::Connection::open(index.join("catalog.sqlite"))?;
    db.execute_batch(
        "CREATE TABLE restore_pending(pending INTEGER); INSERT INTO restore_pending VALUES(1);",
    )?;
    drop(db);
    assert!(Catalog::open(&index, &next).is_err());
    Ok(())
}
