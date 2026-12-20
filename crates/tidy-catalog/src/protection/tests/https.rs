//! Throwaway loopback service only. No production credential provider, system
//! certificate changes, or external address can be selected by this test.
use super::*;
use crate::decisions::{Change, Query};
use std::{env, time::Instant};

fn settings() -> Settings {
    Settings {
        key_ref: id(),
        interval_hours: 12,
        upload_kib: 4096,
        download_kib: 4096,
    }
}

#[test]
#[ignore = "requires a disposable TLS rest-server and a pinned restic binary"]
fn authenticated_loopback_roundtrip() -> Result<()> {
    let exe = env::var("MTIDY_TEST_RESTIC")?;
    let port: u16 = env::var("MTIDY_QA_PORT")?.parse()?;
    let ca = PathBuf::from(env::var("MTIDY_QA_CA")?);
    let auth = env::var("MTIDY_QA_AUTH")?;
    let dest = Destination::Rest(format!("https://127.0.0.1:{port}/{}", id()));
    let master = id();
    let tool = |pass: &str, token: &str, trust: bool| -> Result<Restic> {
        let mut t = Restic::new(Path::new(&exe), RESTIC_VERSION, pass.into())?
            .with_rest_credentials("qa".into(), token.into())?;
        t.test_ca = trust.then(|| ca.clone());
        Ok(t)
    };
    let remote = tool(&master, &auth, true)?;
    let untrusted = tool(&master, &auth, false)?;
    let source = tempdir()?;
    let root = tempdir()?;
    let original = tempdir()?;
    let folder = dunce::canonicalize(source.path())?;
    for name in [
        "sample.jpg",
        "live.jpg",
        "live.mov",
        "color.dng",
        "color.dng.xmp",
    ] {
        fs::write(folder.join(name), name)?;
    }
    let mut c = Catalog::create(root.path(), original.path())?;
    let batch = c.inventory_source("inventory", &folder, &Default::default())?;
    c.start_import("import", &batch.batch_id, &folder)?;
    c.assemble(&batch.batch_id)?;
    let sample = c
        .page(&Query::default())?
        .items
        .into_iter()
        .find(|a| a.members[0].name == "sample.jpg")
        .unwrap();
    let decide = |c: &mut Catalog, action: &str| -> Result<()> {
        let a = c.asset(&sample.asset_id)?;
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
    assert!(
        c.bind_protection(&untrusted, dest.clone(), settings(), true)
            .is_err()
    );
    let target = c.bind_protection(&remote, dest.clone(), settings(), true)?;
    let key = &target.target_id;
    let wrong = tool(&master, &id(), true)?;
    assert!(c.rebind_protection(&wrong, key, id()).is_err());
    let first = c.run_protection(&remote, key, false)?;
    assert_eq!(first.state, "verified", "{:?}", first.failure);
    assert_eq!((first.pending_files, first.pending_decisions), (0, 0));
    let card1 = first.latest.unwrap();
    let idx1 = tempdir()?;
    let digest1 = remote.export_index(&dest, &card1, idx1.path())?;
    c.record_protection_index(key, &card1.generation_id, idx1.path(), &digest1)?;

    decide(&mut c, "reject")?;
    let unavailable = c.run_protection(&untrusted, key, true)?;
    assert_eq!(unavailable.state, "offline");
    assert_eq!(
        (unavailable.pending_files, unavailable.pending_decisions),
        (0, 1)
    );
    assert!(c.begin_protection(key, false)?.is_none());
    let local = tempdir()?;
    let disk_tool = Restic::new(Path::new(&exe), RESTIC_VERSION, id())?;
    let disk = c.bind_protection(
        &disk_tool,
        Destination::Disk(local.path().into()),
        settings(),
        true,
    )?;
    let local_result = c.run_protection(&disk_tool, &disk.target_id, false)?;
    assert_eq!(local_result.state, "verified");
    assert!(!local_result.independent);
    assert_eq!(local_result.pending_files, 5);
    assert_eq!(c.protection_status()?[0].pending_decisions, 1);
    drop(c);
    let mut c = Catalog::open(root.path(), original.path())?;
    // Simulate the retry deadline elapsing; the next due run must not be forced.
    c.conn.execute(
        "UPDATE protection_targets SET next_due=0 WHERE target_id=?",
        [key],
    )?;
    let second = c.run_protection(&remote, key, false)?;
    assert_eq!(second.state, "verified");
    assert_eq!((second.pending_files, second.pending_decisions), (0, 0));
    let card2 = second.latest.unwrap();
    assert_eq!(card1.repo_id, card2.repo_id);
    assert_ne!(card1.snapshot_id, card2.snapshot_id);
    let idx2 = tempdir()?;
    let digest2 = remote.export_index(&dest, &card2, idx2.path())?;
    c.record_protection_index(key, &card2.generation_id, idx2.path(), &digest2)?;
    assert_eq!(
        c.protection_status()?[0]
            .history
            .iter()
            .filter(|g| g.detached_at.is_some())
            .count(),
        2
    );
    drop(c);
    drop(source);
    drop(root);
    drop(original);
    drop(local);
    let wrong = tool(&id(), &auth, true)?;
    assert!(wrong.verify_index(idx1.path(), &digest1).is_err());
    assert!(remote.verify_index(idx1.path(), &digest2).is_err());
    for (card, index, digest, expected) in [
        (card1, idx1, digest1, "select"),
        (card2, idx2, digest2, "reject"),
    ] {
        let out = tempdir()?;
        let new_root = tempdir()?;
        let new_media = tempdir()?;
        let start = Instant::now();
        let snap = remote.extract_with_index(&dest, index.path(), &digest, out.path())?;
        let restored = Catalog::restore(
            &snap.path,
            &snap.digest,
            new_root.path(),
            new_media.path(),
            expected == "reject",
        )?;
        assert_eq!(restored.asset(&sample.asset_id)?.decision, expected);
        assert_eq!(restored.stats()?.files, 5);
        assert!(restored.protection_status()?.is_empty());
        assert_ne!(restored.epoch(), card.instance_epoch);
        eprintln!(
            "{} generation={} snapshot={} boot={} index={} elapsed_ms={}",
            expected,
            card.generation_id,
            card.snapshot_id,
            card.digest,
            card.index_id,
            start.elapsed().as_millis()
        );
    }
    Ok(())
}
