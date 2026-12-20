//! Independent placement expectations for the two published exporters.
//! All calls to plan_copy and record are previews. Only the test fixture writes.
use chrono::{DateTime, Local, TimeZone};
use std::{
    fs,
    path::{Path, PathBuf},
};
use tempfile::TempDir;
use tidy_core::{
    MediaType, Policy,
    plan::{Member, Naming, Options, Placement, Planner},
    staging::hash_path,
};
use tidy_fixtures::snapshot;

const LEGACY: [Policy; 2] = [Policy::Cli017, Policy::Workspace023];

struct Fixture {
    _temp: TempDir,
    input: PathBuf,
    dir: PathBuf,
    date: DateTime<Local>,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let input = root.join("input");
        fs::create_dir(&input).unwrap();
        for (name, contents) in [
            ("Photo.JPG", "image"),
            ("Clip.MOV", "video"),
            ("Other.jpg", "other"),
            ("Twin.jpg", "image"),
            ("Alt.HEIC", "photo"),
            ("Alt.mp4", "movie"),
        ] {
            fs::write(input.join(name), contents).unwrap();
        }
        Self {
            _temp: temp,
            input,
            dir: root.join("2024").join("05"),
            date: Local.with_ymd_and_hms(2024, 5, 6, 12, 34, 56).unwrap(),
        }
    }

    fn seed(&self, name: &str, data: &str) {
        fs::create_dir_all(&self.dir).unwrap();
        fs::write(self.dir.join(name), data).unwrap();
    }

    fn archive(&self, policy: Policy, kind: &'static MediaType) -> Options<'_> {
        Options {
            policy,
            naming: Naming::Archive(kind, &self.date),
            compare: true,
        }
    }

    fn expect(&self, plan: &[Placement], expected: &[(&str, bool)]) {
        assert_eq!(plan.len(), expected.len());
        for (placement, (name, existing)) in plan.iter().zip(expected) {
            assert_eq!(placement.dst, self.dir.join(name));
            assert_eq!(placement.existing, *existing, "{name}");
        }
    }
}

fn member(src: &Path) -> Member<'_> {
    Member {
        src,
        bytes: fs::metadata(src).unwrap().len(),
        hash: hash_path(src).unwrap(),
    }
}

#[test]
fn failed_workspace_group_does_not_release_an_earlier_standalone_photo() {
    let f = Fixture::new();
    let photo = f.input.join("Photo.JPG");
    let movie = f.input.join("Photo.MOV");
    fs::write(&movie, b"video").unwrap();
    let members = [member(&photo), member(&movie)];
    let opts = Options {
        policy: Policy::Workspace023,
        naming: Naming::Flat,
        compare: true,
    };
    let mut planner = Planner::default();
    let first = planner.plan_copy(&f.dir, &members[..1], opts).unwrap();
    f.seed("Photo.JPG", "image");
    planner.record(&members[..1], &first).unwrap();
    // A different group failed after another writer took the second slot.
    f.seed("Photo-02.xmp", "unrelated");
    planner.invalidate(&f.dir);
    let pair = planner.plan_copy(&f.dir, &members, opts).unwrap();
    f.expect(&pair, &[("Photo-03.JPG", false), ("Photo-03.MOV", false)]);
}

#[test]
fn flat_exact_id_pair_preserves_distinct_names_and_shares_its_suffix() {
    let f = Fixture::new();
    let paths = [f.input.join("Photo.JPG"), f.input.join("Clip.MOV")];
    let pair = paths.each_ref().map(|path| member(path));
    let opts = Options {
        policy: Policy::Workspace023,
        naming: Naming::Flat,
        compare: true,
    };
    let mut planner = Planner::default();
    let first = planner.plan_copy(&f.dir, &pair, opts).unwrap();
    f.expect(&first, &[("Photo.JPG", false), ("Clip.MOV", false)]);
    assert!(!f.dir.exists());

    f.seed("Clip.xmp", "orphan sidecar");
    planner.invalidate(&f.dir);
    let occupied = planner.plan_copy(&f.dir, &pair, opts).unwrap();
    f.expect(
        &occupied,
        &[("Photo-02.JPG", false), ("Clip-02.MOV", false)],
    );
    f.seed("Clip-03.MOV", "video");
    planner.invalidate(&f.dir);
    let partial = planner.plan_copy(&f.dir, &pair, opts).unwrap();
    f.expect(&partial, &[("Photo-03.JPG", false), ("Clip-03.MOV", true)]);
}

#[test]
fn same_second_preview_reserves_whole_stems_and_creates_no_directories() {
    let f = Fixture::new();
    let original = snapshot(&f.input);
    let paths = [f.input.join("Photo.JPG"), f.input.join("Clip.MOV")];
    let other = [f.input.join("Alt.HEIC"), f.input.join("Alt.mp4")];
    let pair = paths.each_ref().map(|path| member(path));
    let changed = other.each_ref().map(|path| member(path));
    for policy in LEGACY {
        let mut planner = Planner::default();
        let opts = f.archive(policy, &MediaType::Lpo);
        let plan = planner.plan_copy(&f.dir, &pair, opts).unwrap();
        f.expect(
            &plan,
            &[
                ("Lpo-20240506123456-01.jpg", false),
                ("Lpo-20240506123456-01.mov", false),
            ],
        );
        // A failed operation before record must not consume the proposed slot.
        assert_eq!(planner.plan_copy(&f.dir, &pair, opts).unwrap(), plan);
        planner.record(&pair, &plan).unwrap();
        assert!(planner.plan_copy(&f.dir, &[], opts).is_err());
        let second = planner.plan_copy(&f.dir, &changed, opts).unwrap();
        f.expect(
            &second,
            &[
                ("Lpo-20240506123456-02.heic", false),
                ("Lpo-20240506123456-02.mp4", false),
            ],
        );
        assert!(!f.dir.parent().unwrap().exists());
        assert_eq!(snapshot(&f.input), original);
    }
}

#[test]
fn recorded_duplicates_are_comparable_in_cli_but_reserved_by_the_workspace() {
    let f = Fixture::new();
    let a = f.input.join("Photo.JPG");
    let b = f.input.join("Twin.jpg");
    let c = f.input.join("Other.jpg");
    for policy in LEGACY {
        let mut planner = Planner::default();
        let opts = f.archive(policy, &MediaType::Img);
        let original = planner.plan_copy(&f.dir, &[member(&a)], opts).unwrap();
        planner.record(&[member(&a)], &original).unwrap();
        // Feed the planner directly, bypassing batch-level duplicate filtering.
        let duplicate = planner.plan_copy(&f.dir, &[member(&b)], opts).unwrap();
        match policy {
            Policy::Cli017 => f.expect(&duplicate, &[("Img-20240506123456-01.jpg", true)]),
            Policy::Workspace023 => f.expect(&duplicate, &[("Img-20240506123456-02.jpg", false)]),
            Policy::Catalog1 => unreachable!(),
        }
        let changed = planner.plan_copy(&f.dir, &[member(&c)], opts).unwrap();
        f.expect(&changed, &[("Img-20240506123456-02.jpg", false)]);
        let no_compare = Options {
            compare: false,
            ..opts
        };
        let next = planner
            .plan_copy(&f.dir, &[member(&b)], no_compare)
            .unwrap();
        f.expect(&next, &[("Img-20240506123456-02.jpg", false)]);
    }
    assert!(!f.dir.exists());
}

#[test]
fn complete_copy_beats_partial_copy_then_free_slot_and_sidecars_survive() {
    let f = Fixture::new();
    f.seed("Lpo-20240506123456-01.xmp", "orphan");
    f.seed("Lpo-20240506123456-03.jpg", "image");
    f.seed("Lpo-20240506123456-03.xmp", "keep");
    f.seed("Lpo-20240506123456-04.jpg", "image");
    f.seed("Lpo-20240506123456-04.mov", "other"); // Same length, different hash.
    f.seed("Lpo-20240506123456-12.jpg", "image");
    f.seed("Lpo-20240506123456-12.mov", "video");
    let original = snapshot(&f.dir);
    let paths = [f.input.join("Photo.JPG"), f.input.join("Clip.MOV")];
    let pair = paths.each_ref().map(|path| member(path));
    for policy in LEGACY {
        let mut planner = Planner::default();
        let opts = f.archive(policy, &MediaType::Lpo);
        let full = planner.plan_copy(&f.dir, &pair, opts).unwrap();
        f.expect(
            &full,
            &[
                ("Lpo-20240506123456-12.jpg", true),
                ("Lpo-20240506123456-12.mov", true),
            ],
        );
        let fresh = planner
            .plan_copy(
                &f.dir,
                &pair,
                Options {
                    compare: false,
                    ..opts
                },
            )
            .unwrap();
        f.expect(
            &fresh,
            &[
                ("Lpo-20240506123456-02.jpg", false),
                ("Lpo-20240506123456-02.mov", false),
            ],
        );
        assert_eq!(snapshot(&f.dir), original);

        // An intervening writer changes an equal-length file. Reload only
        // this directory and repair the earlier partial pair despite its XMP.
        f.seed("Lpo-20240506123456-12.mov", "other");
        planner.invalidate(&f.dir);
        let repair = planner.plan_copy(&f.dir, &pair, opts).unwrap();
        f.expect(
            &repair,
            &[
                ("Lpo-20240506123456-03.jpg", true),
                ("Lpo-20240506123456-03.mov", false),
            ],
        );
        f.seed("Lpo-20240506123456-03.mp4", "foreign");
        planner.invalidate(&f.dir);
        let conflict = planner.plan_copy(&f.dir, &pair, opts).unwrap();
        f.expect(
            &conflict,
            &[
                ("Lpo-20240506123456-02.jpg", false),
                ("Lpo-20240506123456-02.mov", false),
            ],
        );
        fs::remove_file(f.dir.join("Lpo-20240506123456-03.mp4")).unwrap();
        f.seed("Lpo-20240506123456-12.mov", "video");
        assert_eq!(snapshot(&f.dir), original);
    }
}

#[test]
fn existing_path_case_and_unpadded_suffix_follow_the_published_rules() {
    let f = Fixture::new();
    let path = f.input.join("Photo.JPG");
    let single = [member(&path)];
    f.seed("img-20240506123456-01.JPG", "image");
    for policy in LEGACY {
        let opts = f.archive(policy, &MediaType::Img);
        let plan = Planner::default().plan_copy(&f.dir, &single, opts).unwrap();
        if cfg!(windows) {
            let name = if policy == Policy::Cli017 {
                "img-20240506123456-01.JPG"
            } else {
                "Img-20240506123456-01.jpg"
            };
            f.expect(&plan, &[(name, true)]);
        } else {
            f.expect(&plan, &[("Img-20240506123456-02.jpg", false)]);
        }
    }
    fs::remove_file(f.dir.join("img-20240506123456-01.JPG")).unwrap();
    f.seed("Img-20240506123456-1.xmp", "orphan");
    for (policy, dst) in [
        (Policy::Cli017, "Img-20240506123456-02.jpg"),
        (Policy::Workspace023, "Img-20240506123456-01.jpg"),
    ] {
        let result = Planner::default()
            .plan_copy(&f.dir, &single, f.archive(policy, &MediaType::Img))
            .unwrap();
        f.expect(&result, &[(dst, false)]);
    }
}

#[test]
fn cli_can_reuse_out_of_range_existing_numbers_without_assigning_them() {
    for suffix in ["00", "10000", "4294967295"] {
        let f = Fixture::new();
        let name = format!("Img-20240506123456-{suffix}.jpg");
        f.seed(&name, "image");
        let path = f.input.join("Photo.JPG");
        for policy in LEGACY {
            let opts = f.archive(policy, &MediaType::Img);
            let mut planner = Planner::default();
            let plan = planner.plan_copy(&f.dir, &[member(&path)], opts).unwrap();
            if policy == Policy::Cli017 {
                f.expect(&plan, &[(&name, true)]);
            } else {
                f.expect(&plan, &[("Img-20240506123456-01.jpg", false)]);
            }
            let no_compare = Options {
                compare: false,
                ..opts
            };
            let new = planner
                .plan_copy(&f.dir, &[member(&path)], no_compare)
                .unwrap();
            f.expect(&new, &[("Img-20240506123456-01.jpg", false)]);
        }
    }
}

#[test]
fn invalid_groups_and_policy_changes_cannot_reserve_paths() {
    let f = Fixture::new();
    let path = f.input.join("Photo.JPG");
    let one = member(&path);
    let mut planner = Planner::default();
    let opts = f.archive(Policy::Workspace023, &MediaType::Img);
    assert!(planner.plan_copy(&f.dir, &[one, one], opts).is_err());
    assert!(
        planner
            .plan_copy(&f.dir, &[Member { bytes: 0, ..one }], opts)
            .is_err()
    );
    assert!(
        planner
            .plan_copy(
                &f.dir,
                &[one],
                Options {
                    policy: Policy::Cli017,
                    ..opts
                }
            )
            .is_err()
    );
    let first = planner.plan_copy(&f.dir, &[one], opts).unwrap();
    assert!(planner.record(&[], &first).is_err());
    assert_eq!(planner.plan_copy(&f.dir, &[one], opts).unwrap(), first);
    assert!(!f.dir.exists());
}
