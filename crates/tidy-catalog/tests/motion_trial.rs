mod common;
use anyhow::Result;
use common::tempdir;
use tidy_catalog::{
    Catalog,
    analysis::{
        Profile,
        trials::{TrialChoice, TrialPlan},
    },
    decisions::{Query, Revision},
    id,
};

#[test]
fn same_cover_motion_gold_stays_out_of_static_training_and_reports() -> Result<()> {
    let index = tempdir()?;
    let media = tempdir()?;
    let source = tempdir()?;
    let mut c = Catalog::create(index.path(), media.path())?;
    tidy_fixtures::populate("G02", source.path());
    let batch = c
        .inventory_source(&id(), source.path(), &Default::default())?
        .batch_id;
    c.start_import(&id(), &batch, source.path())?;
    c.assemble(&batch)?;
    let mut pair = vec![];
    for row in c.matching(&Query::default())? {
        if !matches!(row.members[0].name.as_str(), "alpha.jpg" | "beta.jpg") {
            continue;
        }
        let rev = |a: &tidy_catalog::decisions::Asset| Revision {
            asset_id: a.asset_id.clone(),
            asset_rev: a.asset_rev,
            decision_rev: a.decision_rev,
        };
        pair.push(if row.state == "needs_review" {
            rev(&c.revise_assets(&id(), &[rev(&row)])?)
        } else {
            rev(&row)
        });
    }
    assert_eq!(pair.len(), 2);
    let mut plan = TrialPlan {
        seq: c.change_seq()?,
        split: "train".into(),
        events: vec![],
        groups: vec![pair],
    };
    assert!(c.trial_open_motion(&id(), &plan).is_err());
    plan.split = "dev".into();
    let op = id();
    let trial = c.trial_open_motion(&op, &plan)?;
    assert_eq!(trial, c.trial_open_motion(&op, &plan)?);
    assert!(trial.motion && !trial.groups[0].blocked);
    let key = trial.trial_id;
    let choice = TrialChoice {
        seq: trial.seq,
        trial_id: key.clone(),
        group_id: trial.groups[0].group_id.clone(),
        first: Some(trial.groups[0].members[0].asset_id.clone()),
        action: "choose".into(),
        ..Default::default()
    };
    let sealed = c.trial_choice(&id(), &choice)?;
    assert!(sealed.motion && sealed.state == "sealed");
    assert!(c.trial_report(&key, &Profile::default()).is_err());
    assert!(c.comparison_inputs(&key).is_err());
    assert!(c.saved_comparison(&key).is_err());
    let withdrawn = c.trial_choice(
        &id(),
        &TrialChoice {
            seq: sealed.seq,
            trial_id: key,
            action: "withdraw".into(),
            ..Default::default()
        },
    )?;
    assert_eq!(withdrawn.state, "withdrawn");
    plan.seq = c.change_seq()?;
    assert!(c.trial_open(&id(), &plan).is_err());
    Ok(())
}
