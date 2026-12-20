//! Real files exercise the boundary between planning, staging and committing.
//! All injected changes are synchronous callbacks, never timing-based races.
use anyhow::{Result, bail};
use chrono::{DateTime, Local};
use std::{fs, path::PathBuf};
use tempfile::TempDir;
use tidy_core::{
    CopyOutcome::{self, Copied, Existing, Planned},
    MediaType, Policy,
    copy::execute_copy,
    plan::{Member, Naming, Options, Placement, Planner},
    staging::hash_path,
};
use tidy_fixtures::{MTIME, populate, snapshot};

struct Fixture {
    root: TempDir,
    src: [PathBuf; 2],
    dst: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().canonicalize().unwrap();
        let src = dir.join("input");
        populate("G04", &src);
        let dst = dir.join("output");
        Self {
            root,
            src: [src.join("live.jpg"), src.join("live.mov")],
            dst,
        }
    }

    fn members(&self) -> [Member<'_>; 2] {
        self.src.each_ref().map(|src| Member {
            src,
            hash: hash_path(src).unwrap(),
            bytes: fs::metadata(src).unwrap().len(),
        })
    }

    fn plan(&self, planner: &mut Planner, policy: Policy) -> Vec<Placement> {
        let time = DateTime::from_timestamp(MTIME, 0)
            .unwrap()
            .with_timezone(&Local);
        let naming = match policy {
            Policy::Cli017 => Naming::Archive(&MediaType::Lpo, &time),
            Policy::Workspace023 => Naming::Flat,
            Policy::Catalog1 => unreachable!(),
        };
        planner
            .plan_copy(
                &self.dst,
                &self.members(),
                Options {
                    policy,
                    naming,
                    compare: true,
                },
            )
            .unwrap()
    }

    fn assert_originals(&self, members: &[Member<'_>]) {
        for member in members {
            assert_eq!(hash_path(member.src).unwrap(), member.hash);
        }
    }
}

fn run(members: &[Member<'_>], plan: &[Placement], preview: bool) -> Vec<(usize, CopyOutcome)> {
    let mut receipts = Vec::new();
    execute_copy(
        members,
        plan,
        true,
        preview,
        || Ok(()),
        |i, outcome| receipts.push((i, outcome)),
    )
    .unwrap();
    receipts
}

#[test]
fn interrupted_pair_keeps_first_receipt_repairs_only_the_gap_then_reuses_both() {
    for policy in [Policy::Cli017, Policy::Workspace023] {
        let fixture = Fixture::new();
        let members = fixture.members();
        let mut planner = Planner::default();
        fs::create_dir(&fixture.dst).unwrap();
        let first = fixture.plan(&mut planner, policy);
        let mut receipts = Vec::new();
        let error = execute_copy(
            &members,
            &first,
            true,
            false,
            || Ok(()),
            |i, outcome| {
                receipts.push((i, outcome));
                if i == 0 {
                    assert_eq!(hash_path(&first[i].dst).unwrap(), members[i].hash);
                    // A separate writer wins after the still is already durable.
                    fs::write(&first[1].dst, b"external movie").unwrap();
                }
            },
        )
        .unwrap_err();
        assert_eq!(receipts, [(0, Copied)]);
        assert!(format!("{error:#}").contains(first[0].dst.to_str().unwrap()));
        assert_eq!(hash_path(&first[0].dst).unwrap(), members[0].hash);
        assert_eq!(fs::read(&first[1].dst).unwrap(), b"external movie");
        assert_eq!(snapshot(&fixture.dst).len(), 2);

        // A failed group gets no in-memory receipt. While the new writer
        // remains present a fresh plan cannot combine the two groups.
        planner.invalidate(&fixture.dst);
        let occupied = fixture.plan(&mut planner, policy);
        for (old, new) in first.iter().zip(&occupied) {
            assert_ne!(new.dst, old.dst);
            assert!(!new.existing);
        }

        // The other writer takes its own file away, leaving only the still.
        let external = fixture.root.path().join("external.mov");
        fs::rename(&first[1].dst, &external).unwrap();
        planner.invalidate(&fixture.dst);
        let retry = fixture.plan(&mut planner, policy);
        assert_eq!(retry[0].dst, first[0].dst);
        assert_eq!(retry[1].dst, first[1].dst);
        assert!(retry[0].existing && !retry[1].existing);
        let before = snapshot(fixture.root.path());
        assert_eq!(run(&members, &retry, true), [(0, Existing), (1, Planned)]);
        assert_eq!(snapshot(fixture.root.path()), before);
        assert_eq!(run(&members, &retry, false), [(0, Existing), (1, Copied)]);
        planner.record(&members, &retry).unwrap();
        for (member, dst) in members.iter().zip(&retry) {
            assert_eq!(hash_path(&dst.dst).unwrap(), member.hash);
        }
        let complete = snapshot(fixture.root.path());
        let replay = fixture.plan(&mut Planner::default(), policy);
        assert_eq!(
            run(&members, &replay, false),
            [(0, Existing), (1, Existing)]
        );
        assert_eq!(snapshot(fixture.root.path()), complete);
        assert_eq!(fs::read(&external).unwrap(), b"external movie");
        fixture.assert_originals(&members);
    }
}

#[test]
fn preview_leaves_even_a_missing_directory_uncreated() {
    let fixture = Fixture::new();
    let members = fixture.members();
    let before = snapshot(fixture.root.path());
    let plan = fixture.plan(&mut Planner::default(), Policy::Cli017);
    assert_eq!(run(&members, &plan, true), [(0, Planned), (1, Planned)]);
    assert!(!fixture.dst.exists());
    assert_eq!(snapshot(fixture.root.path()), before);
}

#[test]
fn malformed_groups_cannot_be_previewed_or_published() {
    let fixture = Fixture::new();
    fs::create_dir(&fixture.dst).unwrap();
    let members = fixture.members();
    let plan = fixture.plan(&mut Planner::default(), Policy::Workspace023);
    let before = snapshot(fixture.root.path());
    let mut split = plan.clone();
    split[1].dst = fixture.root.path().join("wrong-directory.mov");
    for invalid in [vec![], plan[..1].to_vec(), vec![plan[0].clone(); 2], split] {
        for preview in [true, false] {
            let result = execute_copy(
                &members,
                &invalid,
                true,
                preview,
                || Ok(()),
                |_, _| panic!("invalid group reported a member"),
            );
            assert!(result.is_err());
            assert_eq!(snapshot(fixture.root.path()), before);
        }
    }
}

#[test]
fn a_failed_second_stage_cannot_publish_the_first_or_report_a_copy() {
    let fixture = Fixture::new();
    fs::create_dir(&fixture.dst).unwrap();
    let mut members = fixture.members();
    let plan = fixture.plan(&mut Planner::default(), Policy::Cli017);
    let before = snapshot(fixture.root.path());
    members[1].hash[0] ^= 1;
    let result = execute_copy(
        &members,
        &plan,
        true,
        false,
        || Ok(()),
        |_, _| panic!("premature receipt"),
    );
    assert!(result.is_err());
    assert_eq!(snapshot(fixture.root.path()), before);
}

#[test]
fn cancellation_before_or_after_staging_discards_unpublished_members() {
    for stop in [1, 2] {
        let fixture = Fixture::new();
        fs::create_dir(&fixture.dst).unwrap();
        let members = fixture.members();
        let plan = fixture.plan(&mut Planner::default(), Policy::Workspace023);
        let before = snapshot(fixture.root.path());
        let mut checks = 0;
        let result = execute_copy(
            &members,
            &plan,
            true,
            false,
            || -> Result<()> {
                checks += 1;
                if checks == stop {
                    bail!("cancelled")
                }
                Ok(())
            },
            |_, _| panic!("cancelled operation reported a member"),
        );
        assert_eq!(result.unwrap_err().to_string(), "cancelled");
        assert_eq!(checks, stop);
        assert_eq!(snapshot(fixture.root.path()), before);
    }
}

#[test]
fn changing_an_existing_member_during_staging_blocks_its_companion() {
    let fixture = Fixture::new();
    fs::create_dir(&fixture.dst).unwrap();
    let members = fixture.members();
    let still = fixture.dst.join("live.jpg");
    fs::copy(members[0].src, &still).unwrap();
    let plan = fixture.plan(&mut Planner::default(), Policy::Workspace023);
    assert!(plan[0].existing && !plan[1].existing);
    let replacement = vec![9; members[0].bytes as usize];
    let mut checks = 0;
    let result = execute_copy(
        &members,
        &plan,
        true,
        false,
        || {
            checks += 1;
            if checks == 2 {
                fs::write(&still, &replacement)?;
            }
            Ok(())
        },
        |_, _| panic!("stale existing member accepted"),
    );
    assert!(result.is_err());
    assert_eq!(fs::read(&still).unwrap(), replacement);
    assert!(!plan[1].dst.exists());
    assert_eq!(snapshot(&fixture.dst).len(), 1);
    fixture.assert_originals(&members);
}

#[test]
fn late_peer_with_a_different_extension_is_still_a_conflict() {
    let fixture = Fixture::new();
    fs::create_dir(&fixture.dst).unwrap();
    let members = fixture.members();
    let plan = fixture.plan(&mut Planner::default(), Policy::Cli017);
    let peer = plan[1].dst.with_extension("Mp4");
    let mut checks = 0;
    let result = execute_copy(
        &members,
        &plan,
        true,
        false,
        || {
            checks += 1;
            if checks == 2 {
                fs::write(&peer, b"another writer")?;
            }
            Ok(())
        },
        |_, _| panic!("occupied group reported a member"),
    );
    assert!(result.is_err());
    assert_eq!(fs::read(peer).unwrap(), b"another writer");
    assert_eq!(snapshot(&fixture.dst).len(), 1);
    fixture.assert_originals(&members);
}
