//! All descriptors and examples here are synthetic. These are correctness
//! checks, not evidence of model quality or of a provider being available.
use super::*;
use crate::decisions::Change;
use std::{cell::Cell, fs};
use trials::{Trial, TrialChoice, TrialPlan};

fn sample(events: usize, pairs: usize, contract: Option<&str>) -> Dataset {
    let mut delta = vec![-1., 0., 0.];
    if contract.is_some() {
        delta = vec![0.; semantic::DIMENSIONS + 3];
        delta[3] = 2.;
    }
    Dataset {
        stats: Stats::counts(contract.is_some(), events, pairs, 0),
        dependencies: BTreeMap::new(),
        digest: digest(b"synthetic"),
        contract: contract.map(str::to_owned),
        pairs: (0..pairs)
            .map(|i| Pair {
                event: (i % events).to_string(),
                delta: delta.clone(),
            })
            .collect(),
    }
}

fn dev(event: &str, winner: usize) -> DevGroup {
    DevGroup {
        event: event.to_owned(),
        winner,
        members: vec![
            Input::new([0., 0.5, 0.5], None),
            Input::new([1., 0.5, 0.5], None),
        ],
    }
}

#[test]
fn grid_uses_only_dev_and_repeated_bursts_have_no_extra_weight() -> Result<()> {
    let mut data = sample(30, 100, None);
    let mut missing = dev("missing", 0);
    missing.members[0] = None;
    let groups = [dev("x", 0), dev("x", 0), dev("x", 1), dev("y", 0), missing];
    let model = fit(&data, &groups, &|| false)?;
    assert_eq!(model.lambda, 0.1);
    assert_eq!(
        (model.dev_groups, model.dev_events, model.dev_missing),
        (4, 2, 1)
    );
    assert!((model.dev_error - 1. / 6.).abs() < 1e-12);
    assert!(model.weights[0] < 0.);
    assert_eq!(&model.weights[1..], &[0.3, 0.1]);
    assert!(model.valid());
    let mut restored: Model = serde_json::from_slice(&serde_json::to_vec(&model)?)?;
    assert!(restored.valid());
    assert_eq!(restored.weights, model.weights);
    restored.weights[1] += 0.001;
    assert!(!restored.valid());
    assert_eq!(
        fit(&data, &groups, &|| false)?.model_digest,
        model.model_digest
    );
    assert_eq!(fit(&data, &[dev("z", 1)], &|| false)?.lambda, 1.);
    // Fifteen events prefer one direction and fifteen prefer the reverse.
    // Give a single event 70 extra votes. Event normalization keeps the
    // optimum fixed even though most of the individual labels are now one way.
    for (i, pair) in data.pairs.iter_mut().enumerate() {
        pair.event = i.min(29).to_string();
        if i >= 15 {
            pair.delta[0] = 1.;
        }
    }
    let balanced = fit(&data, &groups, &|| false)?;
    for pair in &mut data.pairs[30..] {
        pair.event = "0".into();
        pair.delta[0] = -1.;
    }
    let opposite = fit(&data, &groups, &|| false)?;
    assert!((balanced.weights[0] - opposite.weights[0]).abs() < 1e-9);
    Ok(())
}

#[test]
fn both_thresholds_and_a_scorable_development_group_are_required() {
    for (n, k) in [(29, 100), (30, 99)] {
        assert!(fit(&sample(n, k, None), &[dev("d", 0)], &|| false).is_err());
    }
    let data = sample(30, 100, None);
    assert!(fit(&data, &[], &|| false).is_err());
    let mut missing = dev("z", 0);
    missing.members[1] = None;
    assert!(fit(&data, &[missing], &|| false).is_err());
    let ticks = Cell::new(0);
    let cancelled = || {
        ticks.set(ticks.get() + 1);
        ticks.get() >= 3
    };
    assert!(fit(&data, &[dev("d", 0)], &cancelled).is_err());
    assert_eq!(ticks.get(), 3);
    assert!(Input::new([0., f64::NAN, 0.], None).is_none());
    assert!(Input::new([1., -0.02, 0.], None).is_none());
}

fn embedding(contract: &str, x: f32) -> Result<Embedding> {
    let mut values = [0.; semantic::DIMENSIONS];
    values[0] = x;
    Embedding::new(contract, &values)
}

#[test]
fn semantic_branch_never_uses_mixed_or_imputed_features() -> Result<()> {
    let hash = digest(b"contract");
    let plus = embedding(&hash, 1.)?;
    let minus = embedding(&hash, -1.)?;
    let other = embedding(&digest(b"other"), 1.)?;
    let dev = |vector: &Embedding| DevGroup {
        event: "dev".into(),
        winner: 0,
        members: vec![
            Input::new([0.5; 3], Some(vector)),
            Input::new([0.5; 3], Some(&minus)),
        ],
    };
    for (n, k) in [(99, 500), (100, 499)] {
        assert!(fit(&sample(n, k, Some(&hash)), &[dev(&plus)], &|| false).is_err());
    }
    let data = sample(100, 500, Some(&hash));
    assert!(fit(&data, &[dev(&other)], &|| false).is_err());
    let model = fit(&data, &[dev(&plus)], &|| false)?;
    assert_eq!(model.weights.len(), 387);
    assert_eq!(&model.weights[..3], &[0.6, 0.3, 0.1]);
    assert!(model.weights[3] > 0.);
    assert_eq!(model.score([0.5; 3], None), None);
    assert_eq!(model.score([0.5; 3], Some(&other)), None);
    assert!(model.score([0.5; 3], Some(&plus)) > model.score([0.5; 3], Some(&minus)));
    assert_eq!(model.score([1.; 3], Some(&plus)), Some(100.));
    assert_eq!(model.score([0.; 3], Some(&minus)), Some(0.));
    Ok(())
}

fn temp() -> Result<tempfile::TempDir> {
    Ok(tempfile::tempdir_in(dunce::canonicalize(
        std::env::temp_dir(),
    )?)?)
}

fn batch(c: &mut Catalog, label: &str) -> Result<Vec<Asset>> {
    let source = temp()?;
    for i in 0..4 {
        fs::write(
            source.path().join(format!("{label}{i}.jpg")),
            format!("{label}-{i}"),
        )?;
    }
    let batch = c
        .inventory_source(&id(), source.path(), &Default::default())?
        .batch_id;
    c.start_import(&id(), &batch, source.path())?;
    c.assemble(&batch)?;
    Ok(c.matching(&Query::default())?
        .into_iter()
        .filter(|a| a.members[0].name.starts_with(label))
        .collect())
}

fn revision(a: &Asset) -> Revision {
    Revision {
        asset_id: a.asset_id.clone(),
        asset_rev: a.asset_rev,
        decision_rev: a.decision_rev,
    }
}

fn open(c: &mut Catalog, split: &str, assets: &[Asset]) -> Result<Trial> {
    c.trial_open(
        &id(),
        &TrialPlan {
            seq: c.change_seq()?,
            split: split.into(),
            events: vec![],
            groups: assets
                .windows(2)
                .map(|g| g.iter().map(revision).collect())
                .collect(),
        },
    )
}

fn answer(c: &mut Catalog, t: &Trial, index: usize, first: Option<&Asset>) -> Result<Trial> {
    c.trial_choice(
        &id(),
        &TrialChoice {
            trial_id: t.trial_id.clone(),
            seq: c.change_seq()?,
            group_id: t.groups[index].group_id.clone(),
            action: if first.is_some() { "choose" } else { "skip" }.into(),
            first: first.map(|a| a.asset_id.clone()),
            ..Default::default()
        },
    )
}

fn dataset(c: &Catalog, features: Option<&Features>) -> Result<Dataset> {
    let graph = trials::Events::collect(&c.conn, &[])?;
    collect(&c.conn, &graph, &Profile::default(), features)
}

#[test]
fn training_extracts_only_sealed_eligible_pairs_and_keeps_original_cutoff() -> Result<()> {
    let index = temp()?;
    let media = temp()?;
    let mut c = Catalog::create(index.path(), media.path())?;
    let a = batch(&mut c, "train")?;
    let b = batch(&mut c, "test")?;
    let profile = Profile::default();
    let test = open(&mut c, "test", &b[..2])?;
    answer(&mut c, &test, 0, Some(&b[0]))?;
    let test_ref = evaluation::ReferenceGroup {
        group_id: test.groups[0].group_id.clone(),
        event_id: test.groups[0].event_id.clone(),
        first: Some(b[0].asset_id.clone()),
        members: b[..2].iter().map(|a| a.asset_id.clone()).collect(),
        ..Default::default()
    };
    assert!(dev_groups(&c.conn, &profile, None, &[test_ref]).is_err());
    let t = open(&mut c, "train", &a)?;
    let t = answer(&mut c, &t, 0, Some(&a[0]))?;
    let t = answer(&mut c, &t, 1, Some(&a[1]))?;
    assert!(training_assets(&c.conn, &trials::Events::collect(&c.conn, &[])?)?.is_empty());
    let t = answer(&mut c, &t, 2, None)?;
    let targets = training_assets(&c.conn, &trials::Events::collect(&c.conn, &[])?)?;
    assert_eq!(targets.len(), 3);
    assert!(!targets.iter().any(|x| x.asset_id == a[3].asset_id));
    assert_eq!(dataset(&c, None)?.stats, Stats::counts(false, 0, 0, 2));
    for (i, asset) in a[..2].iter().enumerate() {
        let task = c.analysis_task(&revision(asset), &profile)?.unwrap();
        let frame = Frame {
            width: 32,
            height: 32,
            orientation: 1,
            device: None,
            embedding: vec![],
            luma: (0..1024)
                .map(|n| if n % 2 == 0 { 20 } else { 180 + 50 * i as u8 })
                .collect(),
        };
        c.finish_analysis(&task, Some(&frame))?;
    }
    let data = dataset(&c, None)?;
    assert_eq!(data.stats, Stats::counts(false, 1, 1, 1));
    assert_eq!((data.stats.need_events, data.stats.need_pairs), (29, 99));
    assert_eq!(
        data.dependencies,
        BTreeMap::from([(t.trial_id.clone(), t.seq)])
    );
    let update = answer(&mut c, &t, 0, Some(&a[1]))?;
    let updated = dataset(&c, None)?;
    assert_ne!(updated.digest, data.digest);
    assert_eq!(updated.pairs.len(), 1);
    for (x, y) in data.pairs[0].delta.iter().zip(&updated.pairs[0].delta) {
        assert_eq!(*x, -y);
    }
    let mut features = Features::new();
    let contract = digest(b"cpu");
    features.insert(primary(&a[0]).unwrap().into(), embedding(&contract, 1.)?);
    assert_eq!(
        dataset(&c, Some(&features))?.stats,
        Stats::counts(true, 0, 0, 2)
    );
    features.insert(
        primary(&a[1]).unwrap().into(),
        embedding(&digest(b"gpu"), -1.)?,
    );
    assert!(dataset(&c, Some(&features)).is_err());
    features.insert(primary(&a[1]).unwrap().into(), embedding(&contract, -1.)?);
    let semantic = dataset(&c, Some(&features))?;
    assert_eq!(semantic.stats, Stats::counts(true, 1, 1, 1));
    assert_eq!(semantic.pairs[0].delta[3], -2.);
    c.suggestions(&Query::default(), &profile)?;
    assert!(answer(&mut c, &update, 0, Some(&a[0])).is_err());
    c.apply_decision(
        &id(),
        &[Change {
            asset_id: a[0].asset_id.clone(),
            asset_rev: a[0].asset_rev,
            decision_rev: a[0].decision_rev,
            action: "favorite".into(),
            rating: None,
        }],
    )?;
    assert_eq!(updated.digest, dataset(&c, None)?.digest);
    c.review_analysis(
        &id(),
        &AnalysisEdit {
            action: "merge".into(),
            seq: c.change_seq()?,
            revisions: vec![revision(&a[1]), revision(&b[0])],
            choice: None,
            elapsed_ms: None,
        },
    )?;
    assert!(dataset(&c, None)?.dependencies.is_empty());
    Ok(())
}
