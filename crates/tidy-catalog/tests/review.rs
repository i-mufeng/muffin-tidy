//! Stateful cloud review tests. No model binaries, credentials or transport.
mod common;
use anyhow::Result;
use common::tempdir;
use sha2::{Digest, Sha256};
use std::fs;
use tempfile::TempDir;
use tidy_catalog::{
    Catalog,
    decisions::{Change, Query, Revision},
    id,
    review::*,
};

const T: i64 = 1_797_696_000 + 100;
const SESSION: &str = "one";
const KEY: &str = "opaque-ref-1";
fn hash(n: impl ToString) -> String {
    hex::encode(Sha256::digest(n.to_string().as_bytes()))
}
fn limits() -> Limits {
    Limits {
        batch_micros: 1_000_000,
        day_micros: 5_000_000,
        day_requests: 100,
    }
}
fn library() -> Result<(Catalog, TempDir, TempDir)> {
    let a = tempdir()?;
    let b = tempdir()?;
    let mut c = Catalog::create(a.path(), b.path())?;
    c.review_configure(&id(), Some(KEY), true, &limits(), T)?;
    Ok((c, a, b))
}
fn group(n: u32) -> Group {
    Group {
        members: vec![],
        jpeg_sha: vec![hash(n * 2), hash(n * 2 + 1)],
        set_key: hash(format!("set-{n}")),
        request_key: hash(format!("body-{n}")),
        mode: Mode::Send,
        refresh: false,
        cache_digest: None,
    }
}
fn pilot(c: &Catalog, groups: Vec<Group>) -> Result<Plan> {
    c.review_pilot_plan(SESSION, &hash("scope"), groups, T)
}
fn reserved(c: &mut Catalog, n: u32) -> Result<Plan> {
    let p = pilot(c, vec![group(n)])?;
    c.review_confirm(&id(), SESSION, &p, T)?;
    Ok(p)
}
fn claim(c: &mut Catalog, p: &Plan, n: usize) -> Result<Option<Claim>> {
    c.review_claim(&id(), SESSION, p, &p.requests[n].request_id, 1, None, T)
}
fn billed() -> Outcome {
    Outcome {
        usage: Some(Usage {
            prompt_tokens: 10,
            completion_tokens: 5,
            cache_hit_tokens: Some(1),
            cache_miss_tokens: Some(9),
        }),
        verdict: Some(Verdict::Abstain {
            v: 1,
            reason: Reason::TooSimilar,
        }),
        error: None,
        cache_digest: Some(hash(8)),
    }
}
fn cache_only(n: u32) -> Group {
    Group {
        mode: Mode::CacheOnly,
        cache_digest: Some(hash(8)),
        ..group(n)
    }
}
#[test]
fn policy_preview_and_replay_are_not_send_grants() -> Result<()> {
    let (mut c, _a, _b) = library()?;
    assert_eq!(estimate(6)?, 27034);
    c.review_configure("off", None, false, &limits(), T)?;
    let p = pilot(&c, vec![group(1)])?;
    assert!(p.total_micros > 0);
    assert!(c.review_confirm("confirm", SESSION, &p, T).is_err());
    c.review_configure("on", Some("new-ref"), true, &limits(), T)?;
    assert!(c.review_confirm("confirm", SESSION, &p, T).is_err());
    let p = pilot(&c, vec![group(1), group(2)])?;
    assert!(c.review_confirm("confirm", "two", &p, T).is_err());
    assert!(c.review_confirm("confirm", SESSION, &p, T + 600).is_err());
    let mut tampered = p.clone();
    tampered.requests[0].group.jpeg_sha.swap(0, 1);
    assert!(c.review_confirm("confirm", SESSION, &tampered, T).is_err());
    c.review_confirm("confirm", SESSION, &p, T)?;
    c.review_confirm("confirm", SESSION, &p, T)?;
    let p2 = pilot(&c, vec![group(1)])?;
    assert!(c.review_confirm("confirm", SESSION, &p2, T).is_err());
    let first = &p.requests[0].request_id;
    let second = &p.requests[1].request_id;
    assert!(
        c.review_claim("bad", SESSION, &p, first, 0, None, T)
            .is_err()
    );
    let a = c
        .review_claim("advance", SESSION, &p, first, 1, None, T)?
        .unwrap();
    assert!(
        c.review_claim("advance", SESSION, &p, first, 1, None, T)?
            .is_none()
    );
    assert!(
        c.review_claim("advance", SESSION, &p, second, 1, None, T)
            .is_err()
    );
    assert!(claim(&mut c, &p, 1).is_err());
    assert!(claim(&mut c, &p, 0)?.is_none());
    let report = c.review_finish(&p, &a, &billed(), true, T)?;
    assert_eq!(report.state, "abstained");
    assert_eq!(report, c.review_finish(&p, &a, &billed(), true, T)?);
    assert!(claim(&mut c, &p, 0)?.is_none());
    let stats = c.review_status(T)?;
    assert_eq!(
        (stats.used_count, stats.reserved_count, stats.settled_micros),
        (1, 1, 60)
    );
    let b = claim(&mut c, &p, 1)?.unwrap();
    c.review_unsent(&b, T)?;
    c.review_unsent(&b, T)?;
    let stats = c.review_status(T)?;
    assert_eq!(
        (stats.used_count, stats.reserved_count, stats.settled_micros),
        (1, 0, 60)
    );
    assert!(stats.requests.iter().any(|r| r.state == "unsent"));
    Ok(())
}

#[test]
fn cancellation_before_and_after_dispatch_and_ledger_independence() -> Result<()> {
    let (mut c, _a, _b) = library()?;
    let p = pilot(&c, vec![group(1), group(2), group(3)])?;
    c.review_confirm("confirm", SESSION, &p, T)?;
    c.review_cancel("stop-one", &p.plan_id, Some(&p.requests[0].request_id), T)?;
    assert!(claim(&mut c, &p, 0)?.is_none());
    assert_eq!(c.review_status(T)?.reserved_count, 2);
    let a = claim(&mut c, &p, 1)?.unwrap();
    c.review_cancel("stop-all", &p.plan_id, None, T)?;
    c.review_cancel("stop-all", &p.plan_id, None, T)?;
    assert_eq!(
        c.review_finish(&p, &a, &billed(), true, T)?.state,
        "discarded"
    );
    assert!(claim(&mut c, &p, 2)?.is_none());
    let status = c.review_status(T)?;
    assert_eq!(
        (
            status.used_count,
            status.reserved_count,
            status.settled_micros
        ),
        (1, 0, 60)
    );
    assert!(!c.review_cache_accepted(&group(2).set_key, &group(2).request_key, &hash(8), T)?);
    let p = reserved(&mut c, 4)?;
    let a = claim(&mut c, &p, 0)?.unwrap();
    let mut response = billed();
    response.verdict = Some(Verdict::Rank {
        v: 1,
        order: vec!["A".into(), "A".into()],
        evidence: vec![],
    });
    assert_eq!(
        c.review_finish(&p, &a, &response, true, T)?.state,
        "invalid"
    );
    assert_eq!(c.review_status(T)?.settled_micros, 120);
    Ok(())
}

#[test]
fn rollback_after_stale_or_missing_cache_never_promotes_to_network() -> Result<()> {
    let (mut c, _a, _b) = library()?;
    let p = reserved(&mut c, 1)?;
    let a = claim(&mut c, &p, 0)?.unwrap();
    c.review_finish(&p, &a, &billed(), true, T)?;
    let g = group(1);
    assert!(c.review_cache_accepted(&g.set_key, &g.request_key, &hash(8), T)?);
    assert!(!c.review_cache_accepted(&g.set_key, &g.request_key, &hash(7), T)?);
    assert!(!c.review_cache_accepted(&g.set_key, &g.request_key, &hash(8), T + 7 * 86400)?);
    let cache = pilot(
        &c,
        vec![
            cache_only(1),
            cache_only(2),
            Group {
                mode: Mode::LocalOnly,
                ..group(3)
            },
        ],
    )?;
    assert_eq!(cache.total_micros, 0);
    c.review_confirm("cache", SESSION, &cache, T)?;
    for i in 0..3 {
        assert!(claim(&mut c, &cache, i)?.is_none())
    }
    let s = c.review_status(T)?;
    assert_eq!(s.used_count, 1);
    assert_eq!(
        s.requests[..3]
            .iter()
            .map(|r| r.state.as_str())
            .collect::<Vec<_>>(),
        ["local", "stale", "cached"]
    );
    let p = reserved(&mut c, 1)?;
    assert!(
        c.review_claim(
            "hit",
            SESSION,
            &p,
            &p.requests[0].request_id,
            1,
            Some(&hash(8)),
            T
        )?
        .is_none()
    );
    assert_eq!(c.review_status(T)?.used_count, 1);
    let refresh = pilot(
        &c,
        vec![Group {
            refresh: true,
            ..group(1)
        }],
    )?;
    c.review_confirm("force", SESSION, &refresh, T)?;
    let a = c
        .review_claim(
            "fresh",
            SESSION,
            &refresh,
            &refresh.requests[0].request_id,
            1,
            Some(&hash(8)),
            T,
        )?
        .unwrap();
    c.review_configure("rotate", Some("ref-2"), true, &limits(), T)?;
    assert_eq!(
        c.review_finish(&refresh, &a, &billed(), true, T)?.state,
        "discarded"
    );
    assert_eq!(c.review_status(T)?.settled_micros, 120);
    assert!(!c.review_cache_accepted(&g.set_key, &g.request_key, &hash(8), T)?);
    Ok(())
}

#[test]
fn unknown_blocks_same_intent_across_order_rotation_and_days_until_reconciled() -> Result<()> {
    let (mut c, _a, _b) = library()?;
    let p = reserved(&mut c, 1)?;
    let a = claim(&mut c, &p, 0)?.unwrap();
    let mut missing = billed();
    missing.usage = None;
    assert_eq!(c.review_finish(&p, &a, &missing, true, T)?.state, "unknown");
    let next = T + 86400;
    let status = c.review_status(next)?;
    assert_eq!(
        status.remaining_micros,
        limits().day_micros - p.total_micros
    );
    assert_eq!(
        (status.enabled, status.used_count, status.unknown_micros),
        (false, 0, p.total_micros)
    );
    let mut changed = group(1);
    changed.jpeg_sha.reverse();
    changed.request_key = hash("different");
    changed.set_key = hash("other");
    c.review_configure("rotate", Some("ref-2"), true, &limits(), next)?;
    let other = c.review_pilot_plan("two", "ctx", vec![changed], next)?;
    assert_eq!(other.requests[0].intent_key, p.requests[0].intent_key);
    assert!(c.review_confirm("try", "two", &other, next).is_err());
    let version = status.charges[0].version;
    let adjust = |cat: &mut Catalog, op, amount| {
        cat.review_reconcile(
            op,
            &a.attempt_id,
            version,
            amount,
            Adjustment::BillVerified,
            next,
        )
    };
    adjust(&mut c, "adjust", 40)?;
    adjust(&mut c, "adjust", 40)?;
    assert!(adjust(&mut c, "adjust", 50).is_err());
    assert!(adjust(&mut c, "new", 40).is_err());
    c.review_finish(&p, &a, &billed(), true, next)?;
    assert_eq!(c.review_status(next)?.charges[0].settled_micros, Some(40));
    c.review_confirm("ok", "two", &other, next)?;
    Ok(())
}

#[test]
fn single_flight_and_budget_are_atomic_across_windows() -> Result<()> {
    let (mut c, _a, _b) = library()?;
    let mut limits = limits();
    // Simulate the final remaining slot without issuing 99 network calls.
    let sql = rusqlite::Connection::open(_a.path().join("catalog.sqlite"))?;
    sql.execute_batch(
      "WITH RECURSIVE history(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM history WHERE n<99)
       INSERT INTO ai_charges SELECT 'used-'||n,'prior',n,'intent-'||n,'2026-12-20',1,0,'prior',1,0,n,'settled' FROM history;
       UPDATE ai_clear_history SET charge_seq=99;")?;
    assert_eq!(c.review_status(T)?.remaining_count, 1);
    c.review_configure("setup", Some(KEY), true, &limits, T)?;
    let p = c.review_pilot_plan("one", "A", vec![group(1)], T)?;
    let q = c.review_pilot_plan("two", "B", vec![group(2)], T)?;
    let c = std::sync::Mutex::new(c);
    let barrier = std::sync::Barrier::new(2);
    let permitted = std::thread::scope(|scope| {
        let start = |plan: Plan, session| {
            barrier.wait();
            c.lock()
                .unwrap()
                .review_confirm(&id(), session, &plan, T)
                .is_ok()
        };
        let a = scope.spawn(move || start(p, "one"));
        let b = scope.spawn(move || start(q, "two"));
        a.join().unwrap() as usize + b.join().unwrap() as usize
    });
    assert_eq!(permitted, 1);
    let mut c = c.into_inner().unwrap();
    assert_eq!(c.review_status(T)?.reserved_count, 1);
    c.review_close()?;
    limits.day_requests = 101;
    limits.day_micros = estimate(2)? - 1;
    c.review_configure("low", Some(KEY), true, &limits, T)?;
    assert!(reserved(&mut c, 8).is_err());
    assert_eq!(c.review_status(T)?.reserved_count, 0);
    limits.day_micros = 1_000_000;
    c.review_configure("reset", Some(KEY), true, &limits, T)?;
    let conflict = pilot(&c, vec![group(1), group(1)])?;
    assert!(c.review_confirm("atomic", SESSION, &conflict, T).is_err());
    assert_eq!(c.review_status(T)?.reserved_count, 0);
    Ok(())
}

#[test]
fn real_members_freeze_policy_and_revocation_are_transactional() -> Result<()> {
    let (mut c, index, _b) = library()?;
    let input = tempdir()?;
    for name in ["first.jpg", "second.png", "no.heic"] {
        fs::write(input.path().join(name), name)?;
    }
    let batch = c
        .inventory_source(&id(), input.path(), &Default::default())?
        .batch_id;
    c.start_import(&id(), &batch, input.path())?;
    c.assemble(&batch)?;
    let rows = c.matching(&Query::default())?;
    let revision = |ext: &str| {
        let a = rows.iter().find(|a| a.members[0].ext == ext).unwrap();
        Revision {
            asset_id: a.asset_id.clone(),
            asset_rev: a.asset_rev,
            decision_rev: a.decision_rev,
        }
    };
    let a = revision("jpg");
    let b = revision("png");
    assert!(c.review_freeze(&revision("heic")).is_err());
    let g = Group {
        members: vec![c.review_freeze(&a)?, c.review_freeze(&b)?],
        ..group(1)
    };
    assert!(pilot(&c, vec![g.clone()]).is_err());
    assert!(c.review_plan(SESSION, "ctx", vec![group(1)], T).is_err());
    let p = c.review_plan(SESSION, "ctx", vec![g.clone()], T)?;
    c.review_confirm("normal", SESSION, &p, T)?;
    let before = c.change_seq()?;
    c.review_exclude("exclude", std::slice::from_ref(&a), true, T)?;
    c.review_exclude("exclude", std::slice::from_ref(&a), true, T)?;
    assert_eq!(c.change_seq()?, before + 1);
    assert!(c.review_excluded(&a)? && !c.review_excluded(&b)?);
    assert!(c.review_freeze(&a).is_err());
    assert!(claim(&mut c, &p, 0)?.is_none());
    assert_eq!(c.review_status(T)?.reserved_count, 0);
    c.review_exclude("unexclude", std::slice::from_ref(&a), false, T)?;
    assert!(c.review_confirm("stale", SESSION, &p, T).is_err());
    let next = c.review_plan(SESSION, "ctx", vec![g], T)?;
    c.apply_decision(
        "rejected",
        &[Change {
            asset_id: a.asset_id.clone(),
            asset_rev: a.asset_rev,
            decision_rev: a.decision_rev,
            action: "reject".into(),
            rating: None,
        }],
    )?;
    assert!(c.review_confirm("after", SESSION, &next, T).is_err());
    assert!(c.review_freeze(&a).is_err());
    let cur = Revision {
        decision_rev: c.asset(&a.asset_id)?.decision_rev,
        ..a
    };
    assert!(c.review_freeze(&cur).is_err());
    c.review_exclude("block", std::slice::from_ref(&cur), true, T)?;
    let db = rusqlite::Connection::open(index.path().join("catalog.sqlite"))?;
    // A rematerialized asset sharing a digest and a merged successor may have
    // unrelated IDs. Either must inherit the exclusion on its own.
    db.execute(
        "INSERT INTO ai_exclusions VALUES(?,?,?)",
        rusqlite::params![c.review_freeze(&b)?.sha256, cur.asset_id, cur.asset_rev],
    )?;
    assert!(c.review_excluded(&b)?);
    db.execute("DELETE FROM ai_exclusions WHERE content_digest=(SELECT sha256 FROM files JOIN asset_members USING(file_id) WHERE asset_id=?)",[&b.asset_id])?;
    assert!(!c.review_excluded(&b)?);
    db.execute(
        "INSERT INTO asset_lineage VALUES(?,?,?,?)",
        rusqlite::params![cur.asset_id, cur.asset_rev, b.asset_id, b.asset_rev],
    )?;
    assert!(c.review_excluded(&b)?);
    assert!(c.review_exclude("lift", &[b], false, T).is_err());
    Ok(())
}

#[test]
fn day_boundary_clock_and_overrun_stop_remaining_work() -> Result<()> {
    let (mut c, _a, _b) = library()?;
    let midnight = T - 100 + 86400;
    let p = c.review_pilot_plan(SESSION, "ctx", vec![group(1)], midnight - 1)?;
    assert_eq!(p.expires_at, midnight);
    c.review_confirm("late", SESSION, &p, midnight - 1)?;
    assert!(
        c.review_claim(
            "late",
            SESSION,
            &p,
            &p.requests[0].request_id,
            1,
            None,
            midnight
        )?
        .is_none()
    );
    assert!(reserved(&mut c, 2).is_err());
    assert!(!c.review_status(T)?.quote_valid);
    assert!(!c.review_status(T + 30 * 86400)?.quote_valid);
    let p = c.review_pilot_plan(SESSION, "ctx", vec![group(1), group(2)], midnight)?;
    c.review_confirm("newday", SESSION, &p, midnight)?;
    let a = c
        .review_claim(
            "first",
            SESSION,
            &p,
            &p.requests[0].request_id,
            1,
            None,
            midnight,
        )?
        .unwrap();
    let mut response = billed();
    response.usage.as_mut().unwrap().completion_tokens = 10000;
    c.review_finish(&p, &a, &response, true, midnight)?;
    let status = c.review_status(midnight)?;
    assert_eq!(status.settled_micros, 80020);
    assert_eq!(status.reserved_count, 0);
    assert_eq!(status.paused_reason.as_deref(), Some("overrun"));
    assert!(!status.enabled);
    assert!(
        c.review_configure("expired", Some(KEY), true, &limits(), T + 30 * 86400)
            .is_err()
    );
    Ok(())
}

#[test]
fn reopening_a_crashed_dispatch_keeps_the_bill_but_never_a_grant() -> Result<()> {
    let (mut c, a, b) = library()?;
    let p = pilot(&c, vec![group(1), group(2)])?;
    c.review_confirm("before", SESSION, &p, T)?;
    let first = claim(&mut c, &p, 0)?.unwrap();
    drop(c);
    let mut c = Catalog::open(a.path(), b.path())?;
    assert!(c.review_finish(&p, &first, &billed(), true, T).is_err());
    assert!(claim(&mut c, &p, 1).is_err());
    let s = c.review_status(T)?;
    assert!(s.requests.is_empty());
    assert_eq!(
        (s.used_count, s.reserved_count, s.unknown_micros),
        (1, 0, estimate(2)?)
    );
    assert!(reserved(&mut c, 1).is_err());
    assert!(c.stats()?.pending_changes);
    let backup = tempdir()?;
    let snap = c.snapshot("snapshot", backup.path())?;
    assert_eq!(snap.charge_seq, c.stats()?.charge_seq);
    let text = fs::read_to_string(backup.path().join("library.jsonl"))?;
    for sensitive in [
        "review_runtime",
        "review_acceptance",
        KEY,
        &p.digest,
        &group(1).request_key,
        &first.request_id,
    ] {
        assert!(!text.contains(sensitive));
    }
    for json in [false, true] {
        let index = tempdir()?;
        let media = tempdir()?;
        let mut restored = Catalog::restore(
            backup.path(),
            &snap.digest,
            index.path(),
            media.path(),
            json,
        )?;
        assert_eq!(restored.review_binding()?, None);
        let status = restored.review_status(T)?;
        assert_eq!(status.unknown_micros, estimate(2)?);
        assert!(!status.enabled && status.requests.is_empty() && status.remaining_count == 0);
        assert!(restored.review_confirm("after", SESSION, &p, T).is_err());
    }
    Ok(())
}

#[test]
fn strict_verdict_and_usage_boundaries() -> Result<()> {
    let valid = r#"{"v":1,"result":"rank","order":["B","A"],"evidence":[{"id":"A","view":"cover","tags":["blur"]},{"id":"B","view":"cover","tags":["peak_moment","framing"]}]}"#;
    serde_json::from_str::<Verdict>(valid)?.validate(2)?;
    for bad in [
        valid.replace("\"v\":1", "\"v\":1,\"v\":2"),
        valid.replace("\"v\":1", "\"v\":1,\"text\":\"private\""),
        valid.replace("\"B\",\"A\"", "\"A\",\"A\""),
        valid.replace("cover", "f1"),
        valid.replace("\"blur\"", "\"blur\",\"blur\""),
        valid.replace("peak_moment", "unknown"),
        valid.replace("\"id\":\"A\"", "\"id\":\"B\""),
    ] {
        assert!(!serde_json::from_str::<Verdict>(&bad).is_ok_and(|v| v.validate(2).is_ok()));
    }
    let usage = billed().usage.unwrap();
    assert!(
        Usage {
            prompt_tokens: i64::MAX,
            ..usage.clone()
        }
        .validate()
        .is_err()
    );
    assert!(
        Usage {
            completion_tokens: i64::MAX,
            ..usage.clone()
        }
        .validate()
        .is_err()
    );
    assert!(
        Usage {
            completion_tokens: -1,
            ..usage.clone()
        }
        .validate()
        .is_err()
    );
    assert!(
        Usage {
            cache_miss_tokens: Some(5),
            ..usage
        }
        .validate()
        .is_err()
    );
    Ok(())
}

#[test]
fn protocol_errors_pause_without_discarding_costs() -> Result<()> {
    let (mut c, _a, _b) = library()?;
    for (i, failure) in [
        Failure::Auth,
        Failure::Balance,
        Failure::RateLimit,
        Failure::Timeout,
        Failure::Server,
        Failure::Contract,
    ]
    .into_iter()
    .enumerate()
    {
        c.review_configure(&id(), Some(KEY), true, &limits(), T)?;
        let p = pilot(&c, vec![group(i as u32), group(999)])?;
        c.review_confirm(&id(), SESSION, &p, T)?;
        let a = claim(&mut c, &p, 0)?.unwrap();
        let response = Outcome {
            error: Some(failure),
            ..billed()
        };
        assert_eq!(
            c.review_finish(&p, &a, &response, true, T)?.state,
            "invalid"
        );
        assert!(claim(&mut c, &p, 1)?.is_none());
        let s = c.review_status(T)?;
        assert!(!s.enabled);
        assert_eq!(s.settled_micros, (i as i64 + 1) * 60);
    }
    Ok(())
}

#[test]
fn credential_deletion_is_atomic_with_rotation_and_not_restored() -> Result<()> {
    let (mut c, index, media) = library()?;
    assert!(c.review_pending()?.is_empty());
    assert!(
        c.review_configure("invalid", Some("new"), true, &limits(), T + 40 * 86400)
            .is_err()
    );
    assert_eq!(c.review_binding()?.as_deref(), Some(KEY));
    assert!(c.review_pending()?.is_empty());
    c.review_configure("rotate", Some("new"), true, &limits(), T)?;
    assert_eq!(c.review_pending()?, [KEY]);
    c.review_clear("clear", T)?;
    drop(c);
    let mut c = Catalog::open(index.path(), media.path())?;
    assert_eq!(c.review_pending()?, [KEY]);
    assert!(c.review_cleaned("new").is_err());
    assert!(
        c.review_configure("retired", Some(KEY), true, &limits(), T)
            .is_err()
    );
    c.review_cleaned(KEY)?;
    assert!(c.review_pending()?.is_empty());
    assert!(
        c.review_configure("same", Some(KEY), true, &limits(), T)
            .is_err()
    );
    c.review_configure("unlink", None, false, &limits(), T)?;
    assert_eq!(c.review_pending()?, ["new"]);
    let backup = tempdir()?;
    let snapshot = c.snapshot("snap", backup.path())?;
    for json in [false, true] {
        let a = tempdir()?;
        let b = tempdir()?;
        let restored = Catalog::restore(backup.path(), &snapshot.digest, a.path(), b.path(), json)?;
        assert!(restored.review_pending()?.is_empty());
        assert_eq!(restored.review_binding()?, None);
    }
    Ok(())
}

#[test]
fn cancellation_of_sent_item_stops_the_rest_even_if_gate_won_first() -> Result<()> {
    for persisted_first in [false, true] {
        let (mut c, _a, _b) = library()?;
        let p = pilot(&c, vec![group(1), group(2)])?;
        c.review_confirm("confirmed", SESSION, &p, T)?;
        let a = claim(&mut c, &p, 0)?.unwrap();
        if persisted_first {
            c.review_cancel("cancel", &p.plan_id, Some(&a.request_id), T)?;
            assert_eq!(c.review_status(T)?.reserved_count, 0);
        }
        assert_eq!(
            c.review_finish(&p, &a, &billed(), persisted_first, T)?
                .state,
            "discarded"
        );
        assert!(claim(&mut c, &p, 1)?.is_none());
        let s = c.review_status(T)?;
        assert_eq!((s.reserved_count, s.settled_micros), (0, 60));
    }
    Ok(())
}

#[test]
fn reconciliation_above_budget_stops_another_reserved_batch() -> Result<()> {
    let (mut c, _a, _b) = library()?;
    let p = reserved(&mut c, 1)?;
    let a = claim(&mut c, &p, 0)?.unwrap();
    c.review_finish(
        &p,
        &a,
        &Outcome {
            usage: None,
            ..billed()
        },
        true,
        T,
    )?;
    let charge = c.review_status(T)?.charges.remove(0);
    let limits = Limits {
        day_micros: 2 * estimate(2)?,
        ..limits()
    };
    c.review_configure("reenable", Some(KEY), true, &limits, T)?;
    let second = reserved(&mut c, 2)?;
    assert_eq!(c.review_status(T)?.remaining_micros, 0);
    c.review_reconcile(
        "adjust",
        &a.attempt_id,
        charge.version,
        estimate(2)? + 1,
        Adjustment::BillVerified,
        T,
    )?;
    assert!(claim(&mut c, &second, 0)?.is_none());
    let s = c.review_status(T)?;
    assert!(!s.enabled);
    assert_eq!((s.reserved_count, s.used_count), (0, 1));
    Ok(())
}

#[test]
fn analysis_clear_invalidates_cache_and_still_settles_inflight_cost() -> Result<()> {
    let (mut c, _a, _b) = library()?;
    let p = reserved(&mut c, 1)?;
    let a = claim(&mut c, &p, 0)?.unwrap();
    c.review_finish(&p, &a, &billed(), true, T)?;
    let previous = group(1);
    let hit = |c: &Catalog| {
        c.review_cache_accepted(&previous.set_key, &previous.request_key, &hash(8), T)
    };
    assert!(hit(&c)?);
    let next = pilot(&c, vec![group(2), group(3)])?;
    c.review_confirm("confirm", SESSION, &next, T)?;
    let b = claim(&mut c, &next, 0)?.unwrap();
    let generation = c.review_status(T)?.cache_generation;
    c.review_analysis(
        "clear",
        &tidy_catalog::analysis::AnalysisEdit {
            action: "clear".into(),
            seq: c.change_seq()?,
            revisions: vec![],
            choice: None,
            elapsed_ms: None,
        },
    )?;
    assert!(!hit(&c)?);
    assert_eq!(c.review_status(T)?.cache_generation, generation + 1);
    assert_eq!(
        c.review_finish(&next, &b, &billed(), true, T)?.state,
        "discarded"
    );
    let status = c.review_status(T)?;
    assert_eq!(
        (
            status.reserved_count,
            status.settled_micros,
            status.unknown_micros
        ),
        (0, 120, 0)
    );
    Ok(())
}

#[test]
fn pilot_receipt_is_local_to_the_bound_contract_and_independent_of_cache() -> Result<()> {
    let (mut c, index, media) = library()?;
    let account = hash("account-contract-v1");
    let step = hash("step-1");
    let done = hash("verified");
    assert!(c.review_accept_pilot("bad", &step).is_err());
    assert!(c.review_accept_pilot(&account, "bad").is_err());
    assert_eq!(c.review_pilot_receipt(&account)?, None);
    c.review_accept_pilot(&account, &step)?;
    c.review_accept_pilot(&account, &done)?;
    assert_eq!(c.review_pilot_receipt(&hash("other-contract"))?, None);
    c.review_clear("clear", T)?;
    c.review_configure("disable", Some(KEY), false, &limits(), T)?;
    drop(c);
    let mut c = Catalog::open(index.path(), media.path())?;
    assert_eq!(c.review_pilot_receipt(&account)?.as_ref(), Some(&done));
    let backup = tempdir()?;
    let snap = c.snapshot("snap", backup.path())?;
    assert!(!fs::read_to_string(backup.path().join("library.jsonl"))?.contains(&done));
    for json in [false, true] {
        let a = tempdir()?;
        let b = tempdir()?;
        let mut restored = Catalog::restore(backup.path(), &snap.digest, a.path(), b.path(), json)?;
        assert_eq!(restored.review_pilot_receipt(&account)?, None);
        assert!(restored.review_accept_pilot(&account, &step).is_err());
        restored.review_configure("connect", Some(KEY), false, &limits(), T)?;
        assert_eq!(restored.review_pilot_receipt(&account)?, None);
    }
    c.review_configure("rotate", Some("new"), false, &limits(), T)?;
    assert_eq!(c.review_pilot_receipt(&account)?, None);
    c.review_accept_pilot(&account, &step)?;
    c.review_configure("unlink", None, false, &limits(), T)?;
    assert_eq!(c.review_pilot_receipt(&account)?, None);
    assert!(c.review_accept_pilot(&account, &step).is_err());
    Ok(())
}
