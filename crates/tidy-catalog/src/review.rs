//! Durable evidence and the non-portable, per-session review controls.
use super::*;

mod api;
mod ledger;
mod members;
mod runner;
mod schema;
mod views;
pub use api::*;
pub use ledger::estimate;
pub mod evaluation;

pub(super) fn install(db: &Connection) -> Result<()> {
    db.execute_batch(schema::SCHEMA)?;
    db.execute_batch(schema::LOCAL)?;
    db.execute_batch(analysis::trials::SCHEMA)?;
    db.execute_batch("CREATE INDEX ai_exposure_watermark ON ai_exposures(exposure_seq);")?;
    Ok(())
}

pub(super) fn initialize_history(db: &Connection, legacy: bool) -> Result<()> {
    db.execute("INSERT INTO ai_clear_history(singleton) VALUES(1)", [])?;
    if legacy {
        analysis::trials::mark_history(db)?;
        db.execute_batch(
            "UPDATE analysis_models SET active=0, trained_seq=-1;
             UPDATE ai_policy SET paused_reason='legacy_requires_evaluation';",
        )?;
    }
    Ok(())
}

pub(super) fn watermarks(db: &Connection) -> Result<(i64, i64)> {
    Ok(db.query_row(
        "SELECT exposure_seq,charge_seq FROM ai_clear_history WHERE singleton=1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?)
}

pub(super) fn validate(db: &Connection) -> Result<()> {
    // Clearing data can leave gaps, but a restored counter may never lag its ledger.
    let (exposures, charges) = watermarks(db)?;
    let maxima: (i64, i64) = db.query_row(
        "SELECT coalesce((SELECT max(exposure_seq) FROM ai_exposures),0),
                coalesce((SELECT max(charge_seq) FROM ai_charges),0)",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    ensure!(
        exposures >= maxima.0 && charges >= maxima.1,
        "曝光或费用水位落后于账本"
    );
    Ok(())
}

/// Called under the single-writer lock after reopening or restoring a catalog.
/// No send grant survives closing. A dispatch may already have reached the provider.
pub(super) fn revoke_session(db: &Connection) -> Result<()> {
    db.execute_batch(schema::LOCAL)?;
    db.execute(
        "UPDATE ai_policy SET review_generation=review_generation+1",
        [],
    )?;
    // An interrupted delivery is as uncertain as a response without usage.
    // Pause only on this transition. A later, explicit re-enable must survive
    // a clean restart even when old unknown charges remain in the ledger.
    db.execute(
        "UPDATE ai_policy SET cloud_enabled=0,paused_reason='unknown'
         WHERE EXISTS(SELECT 1 FROM ai_charges WHERE state='dispatching')",
        [],
    )?;
    let mut list = db.prepare(
        "SELECT attempt_id FROM ai_charges WHERE state IN ('reserved','dispatching') ORDER BY charge_seq"
    )?;
    let attempts = list
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for attempt in attempts {
        let seq: i64 = db.query_row(
            "UPDATE ai_clear_history SET charge_seq=charge_seq+1 WHERE singleton=1 RETURNING charge_seq",
            [], |r| r.get(0),
        )?;
        db.execute(
            "UPDATE ai_charges SET charge_seq=?,state=CASE state WHEN 'reserved' THEN 'released' ELSE 'unknown' END WHERE attempt_id=?",
            params![seq,attempt],
        )?;
    }
    db.execute_batch(
        "DELETE FROM ai_requests;
         DELETE FROM ai_plans;",
    )?;
    Ok(())
}

pub(super) fn reset_after_restore(db: &Connection, version: i64) -> Result<()> {
    if version < 4 {
        initialize_history(db, true)?;
    } else {
        // A snapshot has no knowledge of suggestions shown on the original
        // machine after the cutoff. Keep sealed evidence, never grant a fresh
        // evaluation or allow finishing a partially labelled trial on rollback.
        analysis::trials::mark_history(db)?;
        db.execute(
            "UPDATE ai_trials SET state='invalid' WHERE state='open' OR (state='sealed' AND split='test')",
            [],
        )?;
    }
    revoke_session(db)?;
    db.execute_batch(
        "DELETE FROM review_pilot;
         DELETE FROM review_view_scope;
         DELETE FROM review_acceptance;
         UPDATE ai_policy SET cloud_enabled=0,account_binding=NULL,budget_micros=0,
            paused_reason='restored_requires_reconciliation';",
    )?;
    validate(db)
}

/// A cache clear is not a session close. Reject the verdict but keep
/// dispatches addressable so a late, reliable usage can still settle.
pub(crate) fn clear_analysis(db: &Connection) -> Result<()> {
    ledger::invalidate(db, chrono::Utc::now().timestamp(), true)
}
