//! End-to-end analysis uses disposable managed bytes plus deterministic, already
//! decoded frames. Tests must never depend on a decoder, GPU, or remote service.
mod common;
use anyhow::Result;
use common::tempdir;
use std::fs;
use tempfile::TempDir;
use tidy_catalog::{
    Catalog,
    analysis::{
        AnalysisEdit, Frame, Profile,
        trials::{Trial, TrialChoice, TrialPlan},
    },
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

fn open(c: &mut Catalog, split: &str, groups: &[&[Asset]]) -> Result<Trial> {
    c.trial_open(
        &id(),
        &TrialPlan {
            events: vec![],
            seq: c.change_seq()?,
            split: split.into(),
            groups: groups
                .iter()
                .map(|g| g.iter().map(revision).collect())
                .collect(),
        },
    )
}

fn label(t: &Trial, index: usize, action: &str) -> TrialChoice {
    TrialChoice {
        seq: t.seq,
        trial_id: t.trial_id.clone(),
        group_id: t.groups[index].group_id.clone(),
        action: action.into(),
        first: (action == "choose").then(|| t.groups[index].members[0].asset_id.clone()),
        elapsed_ms: 123,
        ..Default::default()
    }
}

fn withdraw(c: &mut Catalog, t: &Trial) -> Result<Trial> {
    c.trial_choice(
        &id(),
        &TrialChoice {
            trial_id: t.trial_id.clone(),
            seq: c.change_seq()?,
            action: "withdraw".into(),
            ..Default::default()
        },
    )
}

#[test]
fn neutral_groups_are_frozen_before_labels_and_the_dev_report_is_immutable() -> Result<()> {
    let (_temp, mut c) = library()?;
    let a = ingest(
        &mut c,
        "event",
        &[
            "a.jpg", "b.jpg", "c.jpg", "d.jpg", "e.jpg", "f.jpg", "g.jpg", "h.jpg",
        ],
    )?;
    let before = c.matching(&Default::default())?;
    let plan = TrialPlan {
        events: vec![],
        seq: c.change_seq()?,
        split: "dev".into(),
        groups: [&a[..5], &a[5..7], &a[7..]]
            .into_iter()
            .map(|g| g.iter().map(revision).collect())
            .collect(),
    };
    let t = c.trial_open("open", &plan)?;
    assert_eq!(t, c.trial_open("open", &plan)?);
    assert!(c.trial_open("stale", &plan).is_err());
    assert_eq!(t.groups.len(), 3);
    assert!(
        t.groups
            .iter()
            .all(|g| g.event_id == t.groups[0].event_id && g.status == "pending" && !g.blocked)
    );
    let p = Profile::default();
    assert!(c.suggestions(&Query::default(), &p).is_err());
    assert!(c.vision_candidates(&Query::default(), &p).is_err());
    assert!(c.trial_report(&t.trial_id, &p).is_err());
    let mut bad = label(&t, 0, "choose");
    bad.first = Some(a[7].asset_id.clone());
    assert!(c.trial_choice("bad", &bad).is_err());
    bad = label(&t, 0, "choose");
    bad.required = vec![a[1].asset_id.clone(); 2];
    assert!(c.trial_choice("bad", &bad).is_err());
    bad = label(&t, 1, "skip");
    bad.acceptable = vec![a[6].asset_id.clone()];
    assert!(c.trial_choice("bad", &bad).is_err());
    assert_eq!(t.seq, c.change_seq()?);
    let first = label(&t, 0, "choose");
    let t = c.trial_choice("first", &first)?;
    assert_eq!(t, c.trial_choice("first", &first)?);
    assert!(c.trial_choice("old", &first).is_err());
    let t = c.trial_choice("none", &label(&t, 1, "none"))?;
    let t = c.trial_choice("skip", &label(&t, 2, "skip"))?;
    assert_eq!(t.state, "sealed");
    let mut correction = label(&t, 0, "choose");
    correction.first = Some(a[3].asset_id.clone());
    correction.acceptable = vec![a[1].asset_id.clone()];
    correction.required = vec![a[3].asset_id.clone(), a[4].asset_id.clone()];
    let t = c.trial_choice("correction", &correction)?;
    edit(&mut c, "pause", &[], None)?;
    assert!(c.trial_report(&t.trial_id, &p).is_err());
    edit(&mut c, "resume", &[], None)?;
    for asset in &a {
        analyze(&mut c, asset, Some(&frame(115, 30)), &p)?;
    }
    let m = c.trial_report(&t.trial_id, &p)?;
    assert_eq!(
        (m.groups, m.events, m.no_qualified, m.skipped, m.required),
        (3, 1, 1, 1, 2)
    );
    assert_eq!(m.compressed_hit_at_four.total, 1);
    assert_eq!(m.end_to_end_top1.total, 1);
    let t = c.trial_list()?.remove(0);
    assert_eq!(t.state, "consumed");
    assert!(c.trial_choice("late", &label(&t, 0, "none")).is_err());
    edit(&mut c, "clear", &[], None)?;
    let version = c.change_seq()?;
    assert_eq!(c.trial_report(&t.trial_id, &p)?, m);
    assert_eq!(c.change_seq()?, version);
    assert_eq!(c.matching(&Default::default())?, before);
    let cancelled = withdraw(&mut c, &t)?;
    assert_eq!(cancelled.state, "withdrawn");
    assert!(c.trial_report(&t.trial_id, &p).is_err());
    assert_eq!(c.trial_choice("first", &first)?, cancelled);
    assert!(open(&mut c, "train", &[&a[..2]]).is_err());
    Ok(())
}

#[test]
fn prior_recommendations_and_legacy_comparisons_reserve_the_entire_event() -> Result<()> {
    let (_temp, mut c) = library()?;
    let a = ingest(&mut c, "old", &["a.jpg", "b.jpg", "c.jpg", "d.jpg"])?;
    let p = Profile::default();
    let q = Query {
        limit: 1,
        ..Query::default()
    };
    for asset in &a {
        analyze(&mut c, asset, Some(&frame(90, 30)), &p)?;
    }
    let seq = c.change_seq()?;
    c.suggestions(&q, &p)?;
    c.vision_candidates(&q, &p)?;
    assert_eq!(seq, c.change_seq()?);
    assert!(open(&mut c, "test", &[&a[2..]]).is_err());
    edit(&mut c, "prefer", &a[..2], Some(a[1].asset_id.clone()))?;
    let old = c.train_analysis(&id(), c.change_seq()?, &p)?;
    assert_eq!((old.preferences, old.training_events), (1, 0));
    for mode in ["prefer", "blind_prefer"] {
        let assets = ingest(&mut c, mode, &["a.jpg", "b.jpg", "c.jpg", "d.jpg"])?;
        edit(&mut c, mode, &assets[..2], Some(assets[0].asset_id.clone()))?;
        assert!(open(&mut c, "train", &[&assets[2..]]).is_err());
        assert!(open(&mut c, "dev", &[&assets[2..]]).is_err());
    }
    Ok(())
}

#[test]
fn test_is_never_unsealed_and_subsequent_exposure_freezes_answers() -> Result<()> {
    let (_temp, mut c) = library()?;
    let a = ingest(&mut c, "isolated", &["a.jpg", "b.jpg", "c.jpg", "d.jpg"])?;
    let p = Profile::default();
    let t = open(&mut c, "test", &[&a[..2]])?;
    assert!(open(&mut c, "train", &[&a[2..]]).is_err());
    for mode in ["prefer", "blind_prefer"] {
        assert!(edit(&mut c, mode, &a[2..], Some(a[2].asset_id.clone())).is_err());
    }
    let t = c.trial_choice("answer", &label(&t, 0, "choose"))?;
    assert_eq!(t.state, "sealed");
    assert_eq!(t.groups[0].status, "done");
    assert_eq!(c.trial_list()?[0].groups[0].status, "done");
    assert!(c.trial_report(&t.trial_id, &p).is_err());
    c.vision_candidates(&Query::default(), &p)?;
    c.suggestions(&Query::default(), &p)?;
    assert_eq!(c.change_seq()?, t.seq);
    assert!(c.trial_choice("late", &label(&t, 0, "skip")).is_err());
    edit(&mut c, "clear", &[], None)?;
    assert!(c.trial_choice("later", &label(&t, 0, "none")).is_err());
    withdraw(&mut c, &t)?;
    assert!(open(&mut c, "train", &[&a[..2]]).is_err());
    Ok(())
}

#[test]
fn train_pairs_are_explicit_canonical_and_merging_events_invalidates_both_partitions() -> Result<()>
{
    let (_temp, mut c) = library()?;
    let a = ingest(&mut c, "first", &["a.jpg", "b.jpg", "c.jpg"])?;
    let b = ingest(&mut c, "second", &["a.jpg", "b.jpg"])?;
    let reversed = [a[1].clone(), a[0].clone()];
    assert!(open(&mut c, "train", &[&a[..2], &reversed]).is_err());
    assert!(open(&mut c, "train", &[&a]).is_err());
    assert!(open(&mut c, "invalid", &[&b]).is_err());
    assert!(open(&mut c, "dev", &[&a[..2], &reversed]).is_err());
    let t = open(&mut c, "train", &[&a[..2], &a[1..]])?;
    assert!(c.trial_choice("bad", &label(&t, 0, "none")).is_err());
    let t = c.trial_choice("a", &label(&t, 0, "choose"))?;
    let t = c.trial_choice("b", &label(&t, 1, "skip"))?;
    assert_eq!(t.state, "sealed");
    let t = c.trial_choice("change", &label(&t, 0, "skip"))?;
    assert_eq!(t.groups[0].status, "skip");
    let dev = open(&mut c, "dev", &[&b])?;
    c.trial_choice("dev", &label(&dev, 0, "choose"))?;
    let bridge = [a[0].clone(), b[0].clone()];
    edit(&mut c, "merge", &bridge, None)?;
    assert!(c.trial_list()?.iter().all(|t| t.state == "invalid"));
    edit(&mut c, "reset", &bridge, None)?;
    assert!(c.trial_list()?.iter().all(|t| t.state == "invalid"));
    assert!(c.trial_report(&dev.trial_id, &Profile::default()).is_err());
    assert_eq!(withdraw(&mut c, &t)?.state, "withdrawn");
    Ok(())
}

#[test]
fn merging_originals_invalidates_cross_partition_trials_in_the_same_transaction() -> Result<()> {
    let (_temp, mut c) = library()?;
    let a = ingest(&mut c, "first", &["a.jpg", "b.jpg"])?;
    let b = ingest(&mut c, "second", &["c.jpg", "d.jpg", "extra.dng"])?;
    open(&mut c, "train", &[&a])?;
    open(&mut c, "dev", &[&b[..2]])?;
    assert_eq!(c.trial_list()?.len(), 2);
    // The RAW is part of the second undated event but was not itself labelled.
    c.revise_assets(&id(), &[revision(&a[0]), revision(&b[2])])?;
    assert!(c.trial_list()?.iter().all(|t| t.state == "invalid"));
    Ok(())
}

#[test]
fn resetting_a_manual_group_never_releases_related_assets() -> Result<()> {
    let (_temp, mut c) = library()?;
    let a = ingest(&mut c, "first", &["a.jpg", "b.jpg"])?;
    let b = ingest(&mut c, "second", &["c.jpg", "d.jpg"])?;
    let t = open(&mut c, "test", &[&a])?;
    c.trial_choice("seal", &label(&t, 0, "choose"))?;
    let bridge = [a[0].clone(), b[0].clone()];
    edit(&mut c, "merge", &bridge, None)?;
    edit(&mut c, "reset", &bridge, None)?;
    assert!(open(&mut c, "train", &[&b]).is_err());
    Ok(())
}

#[test]
fn both_restore_paths_preserve_frozen_members_answers_exposure_and_split() -> Result<()> {
    let (_temp, mut c) = library()?;
    let a = ingest(&mut c, "snapshot", &["a.jpg", "b.jpg"])?;
    let b = ingest(&mut c, "second", &["a.jpg", "b.jpg"])?;
    let t = open(&mut c, "dev", &[&a])?;
    c.trial_choice("dev", &label(&t, 0, "none"))?;
    let m = c.trial_report(&t.trial_id, &Profile::default())?;
    let train = open(&mut c, "train", &[&b])?;
    c.trial_choice("compare", &label(&train, 0, "choose"))?;
    c.vision_candidates(&Query::default(), &Profile::default())?;
    let expected = c.trial_list()?;
    let dir = tempdir()?;
    let snapshot = c.snapshot("trials", dir.path())?;
    for json_only in [false, true] {
        if json_only {
            fs::remove_file(dir.path().join("catalog.sqlite"))?;
        }
        let index = tempdir()?;
        let media = tempdir()?;
        let mut restored = Catalog::restore(
            dir.path(),
            &snapshot.digest,
            index.path(),
            media.path(),
            json_only,
        )?;
        let actual = restored.trial_list()?;
        assert_eq!(expected, actual);
        assert_eq!(m, restored.trial_report(&t.trial_id, &Profile::default())?);
        assert!(
            restored
                .trial_choice("again", &label(&actual[0], 0, "skip"))
                .is_err()
        );
        assert!(open(&mut restored, "test", &[&a]).is_err());
    }
    Ok(())
}

#[test]
fn restoring_an_older_cutoff_does_not_reopen_independent_eligibility() -> Result<()> {
    let (_temp, mut c) = library()?;
    let a = ingest(&mut c, "old", &["a.jpg", "b.jpg"])?;
    let b = ingest(&mut c, "open", &["a.jpg", "b.jpg"])?;
    let t = open(&mut c, "dev", &[&b])?;
    let backup = tempdir()?;
    let snapshot = c.snapshot("cutoff", backup.path())?;
    c.trial_choice("complete", &label(&t, 0, "choose"))?;
    c.vision_candidates(&Query::default(), &Profile::default())?;
    for json_only in [false, true] {
        let index = tempdir()?;
        let media = tempdir()?;
        let mut restored = Catalog::restore(
            backup.path(),
            &snapshot.digest,
            index.path(),
            media.path(),
            json_only,
        )?;
        assert_eq!(restored.trial_list()?[0].state, "invalid");
        assert!(open(&mut restored, "train", &[&a]).is_err());
        assert!(restored.stats()?.exposure_seq > snapshot.exposure_seq);
        let fresh = ingest(&mut restored, "fresh", &["c.jpg", "d.jpg"])?;
        open(&mut restored, "dev", &[&fresh])?;
    }
    Ok(())
}

#[test]
fn labels_only_join_events_and_rating_does_not_erase_sealed_evidence() -> Result<()> {
    for split in ["dev", "train", "test"] {
        let (_temp, mut c) = library()?;
        let a = ingest(&mut c, "first", &["a.jpg", "b.jpg"])?;
        let b = ingest(&mut c, "second", &["a.jpg", "b.jpg"])?;
        let mut plan = TrialPlan {
            seq: c.change_seq()?,
            split: split.into(),
            groups: [&a, &b]
                .iter()
                .map(|row| row.iter().map(revision).collect())
                .collect(),
            events: vec![1],
        };
        assert!(c.trial_open("incomplete", &plan).is_err());
        plan.events.push(1);
        let t = c.trial_open("join", &plan)?;
        assert_eq!(t.groups[0].event_id, t.groups[1].event_id);
        let t = c.trial_choice("one", &label(&t, 0, "choose"))?;
        let t = c.trial_choice("two", &label(&t, 1, "choose"))?;
        c.apply_decision(
            "favorite",
            &[Change {
                asset_id: a[0].asset_id.clone(),
                asset_rev: a[0].asset_rev,
                decision_rev: a[0].decision_rev,
                action: "favorite".into(),
                rating: None,
            }],
        )?;
        assert_eq!(c.trial_list()?[0].state, "sealed");
        if split == "dev" {
            assert_eq!(c.trial_report(&t.trial_id, &Profile::default())?.events, 1);
        }
    }
    Ok(())
}

#[test]
fn changed_decision_before_first_report_rejects_stale_labels_and_analysis() -> Result<()> {
    let (_temp, mut c) = library()?;
    let a = ingest(&mut c, "review", &["a.jpg", "b.jpg"])?;
    let t = open(&mut c, "dev", &[&a])?;
    let t = c.trial_choice("answer", &label(&t, 0, "choose"))?;
    c.apply_decision(
        "review",
        &[Change {
            asset_id: a[0].asset_id.clone(),
            asset_rev: a[0].asset_rev,
            decision_rev: a[0].decision_rev,
            action: "reject".into(),
            rating: None,
        }],
    )?;
    assert_eq!(c.trial_list()?[0].state, "invalid");
    assert!(
        c.analysis_task(&revision(&a[0]), &Profile::default())
            .is_err()
    );
    assert!(c.trial_report(&t.trial_id, &Profile::default()).is_err());
    withdraw(&mut c, &t)?;
    Ok(())
}

#[test]
fn unsupported_and_unscored_members_stay_in_the_original_group() -> Result<()> {
    let (_temp, mut c) = library()?;
    let a = ingest(&mut c, "mixed", &["a.jpg", "b.mp4", "c.jpg"])?;
    assert!(open(&mut c, "dev", &[&a[..2], &a[1..]]).is_err());
    let t = open(&mut c, "dev", &[&a[..2], &a[2..]])?;
    assert!(t.groups[0].blocked);
    assert!(c.trial_choice("answer", &label(&t, 0, "choose")).is_err());
    let t = c.trial_choice("skip", &label(&t, 0, "skip"))?;
    let t = c.trial_choice("choice", &label(&t, 1, "choose"))?;
    let m = c.trial_report(&t.trial_id, &Profile::default())?;
    assert_eq!(m.skipped, 1);
    assert!(m.unscored > 0);
    assert_eq!(m.end_to_end_top1.total, 1);
    assert_eq!(m.end_to_end_top1.hits, 0);
    Ok(())
}

#[test]
fn linking_legacy_and_held_out_events_removes_the_model_and_blocks_retraining() -> Result<()> {
    let (_temp, mut c) = library()?;
    let a = ingest(&mut c, "train", &["a.jpg", "b.jpg"])?;
    let b = ingest(&mut c, "test", &["a.jpg", "b.jpg"])?;
    let p = Profile::default();
    for asset in &a {
        analyze(&mut c, asset, Some(&frame(90, 30)), &p)?;
    }
    edit(&mut c, "prefer", &a, Some(a[0].asset_id.clone()))?;
    let t = open(&mut c, "test", &[&b])?;
    c.trial_choice("test", &label(&t, 0, "choose"))?;
    let before = c.train_analysis("old", c.change_seq()?, &p)?;
    assert_eq!(before.training_events, 1);
    let bridge = [a[0].clone(), b[1].clone()];
    edit(&mut c, "merge", &bridge, None)?;
    assert_eq!(c.trial_list()?[0].state, "invalid");
    let after = c.train_analysis("new", c.change_seq()?, &p)?;
    assert_eq!(after.training_events, 0);
    assert!(edit(&mut c, "activate", &[], before.candidate_id).is_err());
    Ok(())
}

#[test]
fn video_without_capture_time_keeps_the_entire_batch_in_one_partition() -> Result<()> {
    let (_temp, mut c) = library()?;
    let a = ingest(&mut c, "mixed", &["only.mp4", "b.jpg", "c.jpg"])?;
    let t = open(&mut c, "test", &[&a[..1]])?;
    assert!(t.groups[0].blocked);
    c.trial_choice("skip", &label(&t, 0, "skip"))?;
    assert!(open(&mut c, "train", &[&a[1..]]).is_err());
    Ok(())
}

fn semantic_event(
    c: &mut Catalog,
    name: &str,
    features: &mut tidy_catalog::analysis::semantic::Features,
) -> Result<Vec<Asset>> {
    use tidy_catalog::analysis::semantic::Embedding;
    let a = ingest(
        c,
        name,
        &[
            "a.jpg", "b.jpg", "c.jpg", "d.jpg", "e.jpg", "f.jpg", "g.jpg", "h.jpg", "i.jpg",
            "j.jpg", "k.jpg",
        ],
    )?;
    analyze_semantic_frames(c, &a)?;
    for (i, item) in a.iter().enumerate() {
        // Scripted orthogonal descriptors. They are independent of the gold
        // labels and deliberately do not measure encoder accuracy.
        let mut vector = [0.; 384];
        vector[match i {
            4 => 1,
            10 => 2,
            _ => 0,
        }] = 1.;
        features.insert(
            item.members[0].file_id.clone(),
            Embedding::new(&"1".repeat(64), &vector)?,
        );
    }
    Ok(a)
}

fn analyze_semantic_frames(c: &mut Catalog, assets: &[Asset]) -> Result<()> {
    for (i, item) in assets.iter().enumerate() {
        analyze(
            c,
            item,
            Some(&frame(127, 25 - i as u8)),
            &Profile::default(),
        )?;
    }
    Ok(())
}

#[test]
fn semantic_comparison_cannot_refreeze_a_different_cpu_baseline() -> Result<()> {
    let (_temp, mut c) = library()?;
    let mut features = Default::default();
    let a = semantic_event(&mut c, "first", &mut features)?;
    let b = semantic_event(&mut c, "second", &mut features)?;
    let trial = open(&mut c, "dev", &[&a, &b])?;
    let trial = c.trial_choice(&id(), &label(&trial, 0, "choose"))?;
    let key = c.trial_choice(&id(), &label(&trial, 1, "choose"))?.trial_id;
    let baseline = c.trial_report(&key, &Profile::default())?;
    assert_eq!(baseline.unscored, 0);
    edit(&mut c, "clear", &[], None)?;
    analyze_semantic_frames(&mut c, &a)?;
    // One complete algorithm group would otherwise suffice to freeze all arms.
    assert_eq!(c.comparison_inputs(&key)?, vec![a]);
    let before = c.change_seq()?;
    let err = c.trial_comparison(&key, &features).unwrap_err();
    assert!(err.to_string().contains("补齐原试验的 CPU 分析"));
    assert!(c.saved_comparison(&key)?.is_none());
    assert_eq!(c.trial_report(&key, &Profile::default())?, baseline);
    assert_eq!(c.change_seq()?, before);
    analyze_semantic_frames(&mut c, &b)?;
    let result = c.trial_comparison(&key, &features)?;
    assert_eq!(result.baseline, baseline);
    assert_eq!(result.semantic_groups, 2);
    edit(&mut c, "clear", &[], None)?;
    assert_eq!(
        c.trial_comparison(&key, &Default::default())?.baseline,
        baseline
    );
    Ok(())
}

#[test]
fn cancelling_semantic_comparison_even_at_commit_preserves_a_retryable_trial() -> Result<()> {
    for consumed in [false, true] {
        let (_temp, mut c) = library()?;
        let mut features = Default::default();
        let assets = semantic_event(&mut c, "cancel", &mut features)?;
        let trial = open(&mut c, "dev", &[&assets])?;
        let key = trial.trial_id.clone();
        c.trial_choice(&id(), &label(&trial, 0, "choose"))?;
        if consumed {
            c.trial_report(&key, &Profile::default())?;
        }
        let before = c.change_seq()?;
        let state = if consumed { "consumed" } else { "sealed" };
        // Three setup checks, four arms including B, one algorithm group, pre-write
        // and pre-commit. The last cancellation comes after both INSERTs
        // (if the baseline is new) and the change_seq increment.
        let checkpoints = 10;
        for stop in 1..=checkpoints {
            let mut checks = 0;
            let result = c.trial_comparison_cancellable(&key, &features, || {
                checks += 1;
                anyhow::ensure!(checks != stop, "cancelled");
                Ok(())
            });
            assert_eq!(result.unwrap_err().to_string(), "cancelled");
            assert_eq!(checks, stop);
            assert_eq!(c.change_seq()?, before);
            assert!(c.saved_comparison(&key)?.is_none());
            assert_eq!(c.trial_list()?[0].state, state);
        }
        let mut checks = 0;
        let result = c.trial_comparison_cancellable(&key, &features, || {
            checks += 1;
            Ok(())
        })?;
        assert_eq!(checks, checkpoints);
        assert_eq!(c.change_seq()?, before + 1);
        assert!(c.saved_comparison(&key)?.is_some());
        assert_eq!(c.trial_report(&key, &Profile::default())?, result.baseline);
        assert_eq!(c.change_seq()?, before + 1);
    }
    Ok(())
}

#[test]
fn offline_semantic_ablation_uses_the_same_unassisted_frozen_events() -> Result<()> {
    let (_temp, mut c) = library()?;
    let mut features = Default::default();
    let mut groups = vec![];
    let gold = [0, 2, 3, 4, 10];
    for i in 0..gold.len() {
        groups.push(semantic_event(&mut c, &format!("dev-{i}"), &mut features)?);
    }
    let mut trial = open(
        &mut c,
        "dev",
        &groups.iter().map(Vec::as_slice).collect::<Vec<_>>(),
    )?;
    let key = trial.trial_id.clone();
    assert!(c.saved_comparison(&key).is_err());
    assert!(c.trial_comparison(&key, &features).is_err());
    for (i, winner) in gold.into_iter().enumerate() {
        let mut choice = label(&trial, i, "choose");
        let first = groups[i][winner].asset_id.clone();
        choice.first = Some(first.clone());
        choice.required = vec![first];
        trial = c.trial_choice(&id(), &choice)?;
    }
    // The manually pinned last frame must never change B, S or either L.
    edit(
        &mut c,
        "pin",
        &groups[0],
        Some(groups[0][10].asset_id.clone()),
    )?;
    let before = c.change_seq()?;
    assert!(c.saved_comparison(&key)?.is_none());
    assert!(c.trial_comparison(&key, &Default::default()).is_err());
    assert_eq!(before, c.change_seq()?);
    assert!(c.saved_comparison(&key)?.is_none());
    let result = c.trial_comparison(&key, &features)?;
    assert_eq!(c.change_seq()?, before + 1);
    assert_eq!(result.contracts, ["1".repeat(64)]);
    assert_eq!((result.semantic_groups, result.fallback_groups), (5, 0));
    assert!(!result.current_active);
    assert_eq!(result.model_key, None);
    assert_eq!(result.baseline, result.current);
    assert_eq!(result.baseline, c.trial_report(&key, &Profile::default())?);
    for (arm, metrics, hits) in [
        ("B", &result.baseline, [true, true, true, false, false]),
        ("S", &result.current, [true, true, true, false, false]),
        (
            "L-quality",
            &result.quality_pool,
            [true, true, false, true, false],
        ),
        (
            "L-explore",
            &result.explore_last,
            [true, false, false, true, true],
        ),
    ] {
        assert_eq!(
            (metrics.events, metrics.groups, metrics.unscored),
            (5, 5, 0)
        );
        assert_eq!(
            (
                metrics.compressed_hit_at_four.hits,
                metrics.compressed_hit_at_four.total
            ),
            (3, 5)
        );
        assert_eq!((metrics.required_missed, metrics.required), (2, 5));
        assert_eq!(
            (
                metrics.conditional_top1.hits,
                metrics.conditional_top1.total
            ),
            (1, 3)
        );
        assert_eq!(
            (metrics.end_to_end_top1.hits, metrics.end_to_end_top1.total),
            (1, 5)
        );
        assert_eq!(
            metrics
                .details
                .iter()
                .map(|d| d.hit.unwrap())
                .collect::<Vec<_>>(),
            hits
        );
        println!(
            "{arm}: Hit@4 {}/{}, required missed {}/{}, conditional {}/{}, Top1 {}/{}",
            metrics.hit_at_four.hits,
            metrics.hit_at_four.total,
            metrics.required_missed,
            metrics.required,
            metrics.conditional_top1.hits,
            metrics.conditional_top1.total,
            metrics.end_to_end_top1.hits,
            metrics.end_to_end_top1.total
        );
    }
    let frozen = serde_json::to_value(&result)?;
    assert_eq!(
        serde_json::to_value(c.trial_comparison(&key, &Default::default())?)?,
        frozen
    );
    assert_eq!(before + 1, c.change_seq()?);
    edit(&mut c, "clear", &[], None)?;
    assert_eq!(
        serde_json::to_value(c.saved_comparison(&key)?.unwrap())?,
        frozen
    );
    let backup = tempdir()?;
    let snap = c.snapshot("semantic", backup.path())?;
    for json_only in [false, true] {
        let index = tempdir()?;
        let media = tempdir()?;
        let restored = Catalog::restore(
            backup.path(),
            &snap.digest,
            index.path(),
            media.path(),
            json_only,
        )?;
        assert_eq!(
            serde_json::to_value(restored.saved_comparison(&key)?.unwrap())?,
            frozen
        );
    }
    withdraw(&mut c, &trial)?;
    assert!(c.saved_comparison(&key).is_err());
    assert!(c.trial_comparison(&key, &features).is_err());
    Ok(())
}

#[test]
fn active_s03_and_partial_semantic_fallback_are_recorded_after_p8() -> Result<()> {
    use tidy_catalog::analysis::semantic::{Strategy, diversify};
    let (_temp, mut c) = library()?;
    let p = Profile::default();
    for n in 0..5 {
        let pair = ingest(&mut c, &format!("rank-{n}"), &["a.jpg", "b.jpg"])?;
        analyze(&mut c, &pair[0], Some(&frame(50, 14)), &p)?;
        analyze(&mut c, &pair[1], Some(&frame(128, 49)), &p)?;
        edit(
            &mut c,
            if n < 3 { "prefer" } else { "blind_prefer" },
            &pair,
            Some(pair[0].asset_id.clone()),
        )?;
    }
    let query = Query::default();
    let initial = c.vision_candidates(&query, &p)?.groups.remove(0);
    let first = &initial.members[0].asset;
    let file = &first.members[0].file_id;
    let hash = c.file_digest(file)?;
    let cache_key = "2".repeat(64);
    let payload = "3".repeat(64);
    let generation = c.vision_clear_generation()?;
    let before = c.analysis_generation()?.1;
    let commit = |c: &Catalog, fence| {
        c.accept_vision_cache(file, &hash, &cache_key, &payload, fence, generation)
    };
    let accepted =
        |c: &Catalog| c.vision_cache_accepted(file, &hash, &cache_key, &payload, generation);
    commit(&c, before)?;
    let operation = id();
    let candidate = c.train_analysis(&operation, c.change_seq()?, &p)?;
    assert!(candidate.eligible);
    let trained = c.analysis_generation()?.1;
    assert_eq!(trained, before + 1);
    c.train_analysis(&operation, c.change_seq()?, &p)?;
    assert_eq!(trained, c.analysis_generation()?.1);
    assert!(commit(&c, before).is_err());
    assert!(accepted(&c)?);
    let pending = c.vision_candidates(&query, &p)?.groups.remove(0);
    assert_ne!(pending.snapshot_id, initial.snapshot_id);
    edit(&mut c, "activate", &[], candidate.candidate_id.clone())?;
    assert_eq!(trained + 1, c.analysis_generation()?.1);
    assert!(commit(&c, trained).is_err());
    assert!(accepted(&c)?);
    assert!(
        c.vision_swap(&query, &p, &pending.snapshot_id, &[revision(first)])
            .is_err()
    );
    let mut features = Default::default();
    let a = semantic_event(&mut c, "one", &mut features)?;
    let b = semantic_event(&mut c, "two", &mut features)?;
    let trial = open(&mut c, "dev", &[&a, &b])?;
    let mut choose = label(&trial, 0, "choose");
    choose.first = Some(a[10].asset_id.clone());
    let trial = c.trial_choice("one", &choose)?;
    let mut choose = label(&trial, 1, "choose");
    choose.first = Some(b[10].asset_id.clone());
    let trial = c.trial_choice("two", &choose)?;
    let id = trial.trial_id;
    let baseline = c.trial_report(&id, &p)?;
    // Ordinary decisions after P8 do not shrink the pool or relabel the gold.
    c.apply_decision(
        "star",
        &[Change {
            asset_id: a[0].asset_id.clone(),
            asset_rev: a[0].asset_rev,
            decision_rev: a[0].decision_rev,
            action: "favorite".into(),
            rating: None,
        }],
    )?;
    let exposure = c.stats()?.exposure_seq;
    features.remove(&b[5].members[0].file_id);
    let result = c.trial_comparison(&id, &features)?;
    assert_eq!(c.stats()?.exposure_seq, exposure);
    assert_eq!(result.baseline.compressed_hit_at_four.total, 2);
    assert_eq!(result.quality_pool.compressed_hit_at_four.total, 2);
    assert_eq!(result.current.details[1], result.quality_pool.details[1]);
    assert_eq!(result.current.details[1], result.explore_last.details[1]);
    assert_eq!((result.semantic_groups, result.fallback_groups), (1, 1));
    assert_eq!(result.model_key, candidate.candidate_id);
    assert!(result.current_active);
    assert_eq!(result.baseline, baseline);
    assert_eq!(result.current.end_to_end_top1.hits, 2);
    assert_eq!(result.baseline.end_to_end_top1.hits, 0);
    let mut page = c.vision_candidates(&query, &p)?;
    let projected = page
        .groups
        .iter_mut()
        .find(|g| g.candidates.contains(&a[0].asset_id))
        .unwrap();
    assert_eq!(projected.members[0].asset.asset_id, a[10].asset_id);
    assert_eq!(
        projected.members.last().unwrap().asset.asset_id,
        a[0].asset_id
    );
    // S03 prefers the last frame. Keep it and the technical best. The
    // fillers still come from the first *six technical* scores, not S03's top six.
    assert!(diversify(projected, &features, Strategy::QualityPool));
    let ids = |order: [usize; 4]| order.map(|i| a[i].asset_id.clone());
    assert_eq!(projected.candidates, ids([0, 10, 4, 5]));
    assert!(diversify(projected, &features, Strategy::ExploreLast));
    assert_eq!(projected.candidates, ids([0, 10, 4, 9]));
    assert_eq!(
        result.quality_pool.end_to_end_top1,
        result.current.end_to_end_top1
    );
    Ok(())
}

#[test]
fn semantic_inputs_use_scored_algorithm_groups_without_gold_or_manual_boundaries() -> Result<()> {
    let (_temp, mut c) = library()?;
    let mut features = Default::default();
    let a = semantic_event(&mut c, "one", &mut features)?;
    let tiny = ingest(
        &mut c,
        "tiny",
        &["a.jpg", "b.jpg", "c.jpg", "d.jpg", "e.jpg"],
    )?;
    for (i, item) in tiny.iter().enumerate() {
        analyze(
            &mut c,
            item,
            (i < 4).then(|| frame(127, 25)).as_ref(),
            &Profile::default(),
        )?;
    }
    let t = open(&mut c, "dev", &[&a[..5], &a[5..], &tiny])?;
    let key = t.trial_id.clone();
    assert!(c.comparison_inputs(&key).is_err());
    let t = c.trial_choice("1", &label(&t, 0, "skip"))?;
    let t = c.trial_choice("2", &label(&t, 1, "choose"))?;
    c.trial_choice("3", &label(&t, 2, "none"))?;
    assert!(c.comparison_inputs(&key).is_err());
    edit(&mut c, "split", &a, None)?;
    let baseline = c.trial_report(&key, &Profile::default())?;
    edit(&mut c, "pause", &[], None)?;
    assert!(c.comparison_inputs(&key).is_err());
    edit(&mut c, "resume", &[], None)?;
    let before = (c.stats()?.exposure_seq, c.change_seq()?);
    let inputs = c.comparison_inputs(&key)?;
    assert_eq!(inputs, vec![a]);
    assert_eq!(before, (c.stats()?.exposure_seq, c.change_seq()?));
    let result = c.trial_comparison(&key, &features)?;
    assert_eq!(result.baseline, baseline);
    assert_eq!(result.semantic_groups, 1);
    assert_eq!(result.quality_pool.skipped, 1);
    assert_eq!(result.quality_pool.no_qualified, 1);
    assert!(c.comparison_inputs(&key).is_err());
    Ok(())
}

#[test]
fn semantic_evaluation_never_unseals_test_or_uses_rejected_development_members() -> Result<()> {
    let (_temp, mut c) = library()?;
    let mut features = Default::default();
    for split in ["test", "dev"] {
        let a = semantic_event(&mut c, split, &mut features)?;
        let trial = open(&mut c, split, &[&a])?;
        let trial = c.trial_choice(&id(), &label(&trial, 0, "choose"))?;
        let key = trial.trial_id;
        if split == "dev" {
            c.trial_report(&key, &Profile::default())?;
            c.apply_decision(
                &id(),
                &[Change {
                    asset_id: a[0].asset_id.clone(),
                    asset_rev: a[0].asset_rev,
                    decision_rev: a[0].decision_rev,
                    action: "reject".into(),
                    rating: None,
                }],
            )?;
        } else {
            assert!(c.saved_comparison(&key).is_err());
        }
        let version = c.change_seq()?;
        assert!(c.comparison_inputs(&key).is_err());
        assert!(c.trial_comparison(&key, &features).is_err());
        assert_eq!(c.change_seq()?, version);
    }
    Ok(())
}
