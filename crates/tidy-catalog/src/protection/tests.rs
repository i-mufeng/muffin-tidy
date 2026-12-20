mod https;
use super::*;
use std::fs;
use tempfile::tempdir;

fn insert(c: &Catalog, key: &str) -> Result<()> {
    let dest = serde_json::to_string(&Destination::Rest(format!(
        "https://{key}.example.invalid/library"
    )))?;
    let settings = serde_json::to_string(&Settings {
        interval_hours: 24,
        key_ref: id(),
        ..Default::default()
    })?;
    c.conn.execute("INSERT INTO protection_targets(target_id,instance_epoch,repo_id,destination,stamp,settings,tool_version,next_due,state)
        VALUES(?,?,?,?, '',?,?,0,'ready')",params![key,c.epoch,crate::digest(key.as_bytes()),dest,settings,RESTIC_VERSION])?;
    Ok(())
}

fn outcome(job: &ProtectionJob) -> ProtectionReceipt {
    let card = RecoveryCard {
        schema_version: 2,
        library_id: job.library_id.clone(),
        instance_epoch: job.epoch.clone(),
        generation_id: job.generation_id.clone(),
        through_seq: job.seq,
        exposure_seq: Some(job.watermarks.0),
        charge_seq: Some(job.watermarks.1),
        files: 1,
        repo_id: job.target.repo_id.clone(),
        snapshot_id: crate::digest(job.token.as_bytes()),
        index_id: crate::digest(b"index"),
        digest: crate::digest(b"boot"),
        index_digest: crate::digest(b"manifest"),
        key_ref: job.target.settings.key_ref.clone(),
        tool_version: RESTIC_VERSION.into(),
    };
    ProtectionReceipt {
        token: job.token.clone(),
        target_id: job.target.target_id.clone(),
        epoch: job.epoch.clone(),
        generation_id: job.generation_id.clone(),
        checked_at: now(),
        elapsed_ms: 20,
        phase: "verified",
        snapshot_id: Some(card.snapshot_id.clone()),
        card: Some(card),
        failure: None,
        shared_fault: PackRisk::None,
        verification: job.verify.is_some(),
    }
}

#[test]
fn both_review_ledgers_schedule_new_cuts_and_bind_the_recovery_index() -> Result<()> {
    let root = tempdir()?;
    let media = tempdir()?;
    let mut c = Catalog::create(root.path(), media.path())?;
    insert(&c, "one")?;
    for step in ["exposure_seq", "charge_seq"] {
        let job = c.begin_protection("one", true)?.unwrap();
        let mut receipt = outcome(&job);
        let card = receipt.card.as_mut().unwrap();
        card.files = 0;
        let scratch = tempdir()?;
        // Match the canonical path supplied by a real mounted backup cut.
        // The runner's temp root may use a short name or a symlink.
        card.write_index(&dunce::canonicalize(scratch.path())?)?;
        card.validate()?;
        let mut changed = card.clone();
        changed.charge_seq = Some(55);
        assert!(changed.validate().is_err());
        let mut legacy = card.clone();
        legacy.schema_version = 1;
        legacy.charge_seq = None;
        legacy.exposure_seq = None;
        let legacy_scratch = tempdir()?;
        legacy.write_index(&dunce::canonicalize(legacy_scratch.path())?)?;
        legacy.validate()?;
        assert!(!serde_json::to_string(&legacy)?.contains("charge_seq"));
        let covered = c.finish_protection(receipt)?;
        assert!(!covered.pending_changes);
        assert!(!due(&covered, covered.next_due));
        c.conn
            .execute(&format!("UPDATE ai_clear_history SET {step}={step}+1"), [])?;
        let changed = c.protection_target("one")?;
        assert_eq!(c.change_seq()?, 0);
        assert!(changed.pending_changes);
        assert!(due(&changed, changed.next_due));
    }
    Ok(())
}

#[test]
fn delayed_receipt_cannot_replace_a_reclaimed_job_and_offline_backs_off() -> Result<()> {
    let root = tempdir()?;
    let media = tempdir()?;
    let mut c = Catalog::create(root.path(), media.path())?;
    insert(&c, "one")?;
    let first = c.begin_protection("one", false)?.unwrap();
    let late = outcome(&first);
    drop(first);
    drop(c);
    let mut c = Catalog::open(root.path(), media.path())?;
    assert!(c.begin_protection("one", false)?.is_none());
    let current = c.begin_protection("one", true)?.unwrap();
    assert!(c.finish_protection(late).is_err());
    let mut failed = outcome(&current);
    failed.failure = Some("unavailable");
    failed.phase = "planned";
    failed.card = None;
    let state = c.finish_protection(failed)?;
    assert_eq!(state.state, "offline");
    assert_eq!(state.attempts, 2);
    assert!(state.latest.is_none());
    assert!(state.next_due >= state.last_attempt.unwrap() + 60);
    assert!(c.begin_protection("one", false)?.is_none());
    assert_eq!(retry_delay(999), 86400);
    let mut off = state.settings;
    off.interval_hours = 0;
    c.configure_protection("one", off)?;
    assert!(c.begin_protection("one", false)?.is_none());
    Ok(())
}

#[test]
fn a_shared_content_fault_invalidates_only_its_repository_and_all_intersecting_generations()
-> Result<()> {
    let root = tempdir()?;
    let media = tempdir()?;
    let src = tempdir()?;
    let source = dunce::canonicalize(src.path())?;
    fs::write(source.join("only.jpg"), b"one")?;
    let mut c = Catalog::create(root.path(), media.path())?;
    let batch = c.inventory_source("scan", &source, &Default::default())?;
    c.start_import("receive", &batch.batch_id, &source)?;
    insert(&c, "one")?;
    insert(&c, "two")?;
    for key in ["one", "two", "one"] {
        let job = c.begin_protection(key, true)?.unwrap();
        let status = c.finish_protection(outcome(&job))?;
        assert_eq!(status.pending_files, 0);
    }
    let first = c.protection_status()?.remove(0);
    let latest = first.latest.unwrap();
    let job = c.begin_verification("one", &latest.generation_id)?;
    let mut failed = outcome(&job);
    failed.failure = Some("readback");
    failed.shared_fault = PackRisk::Originals;
    let changed = c.finish_protection(failed)?;
    assert_eq!(changed.pending_files, 1);
    assert_eq!(changed.last_verified, first.last_verified);
    assert_eq!(changed.history.len(), 2);
    assert_eq!(changed.history[0].phase, "degraded");
    assert_eq!(changed.history[1].phase, "review");
    assert_eq!(c.protection_status()?[1].pending_files, 0);
    assert!(c.protection_missing("one", 0, 1)?[0].asset_ids.is_empty());
    assert!(c.protection_missing("one", 0, 0).is_err());
    Ok(())
}

#[test]
fn rest_backend_addresses_never_embed_authentication_or_commands() {
    for rejected in [
        "http://host/repo",
        "https://user:pass@host/repo",
        "https://host/path?secret",
        "https:///repo",
        "https://host/../other",
        "https://host/a%2fb",
        "https://host:65536/repo",
        "https://host//repo",
        "https://host/path#anchor",
        "https://host\\other",
        "https://host:0",
    ] {
        assert!(Destination::Rest(rejected.into()).location().is_err());
    }
    assert!(
        Destination::Rest("https://storage.example.invalid:4443/a-b/test_2".into())
            .location()
            .is_ok()
    );
}

#[test]
fn access_failure_backoff_respects_rotation_pause_and_active_job() -> Result<()> {
    let root = tempdir()?;
    let media = tempdir()?;
    let mut c = Catalog::create(root.path(), media.path())?;
    insert(&c, "one")?;
    let key = c.protection_status()?.remove(0).settings.key_ref;
    assert_eq!(
        c.mark_protection_unavailable("one", "previous", true)?
            .attempts,
        0
    );
    let first = c.mark_protection_unavailable("one", &key, false)?;
    assert_eq!(first.failure.as_deref(), Some("access"));
    assert_eq!(first.next_due, first.last_attempt.unwrap() + 60);
    assert!(first.history.is_empty());
    assert_eq!(
        c.mark_protection_unavailable("one", &key, false)?.attempts,
        1
    );
    c.configure_protection(
        "one",
        Settings {
            interval_hours: 0,
            ..first.settings
        },
    )?;
    assert_eq!(
        c.mark_protection_unavailable("one", &key, false)?.attempts,
        1
    );
    assert_eq!(
        c.mark_protection_unavailable("one", &key, true)?.attempts,
        2
    );
    let _job = c.begin_protection("one", true)?.unwrap();
    assert_eq!(
        c.mark_protection_unavailable("one", &key, true)?.state,
        "running"
    );
    Ok(())
}

#[test]
fn an_ambiguous_index_failure_rechecks_only_this_repository_even_without_originals() -> Result<()> {
    for (risk, phase) in [(PackRisk::None, "verified"), (PackRisk::Index, "review")] {
        let root = tempdir()?;
        let media = tempdir()?;
        let mut c = Catalog::create(root.path(), media.path())?;
        insert(&c, "one")?;
        insert(&c, "two")?;
        for key in ["one", "one", "two"] {
            let job = c.begin_protection(key, true)?.unwrap();
            let mut r = outcome(&job);
            r.card.as_mut().unwrap().files = 0;
            c.finish_protection(r)?;
        }
        let first = c.protection_status()?.remove(0);
        let job = c.begin_verification("one", &first.history[0].generation_id)?;
        let mut failed = outcome(&job);
        failed.failure = Some("index");
        failed.shared_fault = risk;
        let degraded = c.finish_protection(failed)?;
        assert_eq!(degraded.history[0].phase, "degraded");
        assert_eq!(degraded.history[1].phase, phase);
        assert_eq!(
            degraded.history[1].verified_at,
            first.history[1].verified_at
        );
        assert_eq!(degraded.latest.is_none(), phase == "review");
        assert_eq!(c.protection_status()?[1].state, "verified");
        assert_eq!(c.protection_status()?[1].history[0].phase, "verified");
        let verify = c.begin_verification("one", &degraded.history[1].generation_id)?;
        let mut restored = outcome(&verify);
        restored.card.as_mut().unwrap().files = 0;
        let good = c.finish_protection(restored)?;
        assert_eq!(good.history[1].phase, "verified");
        assert_eq!(good.history[0].phase, "degraded");
    }
    Ok(())
}

#[test]
fn no_capacity_defers_without_creating_a_cut_or_ledger_rows() -> Result<()> {
    let root = tempdir()?;
    let media = tempdir()?;
    let mut c = Catalog::create(root.path(), media.path())?;
    insert(&c, "one")?;
    c.conn.execute(
        "INSERT INTO files VALUES (?,?,?)",
        params![id(), crate::digest(b"huge"), i64::MAX],
    )?;
    assert!(c.begin_protection("one", false)?.is_none());
    let state = c.protection_status()?.remove(0);
    assert_eq!(state.failure.as_deref(), Some("space"));
    assert!(state.next_due > now());
    assert!(state.history.is_empty());
    assert!(
        !c.conn
            .prepare("SELECT 1 FROM protection_contents")?
            .exists([])?
    );
    assert_eq!(fs::read_dir(media.path().join(".staging"))?.count(), 0);
    assert!(c.begin_protection("one", false)?.is_none());
    assert_eq!(c.protection_status()?[0].attempts, 1);
    Ok(())
}

#[test]
fn unsuccessful_cuts_release_only_their_own_records_and_authenticated_scratch() -> Result<()> {
    let root = tempdir()?;
    let media = tempdir()?;
    let src = tempdir()?;
    let source = dunce::canonicalize(src.path())?;
    fs::write(source.join("one.jpg"), b"original")?;
    let mut c = Catalog::create(root.path(), media.path())?;
    let batch = c.inventory_source("scan", &source, &Default::default())?;
    c.start_import("receive", &batch.batch_id, &source)?;
    insert(&c, "one")?;
    insert(&c, "two")?;
    let count = |c: &Catalog| {
        c.conn
            .query_row("SELECT count(*) FROM protection_contents", [], |r| {
                r.get::<_, i64>(0)
            })
    };
    let initial = c.begin_protection("one", false)?.unwrap();
    assert!(c.begin_protection("two", true).is_err());
    c.finish_protection(outcome(&initial))?;
    drop(initial);
    assert_eq!(count(&c)?, 1);
    for _ in 0..3 {
        let cut = c.begin_protection("one", true)?.unwrap();
        assert_eq!(count(&c)?, 2);
        let mut failed = cut.receipt();
        failed.failure = Some("write");
        c.finish_protection(failed)?;
        assert_eq!(count(&c)?, 1);
    }
    let unrelated = media.path().join(".staging/protect-other");
    fs::create_dir(&unrelated)?;
    for changed in [false, true] {
        let mut cut = c.begin_protection("one", true)?.unwrap();
        let child = cut.cut.as_mut().unwrap().dir.take().unwrap().keep();
        let dir = cut.workspace.dir.take().unwrap().keep();
        if changed {
            fs::write(dir.join(".owner"), id())?;
        }
        drop(cut);
        drop(c);
        c = Catalog::open(root.path(), media.path())?;
        assert_eq!(count(&c)?, 1);
        assert_eq!(
            c.protection_status()?[0].failure.as_deref(),
            Some("interrupted")
        );
        assert_eq!(dir.exists(), changed);
        assert_eq!(child.join(DATABASE).exists(), changed);
        assert!(unrelated.is_dir());
        assert_eq!(c.stats()?.files, 1);
    }
    Ok(())
}
