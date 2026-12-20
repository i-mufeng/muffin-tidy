//! Exercise v4 at the public and actual CLI boundaries with synthetic data.
mod common;
use anyhow::Result;
use common::tempdir;
use rusqlite::{Connection, OpenFlags};
use std::{fs, path::Path, process::Command};
use tidy_catalog::{Catalog, UpgradePlan};

type DirectoryState =
    std::collections::BTreeMap<std::ffi::OsString, (Vec<u8>, std::time::SystemTime)>;

fn directory_state(root: &Path) -> Result<DirectoryState> {
    let mut files = std::collections::BTreeMap::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        files.insert(
            entry.file_name(),
            (fs::read(entry.path())?, entry.metadata()?.modified()?),
        );
    }
    Ok(files)
}

fn check_unchanged_probe(root: &Path, media: &Path) -> Result<Option<UpgradePlan>> {
    let before = directory_state(root).unwrap();
    let plan = Catalog::probe_upgrade(root, media);
    let after = directory_state(root).unwrap();
    assert_eq!(
        before.keys().collect::<Vec<_>>(),
        after.keys().collect::<Vec<_>>()
    );
    for (name, old) in before {
        assert!(after[&name] == old, "probe modified {name:?}");
    }
    plan
}

fn sql(root: &Path) -> Result<Connection> {
    Ok(Connection::open_with_flags(
        root.join("catalog.sqlite"),
        OpenFlags::SQLITE_OPEN_READ_WRITE,
    )?)
}

fn v3(root: &Path, media: &Path) -> Result<()> {
    drop(Catalog::create(root, media)?);
    let db = sql(root)?;
    // Back out only the additive v4 migration in a throwaway fixture.
    db.execute_batch(
        "DROP TABLE ai_model_runs; DROP TABLE ai_requests; DROP TABLE ai_plans;
         DROP TABLE ai_charges; DROP TABLE ai_history; DROP TABLE ai_exclusions;
         DROP TABLE ai_event_links; DROP TABLE ai_exposures; DROP TABLE ai_choices; DROP TABLE ai_gold;
         DROP TABLE ai_trial_members; DROP TABLE ai_trials;
         DROP TABLE ai_clear_history; DROP TABLE ai_policy;
         INSERT INTO analysis_models VALUES ('old','old','old',0,'saved',1);
         PRAGMA user_version=3;",
    )?;
    Ok(())
}

#[test]
fn damaged_primary_never_removes_or_updates_a_sidecar() -> Result<()> {
    let root = tempdir()?;
    let media = tempdir()?;
    v3(root.path(), media.path())?;
    let main = root.path().join("catalog.sqlite");
    let original = fs::read(&main)?;
    fs::write(root.path().join("catalog.sqlite-wal"), [23; 96])?;
    fs::write(root.path().join("catalog.sqlite-shm"), [11; 97])?;
    for len in [0, 12, 511] {
        fs::write(&main, &original[..len])?;
        assert!(check_unchanged_probe(root.path(), media.path()).is_err());
    }
    fs::write(root.path().join("catalog.sqlite-journal"), [7; 800])?;
    fs::write(&main, [])?;
    assert!(check_unchanged_probe(root.path(), media.path()).is_err());
    fs::write(&main, [32; 4096])?;
    assert!(check_unchanged_probe(root.path(), media.path()).is_err());
    Ok(())
}

#[test]
fn probes_do_not_clean_empty_or_uncommitted_logs() -> Result<()> {
    let root = tempdir()?;
    let media = tempdir()?;
    v3(root.path(), media.path())?;
    let journal = root.path().join("catalog.sqlite-journal");
    fs::write(&journal, [])?;
    assert!(check_unchanged_probe(root.path(), media.path())?.is_some());
    fs::write(&journal, [7; 800])?;
    assert!(check_unchanged_probe(root.path(), media.path()).is_err());
    fs::remove_file(&journal)?;
    let wal = root.path().join("catalog.sqlite-wal");
    let main = root.path().join("catalog.sqlite");
    let db = sql(root.path())?;
    db.execute("UPDATE library SET change_seq=14", [])?;
    let original = fs::read(&main)?;
    let pending = fs::read(&wal)?;
    drop(db);
    fs::write(&main, &original)?;
    // Empty log, incomplete or invalid header, header only, incomplete first frame.
    for bytes in [
        &pending[..0],
        &pending[..13],
        &[0; 1024],
        &pending[..32],
        &pending[..64],
    ] {
        fs::write(&wal, bytes)?;
        let plan = check_unchanged_probe(root.path(), media.path())?.unwrap();
        assert_eq!(plan.change_seq, 0);
    }
    Ok(())
}

#[test]
fn uncheckpointed_upgrade_uses_the_latest_wal_and_preserves_source_on_probe() -> Result<()> {
    let root = tempdir()?;
    let media = tempdir()?;
    v3(root.path(), media.path())?;
    let base = root.path().join("catalog.sqlite");
    let wal = root.path().join("catalog.sqlite-wal");
    let shm = root.path().join("catalog.sqlite-shm");
    let db = sql(root.path())?;
    db.execute("UPDATE library SET change_seq=13", [])?;
    let original = fs::read(&base)?;
    let pending = fs::read(&wal)?;
    drop(db);
    // Simulate an interruption after commit but before writeback or SHM rebuild.
    fs::write(&base, &original)?;
    fs::write(&wal, &pending)?;
    assert!(!shm.exists());
    let plan = check_unchanged_probe(root.path(), media.path())?.unwrap();
    assert_eq!(plan.change_seq, 13);
    assert_eq!(fs::read(&base)?, original);
    assert_eq!(fs::read(&wal)?, pending);
    assert!(!shm.exists());
    let cat = Catalog::open_upgrading(root.path(), media.path(), &plan.digest)?;
    assert_eq!(cat.change_seq()?, 13);
    Ok(())
}

#[test]
fn only_fresh_explicit_cli_confirmation_can_upgrade() -> Result<()> {
    let tmp = tempdir()?;
    let root = tmp.path().join("相册 #%25");
    fs::create_dir(&root)?;
    let media = tempdir()?;
    v3(&root, media.path())?;
    let command = |name: &str| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_mtidy-library"));
        c.arg(name).arg(&root).arg(media.path());
        c
    };
    let before = fs::read(root.join("catalog.sqlite"))?;
    let n = fs::read_dir(&root)?.count();
    let probe = command("probe-upgrade").output()?;
    assert!(probe.status.success(), "{probe:?}");
    let plan: UpgradePlan = serde_json::from_slice(&probe.stdout)?;
    assert_eq!(
        (plan.from_version, plan.to_version, plan.change_seq),
        (3, 4, 0)
    );
    assert_eq!(
        Catalog::probe_upgrade(&root, media.path())?,
        Some(plan.clone())
    );
    assert!(!command("stats").output()?.status.success());
    assert!(!command("upgrade").arg("bad").output()?.status.success());
    assert_eq!(before, fs::read(root.join("catalog.sqlite"))?);
    assert_eq!(n, fs::read_dir(&root)?.count());
    // A stale digest must not make a writable connection or leave recovery files.
    sql(&root)?.execute("UPDATE library SET change_seq=1", [])?;
    assert!(Catalog::open_upgrading(&root, media.path(), &plan.digest).is_err());
    assert_eq!(n, fs::read_dir(&root)?.count());
    let next = Catalog::probe_upgrade(&root, media.path())?.unwrap();
    let result = command("upgrade").arg(&next.digest).output()?;
    assert!(result.status.success(), "{result:?}");
    assert!(Catalog::probe_upgrade(&root, media.path())?.is_none());
    assert!(Catalog::open_upgrading(&root, media.path(), &next.digest).is_err());
    let copies: Vec<_> = fs::read_dir(&root)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.to_string_lossy().ends_with("-before.sqlite"))
        .collect();
    assert_eq!(copies.len(), 1);
    let copy = Connection::open_with_flags(&copies[0], OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    assert_eq!(
        copy.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))?,
        3
    );
    assert!(
        copy.prepare("SELECT 1 FROM analysis_models WHERE active=1")?
            .exists([])?
    );
    let db = sql(&root)?;
    assert_eq!(
        db.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))?,
        4
    );
    assert!(
        db.prepare(
            "SELECT 1 FROM analysis_models WHERE active=0 AND trained_seq=-1 AND payload='saved'"
        )?
        .exists([])?
    );
    assert!(
        db.prepare("SELECT 1 FROM ai_policy WHERE paused_reason='legacy_requires_evaluation'")?
            .exists([])?
    );
    Ok(())
}

fn history(db: &Connection) -> Result<()> {
    db.execute_batch(
        "UPDATE ai_clear_history SET clear_generation=7,exposure_seq=23,charge_seq=4;
         UPDATE ai_policy SET cloud_enabled=1,account_binding='binding',budget_micros=100;
         INSERT INTO ai_plans VALUES ('p','epoch','digest','session',0,'sending',0,123,NULL,NULL);
         INSERT INTO ai_requests VALUES ('r','p',0,'i',0,'send','sending',NULL);
         INSERT INTO ai_charges VALUES
           ('a','p',0,'i','2026-12-20',10,NULL,'v1',NULL,NULL,1,'dispatching'),
           ('b','p',1,'j','2026-12-20',10,NULL,'v1',NULL,NULL,2,'reserved'),
           ('c','p',2,'k','2026-12-20',10,5,'v1',11,12,3,'settled'),
           ('d','p',3,'l','2026-12-20',10,NULL,'v1',NULL,NULL,4,'unknown');
         INSERT INTO ai_model_runs VALUES ('candidate','rev','data','report',1,NULL);
         INSERT INTO ai_history VALUES ('r','v1','{}');
         INSERT INTO assets VALUES ('a',1,'complete','','{}',0);
         INSERT INTO asset_versions VALUES ('a',1,'sig','{}','complete',0);
         INSERT INTO decisions(asset_id,asset_rev,change_seq) VALUES ('a',1,0);
         INSERT INTO ai_exclusions VALUES ('hash','a',1);
         INSERT INTO ai_event_links VALUES ('a','historical-group');
         INSERT INTO ai_exposures VALUES ('a',1,0,23,'recommendation');",
    )?;
    Ok(())
}

fn assert_ledger(db: &Connection) -> Result<()> {
    assert!(db.prepare("SELECT 1 FROM ai_clear_history WHERE clear_generation=7 AND exposure_seq=23 AND charge_seq=6")?.exists([])?);
    for query in [
        "SELECT 1 FROM ai_charges WHERE attempt_id='a' AND state='unknown' AND charge_seq=5",
        "SELECT 1 FROM ai_charges WHERE attempt_id='b' AND state='released' AND charge_seq=6",
        "SELECT 1 FROM ai_charges WHERE attempt_id='c' AND state='settled' AND settled_micros=5 AND charge_seq=3",
        "SELECT 1 FROM ai_charges WHERE attempt_id='d' AND state='unknown' AND charge_seq=4",
        "SELECT 1 FROM ai_history WHERE report_id='r'",
        "SELECT 1 FROM ai_exclusions WHERE content_digest='hash'",
        "SELECT 1 FROM ai_event_links WHERE asset_id='a' AND group_id='historical-group'",
        "SELECT 1 FROM ai_exposures WHERE asset_id='a' AND exposure_seq=23",
    ] {
        assert!(db.prepare(query)?.exists([])?, "{query}");
    }
    assert!(
        !db.prepare("SELECT 1 FROM ai_plans UNION SELECT 1 FROM ai_requests")?
            .exists([])?
    );
    Ok(())
}

#[test]
fn both_restores_keep_evidence_reconcile_charges_and_drop_authority() -> Result<()> {
    let root = tempdir()?;
    let media = tempdir()?;
    let target = tempdir()?;
    let mut cat = Catalog::create(root.path(), media.path())?;
    assert!(!cat.stats()?.pending_changes);
    history(&sql(root.path())?)?;
    assert!(cat.stats()?.pending_changes);
    let snap = cat.snapshot("cut", target.path())?;
    assert_eq!(
        (snap.through_seq, snap.exposure_seq, snap.charge_seq),
        (0, 23, 4)
    );
    assert!(!cat.stats()?.pending_changes);
    let text = fs::read_to_string(target.path().join("library.jsonl"))?;
    for private in [
        "ai_requests",
        "ai_plans",
        "ai_policy",
        "ai_model_runs",
        "binding",
        "session",
    ] {
        assert!(!text.contains(private));
    }
    let epoch = cat.epoch().to_owned();
    for json_only in [false, true] {
        if json_only {
            fs::write(target.path().join("catalog.sqlite"), b"broken")?;
            assert!(Catalog::verify_snapshot(target.path(), &snap.digest).is_err());
        }
        let a = tempdir()?;
        let b = tempdir()?;
        let restored =
            Catalog::restore(target.path(), &snap.digest, a.path(), b.path(), json_only)?;
        assert_ne!(restored.epoch(), epoch);
        assert_eq!(restored.change_seq()?, 0);
        assert_eq!(restored.stats()?.charge_seq, 6);
        assert!(restored.stats()?.pending_changes);
        let db = sql(a.path())?;
        assert_ledger(&db)?;
        assert!(db.prepare("SELECT 1 FROM ai_policy WHERE cloud_enabled=0 AND budget_micros=0 AND account_binding IS NULL AND paused_reason='restored_requires_reconciliation'")?.exists([])?);
        assert!(!db.prepare("SELECT 1 FROM ai_model_runs")?.exists([])?);
        drop(restored);
        let again = Catalog::open(a.path(), b.path())?;
        assert_eq!(again.stats()?.charge_seq, 6);
        assert_ledger(&db)?;
    }
    drop(cat);
    let original = Catalog::open(root.path(), media.path())?;
    assert!(original.stats()?.pending_changes);
    assert_ledger(&sql(root.path())?)?;
    Ok(())
}

#[test]
fn request_modes_intents_and_watermarks_fail_closed() -> Result<()> {
    let root = tempdir()?;
    let media = tempdir()?;
    let mut cat = Catalog::create(root.path(), media.path())?;
    let db = sql(root.path())?;
    history(&db)?;
    db.execute(
        "INSERT INTO ai_requests VALUES('cached','p',2,'other',0,'cache_only','ready',NULL)",
        [],
    )?;
    for sql in [
        "UPDATE ai_requests SET mode='send' WHERE request_id='cached'",
        "UPDATE ai_requests SET state='reserved' WHERE request_id='cached'",
        "INSERT INTO ai_requests VALUES('conflict','p',1,'i',0,'send','reserved',NULL)",
        "INSERT INTO ai_charges VALUES('e','q',0,'l','2026-12-21',10,NULL,'v1',NULL,NULL,5,'reserved')",
        "INSERT INTO ai_charges VALUES('e','p',0,'m','2026-12-21',10,NULL,'v1',NULL,NULL,5,'reserved')",
    ] {
        assert!(db.execute(sql, []).is_err(), "{sql}");
    }
    db.execute("UPDATE ai_clear_history SET charge_seq=1", [])?;
    let backup = tempdir()?;
    assert!(cat.snapshot("invalid", backup.path()).is_err());
    drop(cat);
    assert!(Catalog::open(root.path(), media.path()).is_err());
    Ok(())
}
