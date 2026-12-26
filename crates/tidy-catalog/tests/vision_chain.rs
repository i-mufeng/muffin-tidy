//! T15 uses one disposable set of fixture JPEGs through the full local flow.
//! Synthetic luma stands in for the native decoder. No transport can deliver.
mod common;
use anyhow::Result;
use common::tempdir;
use std::fs;
use tidy_catalog::{
    Catalog,
    analysis::{AnalysisEdit, Frame, Profile},
    decisions::{Asset, Change, Query, Revision},
    export::ExportRequest,
    id,
    publish::*,
};

struct PreviewOnly {
    endpoint: Endpoint,
    probes: usize,
}
impl Transport for PreviewOnly {
    fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }
    fn probe(&mut self) -> Reply<Probe> {
        self.probes += 1;
        Ok(Probe {
            instance_id: "isolated".into(),
            version: "mock-1".into(),
            account_id: "me".into(),
            partners_clear: true,
            permissions_ok: true,
            albums: vec![Album {
                id: "album".into(),
                name: "private".into(),
                owner_id: "me".into(),
                private: true,
            }],
            compatibility: Compatibility {
                contract: "mock-v1".into(),
                isolated: true,
                server_restore_verified: false,
                supported: vec![Kind::Photo],
            },
        })
    }
    fn check(&mut self, _: &[Check]) -> Reply<Vec<Checked>> {
        panic!("checksum disclosure")
    }
    fn upload(&mut self, _: Upload<'_>) -> Reply<Uploaded> {
        panic!("upload")
    }
    fn asset(&mut self, _: &str) -> Reply<RemoteAsset> {
        panic!("remote query")
    }
    fn add_to_album(&mut self, _: &str, _: &str) -> Reply<()> {
        panic!("album mutation")
    }
}

fn revision(a: &Asset) -> Revision {
    Revision {
        asset_id: a.asset_id.clone(),
        asset_rev: a.asset_rev,
        decision_rev: a.decision_rev,
    }
}

fn offline(c: &Catalog) -> Result<()> {
    let status = c.review_status(1_780_000_000)?;
    assert!(!status.configured && !status.enabled);
    assert!(status.requests.is_empty() && status.charges.is_empty());
    assert_eq!((status.reserved_count, status.used_count), (0, 0));
    assert_eq!(c.preference_status()?.source, "fixed");
    Ok(())
}

#[test]
fn independent_selection_export_preview_snapshot_and_restore() -> Result<()> {
    let fixture = tempdir()?;
    let source = tempdir()?;
    tidy_fixtures::populate("G01", fixture.path());
    for name in ["a.jpg", "live.jpg"] {
        // Only the two distinct stills. No companion video or duplicate.
        fs::copy(fixture.path().join(name), source.path().join(name))?;
    }
    let index = tempdir()?;
    let media = tempdir()?;
    let mut c = Catalog::create(index.path(), media.path())?;
    let batch = c
        .inventory_source(&id(), source.path(), &Default::default())?
        .batch_id;
    c.start_import(&id(), &batch, source.path())?;
    c.assemble(&batch)?;
    let query = Query::default();
    let assets = c.matching(&query)?;
    assert_eq!(assets.len(), 2);
    let profile = Profile::default();
    for (i, a) in assets.iter().enumerate() {
        assert_eq!(a.decision, "pending");
        let task = c.analysis_task(&revision(a), &profile)?.unwrap();
        let frame = Frame {
            width: 36,
            height: 32,
            orientation: 1,
            device: None,
            embedding: vec![],
            luma: (0..36 * 32)
                .map(|p| {
                    if (p / 4 + p / 144) % 2 == 0 {
                        20 + i as u8
                    } else {
                        230
                    }
                })
                .collect(),
        };
        c.finish_analysis(&task, Some(&frame))?;
    }
    let selected = &assets[0];
    let other = &assets[1];
    for action in ["merge", "pin"] {
        c.review_analysis(
            &id(),
            &AnalysisEdit {
                seq: c.change_seq()?,
                action: action.into(),
                revisions: assets.iter().map(revision).collect(),
                choice: (action == "pin").then(|| other.asset_id.clone()),
                elapsed_ms: None,
            },
        )?;
    }
    let page = c.vision_candidates(&query, &profile)?;
    assert_eq!(page.analyzed, 2);
    assert_eq!(page.groups.len(), 1);
    assert_eq!(page.groups[0].pinned_id.as_ref(), Some(&other.asset_id));
    for a in &assets {
        assert_eq!(revision(&c.asset(&a.asset_id)?), revision(a));
        assert_eq!(c.asset(&a.asset_id)?.decision, "pending");
    }
    offline(&c)?;
    assert!(c.publication_targets()?.is_empty());
    let request = ExportRequest {
        query: query.clone(),
        scope: "selected".into(),
        checked: vec![],
        representation: "originals".into(),
    };
    let out = tempdir()?;
    assert!(c.plan_export(&id(), out.path(), &request).is_err());
    // Deliberately select the non-pinned image.
    let change = c.apply_decision(
        &id(),
        &[Change {
            asset_id: selected.asset_id.clone(),
            asset_rev: selected.asset_rev,
            decision_rev: selected.decision_rev,
            action: "select".into(),
            rating: None,
        }],
    )?;
    assert!(change.results[0].applied);
    let selected = c.asset(&selected.asset_id)?;
    let export = c.plan_export(&id(), out.path(), &request)?;
    assert_eq!((export.assets, export.files), (1, 1));
    assert_eq!(export.entries[0].asset_id, selected.asset_id);
    assert_eq!(
        c.commit_export(&id(), &export.plan_id, &export.digest)?
            .copied,
        1
    );
    let bytes = fs::read(source.path().join(&selected.members[0].name))?;
    assert_eq!(
        fs::read(out.path().join(&export.entries[0].relative_target))?,
        bytes
    );
    assert!(c.publication_targets()?.is_empty());
    let mut target = PreviewOnly {
        endpoint: Endpoint {
            destination_id: "primary".into(),
            api_base: "https://private.invalid/api".into(),
            credential_rev: id(),
        },
        probes: 0,
    };
    let binding = c.bind_publication(&id(), &mut target)?;
    let plan = c.plan_publish(
        &id(),
        &binding.binding_rev,
        "album",
        &[revision(&selected)],
        600,
    )?;
    assert!(plan.items.len() == 1 && plan.items[0].blocked.is_none());
    assert!(!c.publication(&plan.plan_id)?.confirmed);
    assert!(c.advance_publication(&plan.plan_id, &mut target).is_err());
    offline(&c)?;
    let snapshot = tempdir()?;
    let seal = c.snapshot(&id(), snapshot.path())?;
    Catalog::verify_snapshot(snapshot.path(), &seal.digest)?;
    drop(c);
    for json_only in [false, true] {
        let index = tempdir()?;
        let media = tempdir()?;
        let mut restored = Catalog::restore(
            snapshot.path(),
            &seal.digest,
            index.path(),
            media.path(),
            json_only,
        )?;
        offline(&restored)?;
        assert!(restored.publication_targets()?.is_empty());
        assert!(
            restored
                .commit_publish(&id(), &plan.plan_id, &plan.digest)
                .is_err()
        );
        assert!(
            restored
                .advance_publication(&plan.plan_id, &mut target)
                .is_err()
        );
        assert_eq!(target.probes, 1);
        for a in [&selected, other] {
            let actual = restored.asset(&a.asset_id)?;
            assert_eq!(actual.decision, a.decision);
            assert_eq!(revision(&actual), revision(a));
        }
        let view = restored.vision_candidates(&query, &profile)?;
        assert_eq!(view.groups[0].pinned_id.as_ref(), Some(&other.asset_id));
        let result = tempdir()?;
        let export = restored.plan_export(&id(), result.path(), &request)?;
        assert_eq!((export.assets, export.files), (1, 1));
        assert_eq!(
            restored
                .commit_export(&id(), &export.plan_id, &export.digest)?
                .copied,
            1
        );
        assert_eq!(
            fs::read(result.path().join(&export.entries[0].relative_target))?,
            bytes
        );
        offline(&restored)?;
    }
    Ok(())
}
