//! End-to-end analysis uses disposable managed bytes plus deterministic, already
//! decoded frames. Tests must never depend on a decoder, GPU, or remote service.
mod common;
use anyhow::Result;
use common::tempdir;
use std::fs;
use tempfile::TempDir;
use tidy_catalog::{
    Catalog,
    analysis::{AnalysisEdit, Frame, Profile, Suggestions},
    decisions::{Asset, Change, Query, Revision},
    id,
};

fn library() -> Result<(TempDir, Catalog)> {
    let d = tempdir()?;
    let index = d.path().join("index");
    let media = d.path().join("media");
    fs::create_dir(&index)?;
    fs::create_dir(&media)?;
    let catalog = Catalog::create(&index, &media)?;
    Ok((d, catalog))
}

fn ingest(c: &mut Catalog, event: &str, names: &[&str]) -> Result<Vec<Asset>> {
    let input = tempdir()?;
    for name in names {
        let path = input.path().join(format!("{event}-{name}"));
        fs::write(&path, format!("{name}-{event}"))?;
        // Fix the timestamp to exercise the path tie-break even on slow CI.
        fs::File::options()
            .write(true)
            .open(path)?
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000))?;
    }
    let batch = c
        .inventory_source(&id(), input.path(), &Default::default())?
        .batch_id;
    c.start_import(&id(), &batch, input.path())?;
    c.assemble(&batch)?;
    let assets = c.matching(&Query::default())?;
    Ok(names
        .iter()
        .map(|name| {
            assets
                .iter()
                .find(|a| a.members[0].name == format!("{event}-{name}"))
                .unwrap()
                .clone()
        })
        .collect())
}
fn revision(a: &Asset) -> Revision {
    Revision {
        asset_id: a.asset_id.clone(),
        asset_rev: a.asset_rev,
        decision_rev: a.decision_rev,
    }
}
fn frame(mid: u8, delta: u8) -> Frame {
    let luma = (0..32)
        .flat_map(|y| {
            (0..36).map(move |x| {
                if (x / 4 + y / 4) % 2 == 0 {
                    mid - delta
                } else {
                    mid + delta
                }
            })
        })
        .collect();
    Frame {
        width: 36,
        height: 32,
        luma,
        orientation: 1,
        device: Some("camera".into()),
        embedding: vec![],
    }
}
fn analyze(c: &mut Catalog, a: &Asset, image: Option<&Frame>, p: &Profile) -> Result<()> {
    let task = c.analysis_task(&revision(a), p)?.unwrap();
    c.finish_analysis(&task, image)?;
    assert!(c.analysis_task(&revision(a), p)?.is_none());
    Ok(())
}
fn edit(c: &mut Catalog, action: &str, assets: &[Asset], choice: Option<String>) -> Result<i64> {
    c.review_analysis(
        &id(),
        &AnalysisEdit {
            action: action.into(),
            seq: c.change_seq()?,
            revisions: assets.iter().map(revision).collect(),
            choice,
            elapsed_ms: Some(23),
        },
    )
}
fn view(c: &Catalog) -> Result<Suggestions> {
    c.suggestions(&Default::default(), &Default::default())
}

#[test]
fn group_by_device_with_a_bounded_visual_chain_and_cpu_fallback() -> Result<()> {
    let (_temp, mut c) = library()?;
    let a = ingest(
        &mut c,
        "burst",
        &[
            "a.jpg", "b.jpg", "c.jpg", "d.jpg", "e.mp4", "f.jpg", "g.jpg", "h.jpg",
        ],
    )?;
    let baseline = c.matching(&Default::default())?;
    let version = c.change_seq()?;
    let p = Profile::default();
    for (i, asset) in a.iter().enumerate().take(3) {
        analyze(&mut c, asset, Some(&frame(100 + i as u8 * 14, 30)), &p)?;
    }
    let mut other = frame(100, 30);
    other.device = Some("second-camera".into());
    analyze(&mut c, &a[3], Some(&other), &p)?;
    assert!(c.analysis_task(&revision(&a[4]), &p)?.is_none());
    assert!(edit(&mut c, "prefer", &a[3..5], Some(a[3].asset_id.clone())).is_err());
    analyze(&mut c, &a[5], None, &p)?;
    analyze(&mut c, &a[6], Some(&frame(8, 4)), &p)?;
    analyze(&mut c, &a[7], Some(&frame(130, 0)), &p)?;
    let result = view(&c)?;
    assert_eq!(
        (result.total, result.analyzed, result.unavailable),
        (7, 4, 4)
    );
    let pair = result.groups.iter().find(|g| g.members.len() == 2).unwrap();
    assert!(
        pair.members
            .iter()
            .all(|x| [&a[0], &a[1]].contains(&&x.asset))
    );
    assert!(result.groups.iter().all(|g| !g.manual));
    assert!(
        result
            .groups
            .iter()
            .flat_map(|g| &g.members)
            .all(|m| !m.reason.is_empty())
    );
    let mut pages = vec![];
    for offset in 0..result.total {
        let page = c.suggestions(
            &Query {
                offset,
                limit: 1,
                ..Default::default()
            },
            &p,
        )?;
        pages.push(page.groups[0].group_id.clone());
    }
    assert_eq!(
        pages,
        result
            .groups
            .iter()
            .map(|g| g.group_id.clone())
            .collect::<Vec<_>>()
    );
    assert_eq!(c.change_seq()?, version);
    assert_eq!(c.matching(&Default::default())?, baseline);
    let newer = Profile {
        model_id: "different".into(),
        ..Default::default()
    };
    let old = c.suggestions(&Default::default(), &newer)?;
    assert_eq!((old.analyzed, old.total), (0, 8));
    let mut first = frame(110, 31);
    first.embedding = vec![1., 0.];
    let mut second = frame(110, 31);
    second.embedding = vec![0., 1.];
    analyze(&mut c, &a[0], Some(&first), &newer)?;
    analyze(&mut c, &a[1], Some(&second), &newer)?;
    assert_eq!(c.suggestions(&Default::default(), &newer)?.total, 8);
    assert_eq!(view(&c)?.total, 7);
    Ok(())
}

#[test]
fn source_path_order_breaks_capture_ties_even_when_inventory_arrives_reversed() -> Result<()> {
    let (_temp, mut c) = library()?;
    let a = ingest(&mut c, "reversed", &["c.jpg", "b.jpg", "a.jpg"])?;
    for (i, asset) in a.iter().enumerate() {
        analyze(
            &mut c,
            asset,
            Some(&frame(128 - i as u8 * 14, 30)),
            &Profile::default(),
        )?;
    }
    let result = view(&c)?;
    let pair = result.groups.iter().find(|g| g.members.len() == 2).unwrap();
    assert!(
        pair.members
            .iter()
            .all(|x| [&a[1], &a[2]].contains(&&x.asset))
    );
    Ok(())
}

#[test]
fn stale_and_cancelled_tasks_cannot_overwrite_a_newer_view() -> Result<()> {
    let (_temp, mut c) = library()?;
    let a = ingest(&mut c, "event", &["a.jpg", "b.jpg"])?;
    let p = Profile::default();
    let pending = c.analysis_task(&revision(&a[0]), &p)?.unwrap();
    edit(&mut c, "pause", &[], None)?;
    assert!(view(&c)?.paused);
    assert!(c.analysis_task(&revision(&a[0]), &p)?.is_none());
    assert!(c.train_analysis("paused", c.change_seq()?, &p).is_err());
    edit(&mut c, "resume", &[], None)?;
    assert!(c.finish_analysis(&pending, None).is_err());
    let pending = c.analysis_task(&revision(&a[0]), &p)?.unwrap();
    edit(&mut c, "clear", &[], None)?;
    assert!(c.finish_analysis(&pending, None).is_err());
    let task = c.analysis_task(&revision(&a[0]), &p)?.unwrap();
    let mut invalid = frame(110, 30);
    invalid.embedding = vec![f32::NAN];
    assert!(c.finish_analysis(&task, Some(&invalid)).is_err());
    invalid.embedding.clear();
    invalid.luma.pop();
    assert!(c.finish_analysis(&task, Some(&invalid)).is_err());
    let mut bytes = fs::read(&task.path)?;
    bytes[0] ^= 1;
    fs::write(&task.path, &bytes)?;
    assert!(c.finish_analysis(&task, Some(&frame(120, 30))).is_err());
    assert_eq!(view(&c)?.analyzed, 0);
    let (_temp2, mut other) = library()?;
    assert!(other.finish_analysis(&task, None).is_err());
    Ok(())
}

#[test]
fn broken_cache_entries_are_isolated_and_rebuilt_without_clearing_other_profiles() -> Result<()> {
    let (_temp, mut c) = library()?;
    let a = ingest(&mut c, "corrupt", &["a.jpg", "b.jpg"])?;
    let profile = Profile::default();
    let other = Profile {
        model_id: "other".into(),
        ..profile.clone()
    };
    for asset in &a {
        for p in [&profile, &other] {
            analyze(&mut c, asset, Some(&frame(120, 30)), p)?;
        }
    }
    let db = rusqlite::Connection::open(c.root().join("catalog.sqlite"))?;
    for assignment in [
        "sha256='obsolete'",
        "features='{'",
        "features='{',modified_ns=x'ff'",
        "features='null' || printf('%65536s','')",
        "features=CAST(x'ff' AS TEXT)",
        "features=json_set(features,'$.factors[0]',42)",
        "features=json_set(features,'$.height',0)",
    ] {
        db.execute(
            &format!("UPDATE analysis_cache SET {assignment} WHERE file_id=? AND model_id=?"),
            rusqlite::params![a[0].members[0].file_id, profile.model_id],
        )?;
        assert_eq!(view(&c)?.analyzed, 1, "{assignment}");
        assert_eq!(
            c.vision_candidates(&Query::default(), &profile)?.analyzed,
            1
        );
        analyze(&mut c, &a[0], Some(&frame(120, 30)), &profile)?;
        assert_eq!(view(&c)?.analyzed, 2, "{assignment}");
        assert_eq!(c.suggestions(&Query::default(), &other)?.analyzed, 2);
    }
    Ok(())
}

#[test]
fn incremental_analysis_invalidates_unhealthy_files_across_profiles() -> Result<()> {
    let (_temp, mut c) = library()?;
    let a = ingest(&mut c, "cache", &["a.jpg", "b.jpg"])?;
    let cpu = Profile::default();
    let gpu = Profile {
        model_id: "gpu".into(),
        ..Default::default()
    };
    for asset in &a {
        for profile in [&cpu, &gpu] {
            analyze(&mut c, asset, Some(&frame(120, 30)), profile)?;
        }
    }
    assert_eq!(view(&c)?.analyzed, 2);
    let first = c.file_path(&a[0].members[0].file_id)?;
    let mut bytes = fs::read(&first)?;
    bytes[0] ^= 1;
    fs::write(&first, bytes)?;
    fs::File::options()
        .write(true)
        .open(&first)?
        .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(120))?;
    fs::remove_file(c.file_path(&a[1].members[0].file_id)?)?;
    for asset in &a {
        assert!(c.analysis_task(&revision(asset), &cpu)?.is_none());
    }
    assert_eq!(view(&c)?.analyzed, 0);
    assert_eq!(c.suggestions(&Default::default(), &gpu)?.analyzed, 0);
    Ok(())
}

#[test]
fn projected_pins_preserve_hidden_members_and_pairs_keep_their_first_split() -> Result<()> {
    let (_temp, mut c) = library()?;
    let a = ingest(&mut c, "projection", &["a.jpg", "b.jpg", "c.jpg", "d.jpg"])?;
    edit(&mut c, "merge", &a[..3], None)?;
    let chosen = a[1].asset_id.clone();
    edit(&mut c, "pin", &a[..2], Some(chosen.clone()))?;
    let before = c.change_seq()?;
    assert!(edit(&mut c, "pin", &a[1..], Some(chosen.clone())).is_err());
    assert_eq!(before, c.change_seq()?);
    let manual = view(&c)?.groups.into_iter().find(|g| g.manual).unwrap();
    assert_eq!(manual.members.len(), 3);
    assert_eq!(manual.representative, chosen);
    for (pair, mode, other) in [
        (&a[..2], "prefer", "blind_prefer"),
        (&a[2..], "blind_prefer", "prefer"),
    ] {
        let choice = pair[0].asset_id.clone();
        edit(&mut c, mode, pair, Some(choice.clone()))?;
        let old = c.change_seq()?;
        let reversed = [pair[1].clone(), pair[0].clone()];
        assert!(edit(&mut c, other, &reversed, Some(choice.clone())).is_err());
        assert_eq!(old, c.change_seq()?);
        edit(&mut c, mode, &reversed, Some(choice))?;
    }
    assert_eq!(view(&c)?.evaluation.preferences, 2);
    Ok(())
}

#[test]
fn manual_groups_pins_and_experiment_logs_survive_clear_and_json_recovery() -> Result<()> {
    let (temp, mut c) = library()?;
    let a = ingest(&mut c, "manual", &["a.jpg", "b.jpg", "c.jpg"])?;
    let p = Profile::default();
    for asset in &a {
        analyze(&mut c, asset, Some(&frame(110, 30)), &p)?
    }
    assert_eq!(view(&c)?.total, 1);
    edit(&mut c, "split", &a[..1], None)?;
    assert_eq!(view(&c)?.total, 2);
    edit(&mut c, "merge", &a[..2], None)?;
    let pair = &a[..2];
    let chosen = a[1].asset_id.clone();
    let freeze = AnalysisEdit {
        action: "pin".into(),
        seq: c.change_seq()?,
        revisions: pair.iter().map(revision).collect(),
        choice: Some(chosen.clone()),
        elapsed_ms: None,
    };
    let seq = c.review_analysis("freeze", &freeze)?;
    assert_eq!(c.review_analysis("freeze", &freeze)?, seq);
    assert!(c.review_analysis("stale", &freeze).is_err());
    assert!(
        c.review_analysis(
            "freeze",
            &AnalysisEdit {
                seq,
                ..freeze.clone()
            }
        )
        .is_err()
    );
    assert!(edit(&mut c, "pin", pair, Some(a[2].asset_id.clone())).is_err());
    edit(&mut c, "false_match", pair, None)?;
    edit(&mut c, "missed_match", pair, None)?;
    edit(&mut c, "prefer", pair, Some(chosen.clone()))?;
    let stats = c.train_analysis("train", c.change_seq()?, &p)?;
    assert_eq!(
        (
            stats.preferences,
            stats.false_matches,
            stats.missed_matches,
            stats.elapsed_ms
        ),
        (1, 1, 1, 23)
    );
    assert!(!stats.eligible);
    assert!(edit(&mut c, "activate", &[], stats.candidate_id).is_err());
    let newer = Profile {
        preprocessing_rev: "crop2".into(),
        ..Default::default()
    };
    for asset in &a {
        analyze(&mut c, asset, Some(&frame(130, 33)), &newer)?
    }
    let assert_pinned = |result: Suggestions| {
        assert_eq!(result.total, 2);
        let group = result.groups.iter().find(|g| g.manual).unwrap();
        assert_eq!(group.members.len(), 2);
        assert_eq!(group.representative, chosen);
        assert_eq!(result.evaluation.preferences, 1);
    };
    assert_pinned(c.suggestions(&Default::default(), &newer)?);
    edit(&mut c, "clear", &[], None)?;
    assert_eq!(view(&c)?.analyzed, 0);
    assert_pinned(view(&c)?);
    let expected = c.matching(&Default::default())?;
    let snapshots = tempdir()?;
    let receipt = c.snapshot("manual", snapshots.path())?;
    drop(c);
    drop(temp);
    fs::remove_file(snapshots.path().join("catalog.sqlite"))?;
    let index = tempdir()?;
    let media = tempdir()?;
    let mut restored = Catalog::restore(
        snapshots.path(),
        &receipt.digest,
        index.path(),
        media.path(),
        true,
    )?;
    assert_eq!(restored.matching(&Default::default())?, expected);
    assert_pinned(view(&restored)?);
    edit(&mut restored, "reset", pair, None)?;
    assert_eq!(view(&restored)?.total, 3);
    assert!(view(&restored)?.groups.iter().all(|g| !g.manual));
    Ok(())
}

#[test]
fn blind_event_is_not_training_data_and_a_better_candidate_requires_activation() -> Result<()> {
    let (_temp, mut c) = library()?;
    let p = Profile::default();
    let mut preferred = String::new();
    let mut sets = vec![];
    for n in 0..5 {
        let a = ingest(&mut c, &format!("burst-{n}"), &["a.jpg", "b.jpg", "c.jpg"])?;
        analyze(&mut c, &a[0], Some(&frame(50, 14)), &p)?;
        analyze(&mut c, &a[1], Some(&frame(128, 49)), &p)?;
        analyze(&mut c, &a[2], Some(&frame(85, 28)), &p)?;
        let action = if n < 3 { "prefer" } else { "blind_prefer" };
        preferred = a[0].asset_id.clone();
        edit(&mut c, action, &a[..2], Some(preferred.clone()))?;
        if n >= 3 {
            edit(&mut c, "prefer", &a[1..], Some(a[1].asset_id.clone()))?;
        }
        sets.push(a);
    }
    let unchanged = c.matching(&Default::default())?;
    let version = c.change_seq()?;
    let eval = c.train_analysis("train", version, &p)?;
    assert_eq!(eval, c.train_analysis("train", version, &p)?);
    assert_eq!(
        (eval.preferences, eval.training_events, eval.held_out_events),
        (7, 3, 2)
    );
    assert_eq!(
        (eval.baseline_hits, eval.model_hits, eval.comparisons),
        (0, 2, 2)
    );
    assert!(eval.eligible && !eval.active);
    let baseline = view(&c)?;
    let score = |v: &Suggestions| {
        v.groups
            .iter()
            .flat_map(|g| &g.members)
            .find(|x| x.asset.asset_id == preferred)
            .unwrap()
            .score
            .unwrap()
    };
    assert!(edit(&mut c, "activate", &[], Some("unknown".into())).is_err());
    edit(&mut c, "activate", &[], eval.candidate_id)?;
    let active = view(&c)?;
    assert!(active.evaluation.active);
    let other = Profile {
        model_id: "untrained".into(),
        ..Profile::default()
    };
    let inactive = c.suggestions(&Query::default(), &other)?;
    assert!(inactive.evaluation.candidate_id.is_none() && inactive.evaluation.has_models);
    assert!(score(&active) > score(&baseline));
    assert_eq!(c.preference_status()?.source, "s03");
    // CPU-only challengers must not silently replace a non-CPU S03 baseline.
    for a in sets {
        analyze(&mut c, &a[0], Some(&frame(50, 14)), &other)?;
        analyze(&mut c, &a[1], Some(&frame(128, 49)), &other)?;
        analyze(&mut c, &a[2], Some(&frame(85, 28)), &other)?;
    }
    let switched = c.train_analysis("other-s03", version, &other)?;
    edit(&mut c, "activate", &[], switched.candidate_id)?;
    assert_eq!(c.preference_status()?.source, "other_s03");
    edit(&mut c, "rollback", &[], None)?;
    let restored = view(&c)?;
    assert_eq!(score(&restored), score(&baseline));
    assert!(!restored.evaluation.active);
    assert!(!restored.evaluation.has_models);
    assert_eq!(restored.evaluation.preferences, 7);
    assert_eq!(version, c.change_seq()?);
    assert_eq!(unchanged, c.matching(&Default::default())?);
    let eval = c.train_analysis("retrain", version, &p)?;
    assert!(view(&c)?.evaluation.eligible);
    edit(&mut c, "false_match", &unchanged[..2], None)?;
    assert!(!view(&c)?.evaluation.eligible);
    assert!(edit(&mut c, "activate", &[], eval.candidate_id).is_err());
    assert_eq!(view(&c)?.evaluation.false_matches, 1);
    Ok(())
}

#[test]
fn retired_or_corrupt_models_do_not_block_rule_scores_and_manual_groups() -> Result<()> {
    let (_temp, mut c) = library()?;
    let a = ingest(&mut c, "old", &["a.jpg", "b.jpg"])?;
    let profile = Profile::default();
    for asset in &a {
        analyze(&mut c, asset, Some(&frame(90, 30)), &profile)?;
    }
    let baseline = view(&c)?.groups[0].members[0].score;
    assert!(baseline.is_some());
    let db = rusqlite::Connection::open(c.root().join("catalog.sqlite"))?;
    db.execute(
        "INSERT INTO analysis_models VALUES('legacy',?,?,-1,'{}',0)",
        rusqlite::params![profile.model_id, profile.preprocessing_rev],
    )?;
    assert!(!view(&c)?.evaluation.has_models);
    assert!(edit(&mut c, "activate", &[], Some("legacy".into())).is_err());
    edit(&mut c, "merge", &a, None)?;
    edit(&mut c, "pin", &a, Some(a[0].asset_id.clone()))?;
    for payload in [b"{".as_slice(), &[0xff]] {
        db.execute(
            "INSERT INTO analysis_models VALUES('broken',?,?,?,CAST(? AS TEXT),1)",
            rusqlite::params![
                profile.model_id,
                profile.preprocessing_rev,
                c.change_seq()?,
                payload
            ],
        )?;
        let result = view(&c)?;
        assert!(!result.evaluation.active && result.evaluation.candidate_id.is_none());
        assert_eq!(result.groups[0].members[0].score, baseline);
        assert!(
            !c.vision_candidates(&Query::default(), &profile)?
                .evaluation
                .active
        );
        assert!(edit(&mut c, "activate", &[], Some("broken".into())).is_err());
        edit(&mut c, "reset", &a, None)?;
        assert!(!view(&c)?.evaluation.has_models);
    }
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM analysis_models WHERE trained_seq=-1",
            [],
            |r| r.get::<_, i64>(0)
        )?,
        1
    );
    Ok(())
}

#[test]
fn reject_changed_revisions_without_creating_implicit_preferences() -> Result<()> {
    let (_temp, mut c) = library()?;
    let a = ingest(&mut c, "rev", &["a.jpg", "b.jpg"])?;
    c.apply_decision(
        "review",
        &[Change {
            asset_id: a[0].asset_id.clone(),
            asset_rev: 1,
            decision_rev: 0,
            action: "keep".into(),
            rating: None,
        }],
    )?;
    assert!(edit(&mut c, "merge", &a, None).is_err());
    assert!(edit(&mut c, "blind_prefer", &a, Some(a[1].asset_id.clone())).is_err());
    assert_eq!(view(&c)?.evaluation.preferences, 0);
    assert_eq!(c.asset(&a[0].asset_id)?.decision, "keep");
    Ok(())
}
