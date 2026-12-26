//! Synthetic evidence for the local privacy, activation and recovery boundaries.
//! The intentionally separable labels do not measure quality on personal photos.
mod common;

use anyhow::Result;
use common::tempdir;
use rusqlite::{Connection, params};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::fs;
use tempfile::TempDir;
use tidy_catalog::{
    Catalog,
    analysis::{
        AnalysisEdit, Profile,
        preference::{Gate, Run, Status},
        semantic::{DIMENSIONS, Embedding, Features},
        trials::{Trial, TrialChoice, TrialPlan},
    },
    decisions::{Change, Query, Revision},
    id,
};

// Seed only synthetic managed bytes, capture metadata and decoded statistics.
// All group allocation, blinding, sealing and ranking use the public API.
struct Fixture {
    index: TempDir,
    media: TempDir,
}

impl Fixture {
    fn new(semantic: bool) -> Result<Self> {
        let f = Self {
            index: tempdir()?,
            media: tempdir()?,
        };
        let c = Catalog::create(f.index.path(), f.media.path())?;
        let root = c.root_id().to_owned();
        drop(c);
        fs::create_dir_all(f.media.path().join("Originals"))?;
        let mut db = Connection::open(f.index.path().join("catalog.sqlite"))?;
        let tx = db.transaction()?;
        let profile = Profile::default();
        for (prefix, groups, width) in [
            ("train", 100, if semantic { 4 } else { 2 }),
            ("dev", 1, 5),
            ("test", 100, 5),
            ("extra", 1, 2),
            ("control", 1, 2),
        ] {
            for g in 0..groups {
                let batch = format!("{prefix}-{g}");
                tx.execute("INSERT INTO imports VALUES(?,'synthetic',?,'hash','complete','complete',CURRENT_TIMESTAMP)",params![batch,batch])?;
                for i in 0..width {
                    let key = format!("{batch}-{i}");
                    let sha = hex::encode(Sha256::digest(key.as_bytes()));
                    let path = format!("Originals/{key}.jpg");
                    fs::write(f.media.path().join(&path), &key)?;
                    let capture = json!([{"file_id":key,"meta":{"source":"FileModified"}}]);
                    // One unknown-time batch is one event. Same device and
                    // scene in each group, with one less sharp explicit winner.
                    // In the semantic arm all technical training deltas are
                    // zero. Only the additional descriptor can flip a test win.
                    let sharpness = if semantic && prefix == "train" {
                        0.5
                    } else if i == 0 {
                        0.0
                    } else {
                        1.0
                    };
                    let visual = json!({
                        "device":batch,"width":32,"height":32,"orientation":1,
                        "difference":0,"average":0,"blocks":vec![128;72],
                        "factors":[sharpness,0.5,0.5],
                        "embedding":[],"reason":"synthetic"
                    });
                    tx.execute(
                        "INSERT INTO files VALUES(?,?,?)",
                        params![key, sha, key.len()],
                    )?;
                    tx.execute(
                        "INSERT INTO locations VALUES(?,?,?,?,'healthy',CURRENT_TIMESTAMP)",
                        params![key, root, path, path.to_lowercase()],
                    )?;
                    tx.execute("INSERT INTO import_items VALUES(?,?,'',?,'photo',?,NULL,NULL,'hash',0,'copied',NULL,?)",params![key,batch,path,key.len(),key])?;
                    tx.execute(
                        "INSERT INTO assets VALUES(?,1,'complete','','{}',0)",
                        [&key],
                    )?;
                    tx.execute(
                        "INSERT INTO asset_versions VALUES(?,1,?,?,'complete',0)",
                        params![key, sha, capture.to_string()],
                    )?;
                    tx.execute(
                        "INSERT INTO asset_members VALUES(?,1,'photo',0,?,1,?,'jpg','')",
                        params![key, key, format!("{key}.jpg")],
                    )?;
                    tx.execute(
                        "INSERT INTO decisions(asset_id,asset_rev,change_seq) VALUES(?,1,0)",
                        [&key],
                    )?;
                    tx.execute(
                        "INSERT INTO analysis_cache VALUES(?,?,?,?,?,NULL)",
                        params![
                            key,
                            sha,
                            profile.model_id,
                            profile.preprocessing_rev,
                            visual.to_string()
                        ],
                    )?;
                }
            }
        }
        tx.commit()?;
        Ok(f)
    }
    fn open(&self) -> Result<Catalog> {
        Catalog::open(self.index.path(), self.media.path())
    }
}

fn group(prefix: &str, g: usize, width: usize) -> Vec<Revision> {
    (0..width)
        .map(|i| Revision {
            asset_id: format!("{prefix}-{g}-{i}"),
            asset_rev: 1,
            decision_rev: 0,
        })
        .collect()
}

fn seal(c: &mut Catalog, prefix: &str, split: &str, n: usize, width: usize) -> Result<Trial> {
    let mut t = c.trial_open(
        &id(),
        &TrialPlan {
            seq: c.change_seq()?,
            split: split.into(),
            groups: (0..n).map(|g| group(prefix, g, width)).collect(),
            events: (0..n).map(|i| (i % 30 + 1) as u8).collect(),
        },
    )?;
    for i in 0..n {
        t = c.trial_choice(
            &id(),
            &TrialChoice {
                seq: t.seq,
                trial_id: t.trial_id.clone(),
                group_id: t.groups[i].group_id.clone(),
                action: "choose".into(),
                first: Some(format!("{prefix}-{i}-0")),
                ..Default::default()
            },
        )?;
    }
    assert_eq!(t.state, "sealed");
    Ok(t)
}

fn gate(seq: i64, record: &Run) -> Gate {
    Gate {
        seq,
        model_key: record.model_key.clone(),
        report_digest: record.report_digest.clone(),
    }
}

fn candidate(s: &Status) -> Gate {
    gate(s.seq, s.candidate.as_ref().unwrap())
}

fn edit(
    c: &mut Catalog,
    action: &str,
    revisions: Vec<Revision>,
    choice: Option<&str>,
) -> Result<()> {
    c.review_analysis(
        &id(),
        &AnalysisEdit {
            action: action.into(),
            seq: c.change_seq()?,
            revisions,
            choice: choice.map(str::to_owned),
            elapsed_ms: None,
        },
    )?;
    Ok(())
}

fn verify_pin(c: &Catalog) -> Result<()> {
    let views = c.suggestions(
        &Query {
            filter: "select".into(),
            ..Default::default()
        },
        &Profile::default(),
    )?;
    assert_eq!(views.groups.len(), 1);
    assert!(views.groups[0].manual);
    assert_eq!(views.groups[0].representative, "control-0-1");
    assert_eq!(views.groups[0].members.len(), 2);
    Ok(())
}

#[test]
fn test_once_then_manual_activation_is_bound_to_the_frozen_report() -> Result<()> {
    let fixture = Fixture::new(false)?;
    let mut c = fixture.open()?;
    let control = group("control", 0, 2);
    edit(&mut c, "pin", control.clone(), Some("control-0-1"))?;
    let changes = control
        .into_iter()
        .map(|r| Change {
            asset_id: r.asset_id,
            asset_rev: 1,
            decision_rev: 0,
            action: "toggle_select".into(),
            rating: None,
        })
        .collect::<Vec<_>>();
    c.apply_decision("manual-select", &changes)?;
    verify_pin(&c)?;
    let before = c.matching(&Query::default())?;
    let train = seal(&mut c, "train", "train", 100, 2)?;
    seal(&mut c, "dev", "dev", 1, 5)?;
    let test = seal(&mut c, "test", "test", 100, 5)?;
    let status = c.preference_status()?;
    assert_eq!((status.training.events, status.training.pairs), (30, 100));
    assert_eq!(
        (
            status.test_events,
            status.test_groups,
            status.compressed_groups
        ),
        (30, 100, 100)
    );
    assert_eq!(c.preference_inputs(false)?.len(), 205);
    assert_eq!(c.preference_inputs(true)?.len(), 500);
    assert!(c.preference_fit(status.seq, None, || true).is_err());
    assert!(c.preference_status()?.candidate.is_none());
    // A still-current view alone cannot authorize a report whose explicit
    // training vote was replaced, even when all asset revisions are intact.
    let superseded = candidate(&c.preference_fit(status.seq, None, || false)?);
    let train = c.trial_choice(
        "correction",
        &TrialChoice {
            trial_id: train.trial_id.clone(),
            seq: c.change_seq()?,
            group_id: train.groups[0].group_id.clone(),
            action: "choose".into(),
            first: Some("train-0-1".into()),
            ..Default::default()
        },
    )?;
    assert!(c.preference_status()?.candidate.is_none());
    assert!(
        c.preference_test(
            &Gate {
                seq: train.seq,
                ..superseded
            },
            None,
            || false
        )
        .is_err()
    );
    // Once registered, replacing any sealed holdout answer requires a new
    // candidate, even when the user subsequently restores the old answer.
    let old = candidate(&c.preference_fit(train.seq, None, || false)?);
    for winner in ["test-0-1", "test-0-0"] {
        c.trial_choice(
            &id(),
            &TrialChoice {
                seq: c.change_seq()?,
                trial_id: test.trial_id.clone(),
                group_id: test.groups[0].group_id.clone(),
                first: Some(winner.into()),
                action: "choose".into(),
                ..Default::default()
            },
        )?;
        assert!(c.preference_status()?.candidate.is_none());
    }
    assert!(
        c.preference_test(
            &Gate {
                seq: c.change_seq()?,
                ..old
            },
            None,
            || false
        )
        .is_err()
    );
    let preview = c.preference_fit(c.change_seq()?, None, || false)?;
    let draft = candidate(&preview);
    assert!(preview.active.is_none());
    assert!(!preview.candidate.as_ref().unwrap().eligible);
    assert!(c.preference_activate("early", &draft).is_err());
    assert!(c.preference_test(&draft, None, || true).is_err());
    assert_eq!(c.preference_status()?.test_groups, 100);
    // An offline copy cannot see later use of these labels on the source.
    // It must not offer a second unsealing even when restored before the run.
    {
        let backup = tempdir()?;
        let snap = c.snapshot("before-unseal", backup.path())?;
        let index = tempdir()?;
        let media = tempdir()?;
        let restored = Catalog::restore(
            backup.path(),
            &snap.digest,
            index.path(),
            media.path(),
            false,
        )?;
        let status = restored.preference_status()?;
        assert_eq!(status.test_groups, 0);
        assert!(status.candidate.is_none());
        assert!(restored.preference_inputs(true)?.is_empty());
        let trials = restored.trial_list()?;
        assert!(
            trials
                .iter()
                .any(|t| t.trial_id == test.trial_id && t.state == "invalid")
        );
    }
    let final_report = c.preference_test(&draft, None, || false)?;
    let ready = candidate(&final_report);
    let run = final_report.candidate.as_ref().unwrap();
    let report = run.test.as_ref().unwrap();
    assert!(run.eligible, "{:?}", report.reasons);
    assert_eq!(report.paired.gain, Some(1.0));
    assert_eq!(report.personal.compressed_hit_at_four.hits, 100);
    assert_eq!(final_report.test_groups, 0);
    assert_eq!(final_report.source, "fixed");
    assert_eq!(ready.model_key, draft.model_key);
    assert_ne!(ready.report_digest, draft.report_digest);
    assert!(c.preference_test(&ready, None, || false).is_err());
    assert!(
        c.preference_activate(
            "wrong-digest",
            &Gate {
                seq: ready.seq,
                ..draft
            }
        )
        .is_err()
    );
    assert!(edit(&mut c, "activate", vec![], Some(&ready.model_key)).is_err());
    let on = c.preference_activate("switch", &ready)?;
    assert_eq!(on.source, "technical");
    assert_eq!(c.preference_activate("switch", &ready)?.seq, on.seq);
    assert!(on.candidate.is_none());
    assert_eq!(on.active.as_ref().unwrap().model_key, ready.model_key);
    drop(c);
    let mut c = fixture.open()?;
    assert_eq!(c.preference_status()?.source, "technical");
    verify_pin(&c)?;
    let scored =
        c.vision_selection(&Query::default(), &Profile::default(), &group("test", 0, 5))?;
    assert_eq!(scored[0].members[0].asset.asset_id, "test-0-0");
    assert_eq!(scored[0].members[0].selection.as_deref(), Some("个人首选"));

    let backup = tempdir()?;
    let snapshot = c.snapshot("with-model", backup.path())?;
    let index = tempdir()?;
    let media = tempdir()?;
    let mut restored = Catalog::restore(
        backup.path(),
        &snapshot.digest,
        index.path(),
        media.path(),
        true,
    )?;
    let clean = restored.preference_status()?;
    assert_eq!(clean.source, "fixed");
    assert!(clean.candidate.is_none() && clean.active.is_none());
    assert_eq!(clean.test_groups, 0);
    assert!(
        restored
            .preference_activate(
                "switch",
                &Gate {
                    seq: clean.seq,
                    ..ready.clone()
                }
            )
            .is_err()
    );
    assert_eq!(restored.matching(&Query::default())?, before);
    verify_pin(&restored)?;

    seal(&mut c, "extra", "train", 1, 2)?;
    let newer = c.preference_status()?;
    assert!(newer.active.as_ref().unwrap().update_available);
    let retrained = c.preference_fit(newer.seq, None, || false)?;
    assert_eq!(
        retrained.active.as_ref().unwrap().model_key,
        ready.model_key
    );
    assert_eq!(retrained.candidate.as_ref().unwrap().baseline, "technical");
    assert!(
        c.preference_test(&candidate(&retrained), None, || false)
            .is_err()
    );
    let rollback = gate(retrained.seq, retrained.active.as_ref().unwrap());
    let off = c.preference_rollback("rollback", &rollback)?;
    assert_eq!(off.source, "fixed");
    assert!(off.active.is_none());
    assert_eq!(c.preference_activate("switch", &ready)?.source, "fixed");
    assert!(
        c.preference_activate(
            "again",
            &Gate {
                seq: off.seq,
                ..ready
            }
        )
        .is_err()
    );
    let scored =
        c.vision_selection(&Query::default(), &Profile::default(), &group("test", 0, 5))?;
    assert_ne!(scored[0].members[0].asset.asset_id, "test-0-0");
    edit(&mut c, "clear", vec![], None)?;
    let cleared = c.preference_status()?;
    assert!(cleared.candidate.is_none() && cleared.active.is_none());
    assert_eq!(cleared.training.missing_pairs, 101);
    let forgotten = c.preference_forget("forget", cleared.seq)?;
    assert_eq!(forgotten.training.missing_pairs, 0);
    assert_eq!(forgotten.source, "fixed");
    let trials = c.trial_list()?;
    for t in [test, train] {
        assert!(
            trials
                .iter()
                .any(|row| row.trial_id == t.trial_id && row.state == "withdrawn")
        );
    }
    assert_eq!(c.matching(&Query::default())?, before);
    verify_pin(&c)?;
    Ok(())
}

// Five independent trials, each with 20 distinct events. Within each event
// two similar positive and two negative examples also include one neutral pair.
fn semantic_training(c: &mut Catalog) -> Result<()> {
    for block in 0..5 {
        let mut groups = vec![];
        let mut winners = vec![];
        for event in block * 20..block * 20 + 20 {
            let members = group("train", event, 4);
            for (a, b) in [(0, 2), (0, 3), (1, 2), (1, 3), (0, 1)] {
                groups.push(vec![members[a].clone(), members[b].clone()]);
                winners.push(members[a].asset_id.clone());
            }
        }
        let mut trial = c.trial_open(
            &id(),
            &TrialPlan {
                seq: c.change_seq()?,
                split: "train".into(),
                groups,
                events: vec![],
            },
        )?;
        for (i, winner) in winners.into_iter().enumerate() {
            trial = c.trial_choice(
                &id(),
                &TrialChoice {
                    seq: trial.seq,
                    trial_id: trial.trial_id.clone(),
                    group_id: trial.groups[i].group_id.clone(),
                    action: "choose".into(),
                    first: Some(winner),
                    ..Default::default()
                },
            )?;
        }
        assert_eq!(trial.state, "sealed");
    }
    Ok(())
}

// Descriptors are constructed from the synthetic file keys alone. No call
// fetches either test answers or the evaluator's preferred ordering.
fn descriptors(c: &Catalog, test: bool, contract: &str) -> Result<Features> {
    let mut features = Features::new();
    for asset in c.preference_inputs(test)? {
        let key = &asset.members[0].file_id;
        let mut vector = [0.; DIMENSIONS];
        let positive = key.ends_with("-0") || (key.starts_with("train-") && key.ends_with("-1"));
        vector[15] = if positive { 1. } else { -1. };
        features.insert(key.clone(), Embedding::new(contract, &vector)?);
    }
    Ok(features)
}

#[test]
fn semantic_gain_requires_same_contract_and_protected_evidence() -> Result<()> {
    let fixture = Fixture::new(true)?;
    let mut c = fixture.open()?;
    semantic_training(&mut c)?;
    seal(&mut c, "dev", "dev", 1, 5)?;
    seal(&mut c, "test", "test", 100, 5)?;
    let status = c.preference_status()?;
    assert_eq!((status.training.events, status.training.pairs), (100, 500));
    let contract = "b".repeat(64);
    let other = "c".repeat(64);
    let dev = descriptors(&c, false, &contract)?;
    let test = descriptors(&c, true, &contract)?;
    let replaced = descriptors(&c, true, &other)?;
    // A changed development descriptor during fitting must not be accepted
    // even if the provider, training features and library seq all match.
    let pending = c
        .preference_prepare(status.seq, Some(&dev))?
        .fit(|| false)?;
    let mut changed = dev.clone();
    changed.insert("dev-0-0".into(), dev["dev-0-1"].clone());
    assert!(
        c.preference_finish(pending, Some(&changed), || false)
            .is_err()
    );
    assert!(c.preference_status()?.candidate.is_none());

    let draft = c.preference_fit(status.seq, Some(&dev), || false)?;
    let run = draft.candidate.as_ref().unwrap();
    assert_eq!(run.branch, "semantic");
    assert_eq!((run.stats.events, run.stats.pairs), (100, 500));
    assert_eq!(run.dev.vs_technical.as_ref().unwrap().gain, Some(1.));
    let gate = candidate(&draft);
    assert!(c.preference_test(&gate, None, || false).is_err());
    assert!(c.preference_test(&gate, Some(&replaced), || false).is_err());
    assert_eq!(c.preference_status()?.test_groups, 100);
    let checked = c.preference_test(&gate, Some(&test), || false)?;
    let run = checked.candidate.as_ref().unwrap();
    let report = run.test.as_ref().unwrap();
    assert!(run.eligible, "{:?}", report.reasons);
    let improvement = report.vs_technical.as_ref().unwrap();
    assert_eq!(improvement.events, 30);
    assert_eq!(improvement.lower, Some(1.));
    assert_eq!(report.personal.fallbacks, 0);
    assert_eq!(checked.source, "fixed");
    let ready = candidate(&checked);
    let active = c.preference_activate("use-semantic", &ready)?;
    assert_eq!(active.source, "semantic");
    assert_eq!(c.preference_contract()?, Some(contract));
    let mut view = c
        .vision_selection(&Query::default(), &Profile::default(), &group("test", 0, 5))?
        .remove(0);
    assert_ne!(view.members[0].asset.asset_id, "test-0-0");
    let original = serde_json::to_value(&view)?;
    assert!(!c.preference_project(&mut view, &replaced)?);
    let mut partial = test.clone();
    partial.remove("test-0-2");
    assert!(!c.preference_project(&mut view, &partial)?);
    assert_eq!(serde_json::to_value(&view)?, original);
    assert!(c.preference_project(&mut view, &test)?);
    assert_eq!(view.members[0].asset.asset_id, "test-0-0");
    assert_eq!(view.members[0].selection.as_deref(), Some("个人首选"));

    // A fabricated projection can name an asset from an open blind trial
    // even though a real visible candidate page could never include it.
    let blind = c.trial_open(
        &id(),
        &TrialPlan {
            seq: c.change_seq()?,
            split: "train".into(),
            groups: vec![group("control", 0, 2)],
            events: vec![],
        },
    )?;
    let mut forged = view.clone();
    forged.members[0].asset = c.asset("control-0-0")?;
    let mut forged_features = test.clone();
    forged_features.insert("control-0-0".into(), test["test-0-0"].clone());
    assert!(c.preference_project(&mut forged, &forged_features).is_err());
    // The refused projection was not displayed; this independent trial can
    // still be completed, corrected and withdrawn without retiring the model.
    for winner in ["control-0-0", "control-0-1"] {
        c.trial_choice(
            &id(),
            &TrialChoice {
                seq: c.change_seq()?,
                trial_id: blind.trial_id.clone(),
                group_id: blind.groups[0].group_id.clone(),
                action: "choose".into(),
                first: Some(winner.into()),
                ..Default::default()
            },
        )?;
        assert_eq!(
            c.preference_status()?.active.unwrap().model_key,
            ready.model_key
        );
    }
    c.trial_choice(
        &id(),
        &TrialChoice {
            seq: c.change_seq()?,
            trial_id: blind.trial_id,
            action: "withdraw".into(),
            ..Default::default()
        },
    )?;
    assert_eq!(
        c.preference_status()?.active.unwrap().model_key,
        ready.model_key
    );
    c.apply_decision(
        "dev-later-rejected",
        &[Change {
            asset_id: "dev-0-0".into(),
            asset_rev: 1,
            decision_rev: 0,
            action: "reject".into(),
            rating: None,
        }],
    )?;
    assert_eq!(c.asset("dev-0-0")?.decision, "reject");
    assert_eq!(
        c.preference_status()?.active.unwrap().model_key,
        ready.model_key
    );
    // A subsequent technical challenger still needs correctly versioned
    // features for its primary comparator, the current semantic model.
    let pending = c.preference_prepare(c.change_seq()?, None)?.fit(|| false)?;
    let next = c.preference_finish(pending, Some(&dev), || false)?;
    assert_eq!(next.source, "semantic");
    let challenger = next.candidate.unwrap();
    assert_eq!(challenger.branch, "technical");
    assert_eq!(challenger.baseline, "semantic");
    assert!(challenger.dev.vs_technical.is_none());
    assert_eq!(challenger.dev.paired.gain, Some(-1.));
    Ok(())
}
