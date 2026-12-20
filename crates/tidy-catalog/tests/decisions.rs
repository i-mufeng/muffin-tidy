use anyhow::Result;
use std::{fs, path::Path};
mod common;
use common::tempdir;
use tempfile::TempDir;
use tidy_catalog::{
    Catalog,
    decisions::{Asset, Change, Edit, Query, Revision, View},
};
use tidy_fixtures::digest;

fn open(dir: &Path) -> Result<Catalog> {
    Catalog::open(&dir.join("index"), &dir.join("media"))
}
fn setup(inputs: &[(&str, &str)]) -> Result<(TempDir, Catalog, String)> {
    let dir = tempdir()?;
    let src = tempdir()?;
    for p in ["media", "index"] {
        fs::create_dir(dir.path().join(p))?;
    }
    let mut c = Catalog::create(&dir.path().join("index"), &dir.path().join("media"))?;
    for (name, contents) in inputs {
        fs::write(src.path().join(name), contents)?;
    }
    let batch = c
        .inventory_source("scan", src.path(), &Default::default())?
        .batch_id;
    c.start_import("import", &batch, src.path())?;
    c.assemble(&batch)?;
    Ok((dir, c, batch))
}
fn change(a: &Asset, action: &str) -> Change {
    Change {
        asset_id: a.asset_id.clone(),
        asset_rev: a.asset_rev,
        decision_rev: a.decision_rev,
        action: action.into(),
        rating: None,
    }
}
fn rev(a: &Asset) -> Revision {
    Revision {
        asset_id: a.asset_id.clone(),
        asset_rev: a.asset_rev,
        decision_rev: a.decision_rev,
    }
}
fn edit(name: &str, bytes: &str, status: &str) -> Edit {
    Edit {
        source_relpath: name.into(),
        sha256: digest(bytes.as_bytes()),
        status: status.into(),
        group: name.into(),
        pending: false,
    }
}

#[test]
fn page_focus_concurrent_edits_partial_undo_and_persistent_view() -> Result<()> {
    let (root, mut c, _) = setup(&[
        ("a.jpg", "1"),
        ("b.jpg", "2"),
        ("c.jpg", "3"),
        ("d.jpg", "4"),
    ])?;
    let query = Query {
        limit: 2,
        ..Default::default()
    };
    let first = c.page(&query)?;
    let second = c.page(&Query {
        offset: usize::MAX,
        seq: Some(first.seq),
        ..query.clone()
    })?;
    assert_eq!(
        (first.total, first.offset, second.offset, second.items.len()),
        (4, 0, 2, 2)
    );
    assert_eq!(c.matching(&query)?.len(), 4);
    let x = &first.items[0];
    let y = &second.items[1];
    let z = &first.items[1];
    let initial = c.apply_decision("x", &[change(x, "keep")])?;
    assert_eq!(initial, c.apply_decision("x", &[change(x, "keep")])?);
    assert!(c.apply_decision("x", &[change(x, "select")]).is_err());
    assert!(
        c.page(&Query {
            seq: Some(first.seq),
            ..query.clone()
        })
        .is_err()
    );
    let request = [
        change(x, "reject"),
        change(y, "select"),
        change(z, "select"),
    ];
    let applied = c.apply_decision("y", &request)?;
    assert_eq!(
        applied
            .results
            .iter()
            .map(|r| r.applied)
            .collect::<Vec<_>>(),
        [false, true, true]
    );
    let active = c.asset(&y.asset_id)?;
    c.apply_decision("follow", &[change(&active, "favorite")])?;
    let view = View {
        focus_id: Some(y.asset_id.clone()),
        offset: 2,
        undo_id: Some("y".into()),
        ..Default::default()
    };
    c.save_view(&view)?;
    drop(c);
    let mut c = open(root.path())?;
    assert_eq!(applied, c.apply_decision("y", &request)?);
    let loaded = c.load_view()?;
    assert_eq!(loaded.undo_id, view.undo_id);
    let located = c.page(&Query {
        focus_id: loaded.focus_id,
        ..query
    })?;
    assert_eq!(located.focus_id, view.focus_id);
    assert_eq!(located.offset, 2);
    let undo = c.undo_decision("undo", "y")?;
    assert_eq!(undo, c.undo_decision("undo", "y")?);
    assert_eq!(undo.results.len(), 2);
    assert_eq!(undo.results.iter().filter(|r| r.applied).count(), 1);
    assert_eq!(c.asset(&x.asset_id)?.decision, "keep");
    assert_eq!(c.asset(&y.asset_id)?.decision, "select");
    assert_eq!(c.asset(&z.asset_id)?.decision, "pending");
    assert_eq!(c.asset(&z.asset_id)?.decision_rev, 2);
    assert!(c.asset(&y.asset_id)?.favorite);
    Ok(())
}

#[test]
fn restore_and_toggle_preserve_previous_non_select_and_latest_rating() -> Result<()> {
    let (_root, mut c, _) = setup(&[("a.jpg", "one")])?;
    let mut a = c.matching(&Query::default())?.pop().unwrap();
    for (i, action) in [
        "keep",
        "toggle_select",
        "reject",
        "favorite",
        "rate",
        "restore",
        "toggle_select",
    ]
    .iter()
    .enumerate()
    {
        let mut mutation = change(&a, action);
        if *action == "rate" {
            mutation.rating = Some(5);
        }
        assert!(c.apply_decision(&i.to_string(), &[mutation])?.results[0].applied);
        a = c.asset(&a.asset_id)?;
        if *action == "reject" {
            for action in ["keep", "pending", "select"] {
                assert!(!c.apply_decision(action, &[change(&a, action)])?.results[0].applied);
            }
            assert_eq!(c.page(&Query::default())?.total, 0);
            assert_eq!(
                c.page(&Query {
                    filter: "reject".into(),
                    ..Default::default()
                })?
                .total,
                1
            );
        }
        if *action == "restore" {
            assert_eq!(a.decision, "select");
        }
    }
    assert_eq!(a.decision, "keep");
    assert_eq!(a.rating, 5);
    assert!(a.favorite);
    let mut invalid = change(&a, "rate");
    invalid.rating = Some(6);
    assert!(!c.apply_decision("bad", &[invalid])?.results[0].applied);
    assert!(
        c.apply_decision("dup", &[change(&a, "keep"), change(&a, "reject")])
            .is_err()
    );
    assert_eq!(c.asset(&a.asset_id)?, a);
    Ok(())
}

#[test]
fn undo_cannot_retarget_previous_decision_to_a_new_membership() -> Result<()> {
    let (_root, mut c, _) = setup(&[("a.jpg", "one"), ("other.xmp", "sidecar")])?;
    let items = c.matching(&Query::default())?;
    let a = items.iter().find(|a| a.state == "complete").unwrap();
    let b = items.iter().find(|a| a.state == "needs_review").unwrap();
    c.apply_decision("pick", &[change(a, "select")])?;
    let updated = c.revise_assets("merge", &[rev(&c.asset(&a.asset_id)?), rev(b)])?;
    assert!(!c.undo_decision("undo", "pick")?.results[0].applied);
    assert_eq!(updated, c.asset(&a.asset_id)?);
    assert_eq!(updated.decision_rev, 0);
    Ok(())
}

#[test]
fn migration_requires_all_members_unchanged_and_an_explicit_choice() -> Result<()> {
    let (_root, mut c, batch) = setup(&[("A.jpg", "one"), ("A.dng", "two"), ("b.jpg", "three")])?;
    let mut edits = [
        edit("A.jpg", "one", "marked"),
        edit("A.dng", "two", "normal"),
        edit("b.jpg", "three", "removed"),
    ];
    edits[1].group = "A.jpg".into();
    let preview = c.migration_preview(&batch, &edits)?;
    assert_eq!(preview.len(), 2);
    assert_eq!(preview.iter().filter(|p| p.reason.is_some()).count(), 1);
    assert!(
        c.confirm_migration("bad", &batch, &edits, &preview)
            .is_err()
    );
    assert_eq!(c.page(&Query::default())?.total, 2);
    edits[1].status = "marked".into();
    let preview = c.migration_preview(&batch, &edits)?;
    assert!(preview.iter().all(|p| p.reason.is_none()));
    assert_eq!(c.page(&Query::default())?.selected, 0);
    let rejected = preview.iter().find(|p| p.action == "reject").unwrap();
    let request = std::slice::from_ref(rejected);
    let saved = c.confirm_migration("migrate", &batch, &edits, request)?;
    assert_eq!(
        saved,
        c.confirm_migration("migrate", &batch, &edits, request)?
    );
    assert_eq!(c.page(&Query::default())?.total, 1);
    assert_eq!(c.page(&Query::default())?.selected, 0);
    assert!(
        c.confirm_migration("changed", &batch, &edits, &preview)
            .is_err()
    );
    assert_eq!(
        c.migration_preview(&batch, &edits)?
            .iter()
            .filter(|p| p.reason.is_some())
            .count(),
        1
    );
    edits[1].sha256 = digest(b"replacement");
    assert!(
        c.migration_preview(&batch, &edits)?
            .iter()
            .all(|p| p.reason.is_some())
    );
    edits[1].sha256 = digest(b"two");
    edits[0].pending = true;
    assert!(
        c.migration_preview(&batch, &edits)?
            .iter()
            .all(|p| p.reason.is_some())
    );
    Ok(())
}

#[test]
fn opposite_decisions_for_the_same_content_conflict() -> Result<()> {
    let (_root, mut c, batch) = setup(&[("a.jpg", "one"), ("b.jpg", "one")])?;
    let edits = [
        edit("a.jpg", "one", "marked"),
        edit("b.jpg", "one", "removed"),
    ];
    let proposal = c.migration_preview(&batch, &edits)?;
    assert_eq!(proposal.len(), 1);
    assert!(proposal[0].reason.is_some());
    assert_eq!(proposal[0].names.len(), 2);
    assert!(
        c.confirm_migration("migrate", &batch, &edits, &proposal)
            .is_err()
    );
    assert_eq!(c.page(&Query::default())?.selected, 0);
    Ok(())
}

#[test]
fn removed_focus_uses_its_nearest_sorted_neighbour_across_pages() -> Result<()> {
    for sort in ["newest", "oldest"] {
        let (_root, mut c, _) = setup(&[
            ("a.jpg", "1"),
            ("b.jpg", "2"),
            ("c.jpg", "3"),
            ("d.jpg", "4"),
        ])?;
        let query = Query {
            sort: sort.into(),
            limit: 2,
            ..Default::default()
        };
        let all = c.matching(&query)?;
        let old = &all[2];
        c.apply_decision("remove", &[change(old, "reject")])?;
        let next = c.page(&Query {
            focus_id: Some(old.asset_id.clone()),
            ..query.clone()
        })?;
        assert_eq!(next.offset, 2);
        assert_eq!(next.focus_id.as_deref(), Some(all[3].asset_id.as_str()));
        c.apply_decision("last", &[change(&all[3], "reject")])?;
        let previous = c.page(&Query {
            focus_id: Some(all[3].asset_id.clone()),
            ..query
        })?;
        assert_eq!(previous.offset, 0);
        assert_eq!(previous.focus_id.as_deref(), Some(all[1].asset_id.as_str()));
    }
    Ok(())
}

#[test]
fn a_partial_batch_cannot_authorize_an_early_migration() -> Result<()> {
    let (_root, mut c, _) = setup(&[])?;
    let source = tempdir()?;
    fs::write(source.path().join("a.jpg"), b"first")?;
    fs::write(source.path().join("b.jpg"), b"second")?;
    let batch = c
        .inventory_source("second-scan", source.path(), &Default::default())?
        .batch_id;
    c.start_import_with("partial", &batch, source.path(), |done| done == 0)?;
    c.assemble(&batch)?;
    let edits = [
        edit("a.jpg", "first", "marked"),
        edit("b.jpg", "second", "removed"),
    ];
    assert!(c.migration_preview(&batch, &edits).is_err());
    c.start_import("finish", &batch, source.path())?;
    assert!(c.migration_preview(&batch, &edits).is_err());
    c.assemble(&batch)?;
    let proposals = c.migration_preview(&batch, &edits)?;
    assert_eq!(proposals.len(), 2);
    assert!(proposals.iter().all(|p| p.reason.is_none()));
    Ok(())
}
