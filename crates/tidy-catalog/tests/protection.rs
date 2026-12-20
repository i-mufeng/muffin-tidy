//! Run the ignored end-to-end case with MTIDY_TEST_RESTIC pointing at a
//! verified 0.20.0 binary and MTIDY_SECOND_DISK_TEST set to a second disk.
//! No personal data, network, existing credentials or repositories are used.
use anyhow::{Context, Result};
use std::{env, fs, path::Path};
use tempfile::tempdir;
use tidy_catalog::{
    Catalog,
    decisions::{Change, Query},
    id,
    protection::{Destination, RESTIC_VERSION, Restic, Settings},
};

fn settings() -> Settings {
    Settings {
        key_ref: id(),
        interval_hours: 24,
        upload_kib: 0,
        download_kib: 0,
    }
}

#[test]
#[ignore = "requires pinned restic and two physical disks"]
fn independent_volumes_restart_offline_recovery_and_ledger() -> Result<()> {
    let executable = env::var_os("MTIDY_TEST_RESTIC").context("MTIDY_TEST_RESTIC")?;
    let second = env::var_os("MTIDY_SECOND_DISK_TEST").context("MTIDY_SECOND_DISK_TEST")?;
    let password = id();
    let tool = Restic::new(Path::new(&executable), RESTIC_VERSION, password.clone())?;
    let input = tempdir()?;
    let root = tempdir()?;
    let media = tempdir()?;
    let source = dunce::canonicalize(input.path())?;
    let own = tempdir()?;
    let disk = tempfile::tempdir_in(&second)?;
    let repo = disk.path().join("backup");
    let offline = disk.path().join("offline");
    fs::create_dir(&repo)?;
    let mut c = Catalog::create(root.path(), media.path())?;
    for file in [
        "sample.jpg",
        "pair.jpg",
        "pair.mov",
        "photo.dng",
        "photo.dng.xmp",
    ] {
        fs::write(
            source.join(file),
            if file.ends_with(".xmp") { "" } else { file },
        )?;
    }
    let batch = c
        .inventory_source("scan", &source, &Default::default())?
        .batch_id;
    c.start_import("import", &batch, &source)?;
    c.assemble(&batch)?;
    let photo = c
        .page(&Query::default())?
        .items
        .into_iter()
        .find(|a| a.members[0].name == "sample.jpg")
        .unwrap();
    let decide = |c: &mut Catalog, action: &str| -> Result<()> {
        let a = c.asset(&photo.asset_id)?;
        let result = c.apply_decision(
            &id(),
            &[Change {
                asset_id: a.asset_id,
                asset_rev: a.asset_rev,
                decision_rev: a.decision_rev,
                action: action.into(),
                rating: None,
            }],
        )?;
        assert!(result.results[0].applied);
        Ok(())
    };
    decide(&mut c, "select")?;
    let destination = Destination::Disk(repo.clone());
    let dst = c.bind_protection(&tool, destination.clone(), settings(), true)?;
    eprintln!(
        "independent={} files={}",
        dst.independent, dst.pending_files
    );
    assert!(dst.independent);
    assert_eq!(dst.pending_files, 5);
    let key = &dst.target_id;
    let wrong = Restic::new(Path::new(&executable), RESTIC_VERSION, id())?;
    assert!(c.rebind_protection(&wrong, key, id()).is_err());
    assert_eq!(
        c.protection_status()?[0].settings.key_ref,
        dst.settings.key_ref
    );
    let same_disk = c.bind_protection(
        &tool,
        Destination::Disk(own.path().into()),
        settings(),
        true,
    )?;
    assert!(!same_disk.independent);
    let job = c.begin_protection(key, false)?.unwrap();
    assert!(c.begin_protection(key, true).is_err());
    decide(&mut c, "reject")?;
    let event = job.execute(&tool);
    let first = c.finish_protection(event)?;
    eprintln!("first phase={} failure={:?}", first.state, first.failure);
    assert_eq!(first.state, "verified");
    assert_eq!(first.pending_files, 0);
    assert_eq!(first.pending_decisions, 1);
    assert_eq!(c.protection_status()?[1].pending_files, 5);
    assert!(c.protection_missing(key, 0, 10)?.is_empty());
    let card = first.latest.unwrap();
    eprintln!("first {} {}", card.generation_id, card.snapshot_id);
    let offline_index = tempdir()?;
    let stamp = tool.export_index(&destination, &card, offline_index.path())?;
    assert!(Restic::read_card(offline_index.path(), "bad").is_err());
    assert!(
        c.record_protection_index(key, &id(), offline_index.path(), &stamp)
            .is_err()
    );
    assert!(c.protection_status()?[0].history[0].detached_at.is_none());
    for _ in 0..2 {
        c.record_protection_index(key, &card.generation_id, offline_index.path(), &stamp)?;
    }
    assert!(c.protection_status()?[0].history[0].detached_at.is_some());
    assert_eq!(card, tool.verify_index(offline_index.path(), &stamp)?);
    assert!(c.begin_protection(key, false)?.is_none());
    fs::rename(&repo, &offline)?;
    let gap = c.run_protection(&tool, key, true)?;
    assert_eq!(gap.failure.as_deref(), Some("unavailable"));
    assert!(gap.next_due > gap.last_attempt.unwrap());
    assert_eq!(gap.pending_decisions, 1);
    assert_eq!(gap.last_verified, first.last_verified);
    fs::rename(&offline, &repo)?;
    let second = c.run_protection(&tool, key, true)?;
    assert_eq!(second.pending_decisions, 0);
    let newer = second.latest.unwrap();
    eprintln!("second {} {}", newer.generation_id, newer.snapshot_id);
    assert_ne!(newer.snapshot_id, card.snapshot_id);
    let cancelled = c.begin_protection(key, true)?.unwrap();
    drop(c);
    let mut c = Catalog::open(root.path(), media.path())?;
    assert_eq!(
        c.protection_status()?[0].failure.as_deref(),
        Some("interrupted")
    );
    drop(cancelled);
    let rotated = c.rebind_protection(&tool, key, id())?;
    assert_ne!(rotated.settings.key_ref, dst.settings.key_ref);
    assert_eq!(rotated.repo_id, dst.repo_id);
    let stopped = c.configure_protection(
        key,
        Settings {
            interval_hours: 0,
            ..rotated.settings
        },
    )?;
    assert_eq!(stopped.settings.interval_hours, 0);
    assert!(c.begin_protection(key, false)?.is_none());
    let verified = c.verify_protection(&tool, key, &card.generation_id)?;
    assert_eq!(verified.latest.unwrap(), newer);
    // An unchanged path, length and timestamp never permit reuse of wrong bytes.
    let file = c.file_path(&photo.members[0].file_id)?;
    let mtime = filetime::FileTime::from_last_modification_time(&file.metadata()?);
    let before = fs::read(&file)?;
    fs::write(&file, vec![0x42; before.len()])?;
    filetime::set_file_mtime(&file, mtime)?;
    let altered = c.run_protection(&tool, key, true)?;
    assert_eq!(altered.failure.as_deref(), Some("seal"));
    assert_eq!(altered.latest.unwrap(), newer);
    assert!(altered.history[0].snapshot_id.is_none());
    fs::write(&file, before)?;
    filetime::set_file_mtime(&file, mtime)?;
    // A positively missing index snapshot is specific to its own generation.
    fs::rename(
        repo.join("snapshots").join(&card.index_id),
        disk.path().join("missing"),
    )?;
    let missing = c.verify_protection(&tool, key, &card.generation_id)?;
    assert_eq!(missing.failure.as_deref(), Some("index"));
    assert_eq!(missing.latest, Some(newer.clone()));
    assert_eq!(
        missing
            .history
            .iter()
            .find(|h| h.generation_id == card.generation_id)
            .unwrap()
            .phase,
        "degraded"
    );
    drop(c);
    drop(root);
    drop(media);
    drop(input);
    for (entry, action) in [(&card, "select"), (&newer, "reject")] {
        let out = tempdir()?;
        let other = tempdir()?;
        let orig = tempdir()?;
        let start = std::time::Instant::now();
        let recovered = if entry == &card {
            assert!(tool.extract(&destination, entry, out.path()).is_err());
            tool.extract_with_index(&destination, offline_index.path(), &stamp, out.path())?
        } else {
            tool.extract(&destination, entry, out.path())?
        };
        let db = Catalog::restore(
            &recovered.path,
            &recovered.digest,
            other.path(),
            orig.path(),
            false,
        )?;
        assert!(db.protection_status()?.is_empty());
        assert_eq!(db.asset(&photo.asset_id)?.decision, action);
        assert_ne!(db.epoch(), card.instance_epoch);
        assert_eq!(db.stats()?.files, 5);
        eprintln!(
            "{} generation={} snapshot={} boot={} index={} elapsed_ms={}",
            action,
            entry.generation_id,
            entry.snapshot_id,
            entry.digest,
            entry.index_id,
            start.elapsed().as_millis()
        );
    }
    Ok(())
}
