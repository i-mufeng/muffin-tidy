//! Read-only Live Photo grouping. All indices refer to the caller's original
//! observations. Pairing is evidence about grouping, never a release decision.

use crate::{MediaType, MemberRole, Observation, Policy};
use std::{borrow::Cow, collections::HashMap, path::Path};

#[derive(Clone, Copy, Debug)]
pub struct Options {
    policy: Policy,
    by_id: bool,
    by_name: bool,
}

impl Options {
    pub const fn new(policy: Policy) -> Self {
        Self {
            policy,
            by_id: true,
            by_name: true,
        }
    }

    pub const fn cli(match_by_content_id: bool, match_by_filename: bool) -> Self {
        Self {
            policy: Policy::Cli017,
            by_id: match_by_content_id,
            by_name: match_by_filename,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Evidence {
    UniqueId,
    RepeatedIdLocal,
    FilenameMov,
    FilenameHuawei,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Review {
    MissingCompanion,
    AmbiguousId,
    ConflictingIds,
    AmbiguousName,
    UnverifiedName,
    InvalidCompanion,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Decision {
    Independent,
    Paired { partner: usize, evidence: Evidence },
    NeedsReview(Review),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Member {
    pub role: MemberRole,
    pub decision: Decision,
}

#[derive(Debug, Eq, PartialEq)]
pub struct Pairing {
    pub policy: Policy,
    pub members: Vec<Member>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Cancelled;

fn split(files: &[Observation<'_>], group: &[usize]) -> Option<(usize, usize)> {
    let &[a, b] = group else { return None };
    match (&files[a].media_type, &files[b].media_type) {
        (MediaType::Img, MediaType::Vdo) => Some((a, b)),
        (MediaType::Vdo, MediaType::Img) => Some((b, a)),
        _ => None,
    }
}

fn extension(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn valid_still(path: &Path) -> bool {
    matches!(
        extension(path).as_str(),
        "heic" | "heif" | "jpeg" | "jpg" | "jpe"
    )
}

// The 0.1.7 scanner extracts video identifiers exclusively from MOV.
fn cli_candidate(file: &Observation<'_>) -> bool {
    file.media_type != MediaType::Vdo
        || file
            .path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("mov"))
}

fn validate(
    policy: Policy,
    still: &Observation<'_>,
    motion: &Observation<'_>,
    evidence: Evidence,
    valid_companion: &mut impl FnMut(&Path, bool) -> bool,
) -> Result<Evidence, Review> {
    let exact = matches!(evidence, Evidence::UniqueId | Evidence::RepeatedIdLocal);
    if (!exact || policy == Policy::Catalog1) && !valid_still(still.path) {
        return Err(Review::InvalidCompanion);
    }
    if policy == Policy::Cli017 {
        return valid_companion(motion.path, exact)
            .then_some(evidence)
            .ok_or(Review::InvalidCompanion);
    }
    let video_ext = extension(motion.path);
    if !matches!(video_ext.as_str(), "mov" | "mp4")
        || !motion
            .duration
            .is_some_and(|d| d.is_finite() && d > 0.0 && (exact || d <= 5.0))
        || (policy == Policy::Catalog1 && !valid_companion(motion.path, true))
    {
        return Err(Review::InvalidCompanion);
    }
    if !exact && video_ext == "mp4" {
        let make = still.make.unwrap_or_default().to_ascii_lowercase();
        let name = still
            .path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .to_ascii_lowercase();
        if !make.contains("huawei") && !make.contains("honor") && !name.starts_with("lpo-") {
            return Err(Review::UnverifiedName);
        }
        return Ok(Evidence::FilenameHuawei);
    }
    Ok(evidence)
}

impl Pairing {
    fn paired(&self, i: usize) -> bool {
        matches!(self.members[i].decision, Decision::Paired { .. })
    }

    fn flag(&mut self, indices: &[usize], issue: Review) {
        for &i in indices {
            // Preserve stronger evidence from the ID pass even when a
            // second group overlaps by name.
            if matches!(
                self.members[i].decision,
                Decision::Independent | Decision::NeedsReview(Review::MissingCompanion)
            ) {
                self.members[i].decision = Decision::NeedsReview(issue);
            }
        }
    }

    fn apply(&mut self, image: usize, video: usize, result: Result<Evidence, Review>) {
        match result {
            Ok(evidence) => {
                self.members[image] = Member {
                    role: MemberRole::Still,
                    decision: Decision::Paired {
                        partner: video,
                        evidence,
                    },
                };
                self.members[video] = Member {
                    role: MemberRole::Motion,
                    decision: Decision::Paired {
                        partner: image,
                        evidence,
                    },
                };
            }
            Err(issue) => self.flag(&[image, video], issue),
        }
    }
}

/// Resolve unique IDs before local filename groups. CLI validates the original
/// file on demand; workspace uses only the scanner's cached video evidence.
/// Catalog additionally requires independent validation and never accepts
/// filename-only matches. The adapter owns progress throttling and final UI
/// completion. Cancellation returns no partial result.
pub fn pair(
    files: &[Observation<'_>],
    options: Options,
    mut valid_companion: impl FnMut(&Path, bool) -> bool,
    mut should_cancel: impl FnMut() -> bool,
    mut indexed: impl FnMut(usize),
) -> Result<Pairing, Cancelled> {
    let policy = options.policy;
    let mut result = Pairing {
        policy,
        members: Vec::with_capacity(files.len()),
    };
    let mut by_id = HashMap::<Cow<'_, str>, Vec<usize>>::new();
    let mut id_counts = vec![0; files.len()];
    let mut check = || {
        if should_cancel() {
            Err(Cancelled)
        } else {
            Ok(())
        }
    };
    check()?;
    for (i, file) in files.iter().enumerate() {
        check()?;
        let role = match file.media_type {
            MediaType::Img => MemberRole::Photo,
            MediaType::Vdo => MemberRole::Video,
            MediaType::Lpo => MemberRole::Embedded,
        };
        result.members.push(Member {
            role,
            decision: Decision::Independent,
        });
        if options.by_id && (policy != Policy::Cli017 || cli_candidate(file)) {
            if let Some(id) = file.content_id.filter(|id| !id.trim().is_empty()) {
                let key = match policy {
                    Policy::Workspace023 => Cow::Owned(id.trim().to_ascii_lowercase()),
                    // CLI already normalizes IDs during scanning. Catalog must
                    // not silently fold two distinct, case-sensitive IDs.
                    Policy::Cli017 | Policy::Catalog1 => Cow::Borrowed(id),
                };
                by_id.entry(key).or_default().push(i);
            }
        }
        indexed(i + 1);
    }
    for group in by_id.values() {
        check()?;
        for &i in group {
            id_counts[i] = group.len();
        }
        if let Some((image, video)) = split(files, group) {
            result.apply(
                image,
                video,
                validate(
                    policy,
                    &files[image],
                    &files[video],
                    Evidence::UniqueId,
                    &mut valid_companion,
                ),
            );
        } else if group.len() > 1 {
            result.flag(group, Review::AmbiguousId);
        } else if files[group[0]].media_type != MediaType::Lpo {
            result.flag(group, Review::MissingCompanion);
        }
    }
    drop(by_id);
    if options.by_name {
        let mut by_stem = HashMap::<_, Vec<usize>>::new();
        for (i, file) in files.iter().enumerate() {
            check()?;
            // Workspace deliberately counts all files for ambiguity. Legacy
            // CLI considers only remaining stills and MOVs at this stage.
            if policy == Policy::Cli017
                && (result.paired(i) || file.media_type == MediaType::Lpo || !cli_candidate(file))
            {
                continue;
            }
            if let (Some(parent), Some(stem)) = (file.path.parent(), file.path.file_stem()) {
                let key = match policy {
                    Policy::Workspace023 => stem.to_string_lossy().to_lowercase().into(),
                    _ => stem.to_ascii_lowercase(),
                };
                by_stem.entry((parent, key)).or_default().push(i);
            }
        }
        for group in by_stem.values() {
            check()?;
            if group.len() < 2 {
                continue;
            }
            let Some((image, video)) = split(files, group) else {
                result.flag(group, Review::AmbiguousName);
                continue;
            };
            if result.paired(image) || result.paired(video) {
                result.flag(group, Review::AmbiguousName);
                continue;
            }
            let ids = if options.by_id {
                (files[image].content_id, files[video].content_id)
            } else {
                (None, None)
            };
            let repeated = id_counts[image] > 1 || id_counts[video] > 1;
            let same = ids.0.is_some_and(|id| !id.trim().is_empty()) && ids.0 == ids.1;
            let evidence = if policy == Policy::Cli017 && same {
                Evidence::RepeatedIdLocal
            } else if repeated {
                result.flag(group, Review::AmbiguousId);
                continue;
            } else if ids.0.is_some() && ids.1.is_some() {
                // An exact but structurally invalid pair has already been
                // marked invalid. A name match cannot rehabilitate it.
                if !same {
                    result.flag(group, Review::ConflictingIds);
                }
                continue;
            } else if policy == Policy::Catalog1 {
                result.flag(group, Review::UnverifiedName);
                continue;
            } else {
                Evidence::FilenameMov
            };
            result.apply(
                image,
                video,
                validate(
                    policy,
                    &files[image],
                    &files[video],
                    evidence,
                    &mut valid_companion,
                ),
            );
        }
    }
    check()?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::detect_media_type;
    use Decision::{Independent, NeedsReview, Paired};
    use Evidence::{FilenameHuawei, FilenameMov, RepeatedIdLocal, UniqueId};
    use Policy::{Catalog1, Cli017, Workspace023};
    use Review::*;

    fn file<'a>(path: &'a str, content_id: Option<&'a str>) -> Observation<'a> {
        let path = Path::new(path);
        let media_type = detect_media_type(path).unwrap();
        Observation {
            path,
            content_id,
            make: None,
            duration: (media_type == MediaType::Vdo).then_some(3.0),
            media_type,
        }
    }

    fn resolve(files: &[Observation<'_>], policy: Policy) -> Vec<Member> {
        let run = |input: &[Observation<'_>]| {
            let result = pair(
                input,
                Options::new(policy),
                |_, _| {
                    assert_ne!(policy, Workspace023, "workspace must use cached metadata");
                    true
                },
                || false,
                |_| {},
            )
            .unwrap();
            assert_eq!(result.policy, policy);
            assert_eq!(result.members.len(), input.len());
            result.members
        };
        let forward = run(files);
        let reverse = run(&files.iter().rev().cloned().collect::<Vec<_>>());
        for (i, (a, b)) in forward.iter().zip(reverse.iter().rev()).enumerate() {
            assert_eq!(a.role, b.role);
            if let Paired { partner, evidence } = a.decision {
                assert_ne!(i, partner);
                assert_eq!(
                    forward[partner].decision,
                    Paired {
                        partner: i,
                        evidence
                    }
                );
                assert_eq!(
                    b.decision,
                    Paired {
                        partner: files.len() - 1 - partner,
                        evidence
                    }
                );
                assert_eq!(
                    a.role,
                    if files[i].media_type == MediaType::Vdo {
                        MemberRole::Motion
                    } else {
                        MemberRole::Still
                    }
                );
            } else {
                assert_eq!(a, b);
            }
        }
        forward
    }

    #[test]
    fn exact_id_wins_before_local_names_and_embedded_keeps_its_own_role() {
        let mut files = [
            file("a/shot.jpg", Some("unique")),
            file("a/shot.mov", None),
            file("b/renamed.mov", Some("unique")),
            file("b/renamed.jpg", None),
            file("c/embedded.jpg", None),
            file("c/embedded.mov", None),
        ];
        files[4].media_type = MediaType::Lpo;
        for policy in [Cli017, Workspace023, Catalog1] {
            let rows = resolve(&files, policy);
            assert_eq!(
                rows[0].decision,
                Paired {
                    partner: 2,
                    evidence: UniqueId
                }
            );
            assert_eq!(rows[1].role, MemberRole::Video);
            assert_eq!(rows[3].role, MemberRole::Photo);
            assert_eq!(rows[4].role, MemberRole::Embedded);
            assert_eq!(rows[5].role, MemberRole::Video);
            if policy == Catalog1 {
                for i in [1, 3, 5] {
                    assert_eq!(rows[i].decision, NeedsReview(AmbiguousName));
                }
            }
        }
    }

    #[test]
    fn only_cli_reconsiders_local_copies_of_a_repeated_identifier() {
        let files = [
            file("one/id.jpg", Some("shared")),
            file("one/id.mov", Some("shared")),
            file("two/id.jpg", Some("shared")),
            file("two/ID.MOV", Some("shared")),
            file("three/id.jpg", Some("shared")),
            file("three/id.mov", None),
        ];
        let rows = resolve(&files, Cli017);
        for i in [0, 2] {
            assert_eq!(
                rows[i].decision,
                Paired {
                    partner: i + 1,
                    evidence: RepeatedIdLocal
                }
            );
        }
        assert_eq!(rows[5].decision, NeedsReview(AmbiguousId));
        for policy in [Workspace023, Catalog1] {
            assert!(
                resolve(&files, policy)
                    .iter()
                    .all(|m| m.decision == NeedsReview(AmbiguousId))
            );
        }
    }

    #[test]
    fn triples_short_mp4_and_unknown_makes_stay_reviewable() {
        let files = [
            file("A.jpg", None),
            file("A.mp4", None),
            file("A.mov", None),
        ];
        let cli = resolve(&files, Cli017);
        assert_eq!(
            cli[0].decision,
            Paired {
                partner: 2,
                evidence: FilenameMov
            }
        );
        assert_eq!(cli[1].decision, Independent);
        for policy in [Workspace023, Catalog1] {
            assert!(
                resolve(&files, policy)
                    .iter()
                    .all(|m| m.decision == NeedsReview(AmbiguousName))
            );
            assert!(
                resolve(&files[..2], policy)
                    .iter()
                    .all(|m| m.decision == NeedsReview(UnverifiedName))
            );
        }
        for make in ["HUAWEI Technologies", "Honor"] {
            let mut branded = files[..2].to_vec();
            branded[0].make = Some(make);
            assert_eq!(
                resolve(&branded, Workspace023)[0].decision,
                Paired {
                    partner: 1,
                    evidence: FilenameHuawei
                }
            );
            assert_eq!(resolve(&branded, Cli017)[0].decision, Independent);
            assert_eq!(
                resolve(&branded, Catalog1)[0].decision,
                NeedsReview(UnverifiedName)
            );
        }
        let lpo = [file("Lpo-001.HeIc", None), file("lpo-001.MP4", None)];
        assert_eq!(
            resolve(&lpo, Workspace023)[0].decision,
            Paired {
                partner: 1,
                evidence: FilenameHuawei
            }
        );
    }

    #[test]
    fn workspace_rejects_invalid_duration_and_observes_exact_and_name_limits() {
        let mut files = [file("a.jpg", None), file("a.mov", None)];
        for duration in [
            None,
            Some(f64::NAN),
            Some(f64::INFINITY),
            Some(-1.),
            Some(0.),
            Some(5.001),
        ] {
            files[1].duration = duration;
            assert_eq!(
                resolve(&files, Workspace023)[0].decision,
                NeedsReview(InvalidCompanion)
            );
        }
        files[1].duration = Some(5.);
        assert_eq!(
            resolve(&files, Workspace023)[0].decision,
            Paired {
                partner: 1,
                evidence: FilenameMov
            }
        );
        files[0].content_id = Some("  ID ");
        files[1].content_id = Some("id");
        files[1].duration = Some(6.);
        assert_eq!(
            resolve(&files, Workspace023)[0].decision,
            Paired {
                partner: 1,
                evidence: UniqueId
            }
        );
        assert_eq!(
            resolve(&files, Catalog1)[0].decision,
            NeedsReview(ConflictingIds)
        );
    }

    #[test]
    fn conflicting_ids_and_unsupported_stills_never_fall_back_to_name() {
        for policy in [Cli017, Workspace023, Catalog1] {
            let conflict = [file("a.jpg", Some("one")), file("a.mov", Some("two"))];
            assert!(
                resolve(&conflict, policy)
                    .iter()
                    .all(|m| m.decision == NeedsReview(ConflictingIds))
            );
            let raw = [file("a.dng", None), file("a.mov", None)];
            assert!(
                resolve(&raw, policy)
                    .iter()
                    .all(|m| matches!(m.decision, NeedsReview(_)))
            );
        }
    }

    #[test]
    fn catalog_requires_both_unique_identifiers_and_trusted_evidence() {
        let mut files = [file("x.jpg", Some("id")), file("y.mov", Some("id"))];
        assert_eq!(
            resolve(&files[..1], Catalog1)[0].decision,
            NeedsReview(MissingCompanion)
        );
        for duration in [None, Some(0.), Some(f64::NAN), Some(f64::INFINITY)] {
            files[1].duration = duration;
            assert!(
                resolve(&files, Catalog1)
                    .iter()
                    .all(|m| m.decision == NeedsReview(InvalidCompanion))
            );
        }
        files[1].duration = Some(1.);
        let result = pair(
            &files,
            Options::new(Catalog1),
            |_, exact| {
                assert!(exact);
                false
            },
            || false,
            |_| {},
        )
        .unwrap();
        assert!(
            result
                .members
                .iter()
                .all(|m| m.decision == NeedsReview(InvalidCompanion))
        );
        files[1].path = Path::new("y.unknown");
        assert_eq!(
            resolve(&files, Catalog1)[0].decision,
            NeedsReview(InvalidCompanion)
        );
        let untrusted = [file("x.jpg", Some("  ")), file("x.mov", Some("  "))];
        assert!(
            resolve(&untrusted, Catalog1)
                .iter()
                .all(|m| matches!(m.decision, NeedsReview(_)))
        );
    }

    #[test]
    fn cli_switches_and_validation_callback_are_independent() {
        let files = [
            file("a.dng", Some("id")),
            file("b.mov", Some("id")),
            file("c.jpg", None),
            file("C.MOV", None),
        ];
        for by_id in [true, false] {
            for by_name in [true, false] {
                let mut calls = vec![];
                let result = pair(
                    &files,
                    Options::cli(by_id, by_name),
                    |path, exact| {
                        calls.push((path.to_owned(), exact));
                        exact
                    },
                    || false,
                    |_| {},
                )
                .unwrap();
                assert_eq!(calls.len(), usize::from(by_id) + usize::from(by_name));
                assert_eq!(calls.contains(&(files[1].path.to_owned(), true)), by_id);
                assert_eq!(calls.contains(&(files[3].path.to_owned(), false)), by_name);
                assert_eq!(result.paired(0), by_id);
                assert!(!result.paired(2));
            }
        }
    }

    #[test]
    fn cli_never_infers_video_ids_from_mp4_or_disabled_identifier_matching() {
        let mp4 = [file("a.jpg", Some("id")), file("b.mp4", Some("id"))];
        assert_eq!(resolve(&mp4, Cli017)[1].decision, Independent);
        assert_eq!(
            resolve(&mp4, Workspace023)[1].decision,
            Paired {
                partner: 0,
                evidence: UniqueId
            }
        );
        for id in ["same", "different"] {
            let files = [file("a.jpg", Some("same")), file("a.mov", Some(id))];
            let result = pair(
                &files,
                Options::cli(false, true),
                |_, exact| {
                    assert!(!exact);
                    true
                },
                || false,
                |_| {},
            )
            .unwrap();
            assert_eq!(
                result.members[0].decision,
                Paired {
                    partner: 1,
                    evidence: FilenameMov
                }
            );
        }
    }

    #[test]
    fn cancellation_during_indexing_or_validation_cannot_return_a_partial_plan() {
        let files = [file("a.jpg", Some("id")), file("b.mov", Some("id"))];
        let options = Options::new(Cli017);
        let cancelled = std::cell::Cell::new(false);
        let mut indexed = vec![];
        let result = pair(
            &files,
            options,
            |_, _| panic!(),
            || cancelled.get(),
            |i| {
                indexed.push(i);
                cancelled.set(true);
            },
        );
        assert_eq!(result, Err(Cancelled));
        assert_eq!(indexed, [1]);
        cancelled.set(false);
        let result = pair(
            &files,
            options,
            |_, _| panic!(),
            || cancelled.get(),
            |i| cancelled.set(i == files.len()),
        );
        assert_eq!(result, Err(Cancelled));
        cancelled.set(false);
        let result = pair(
            &files,
            options,
            |_, _| {
                cancelled.set(true);
                true
            },
            || cancelled.get(),
            |_| {},
        );
        assert_eq!(result, Err(Cancelled));
        assert_eq!(
            pair(&[], options, |_, _| panic!(), || true, |_| panic!()),
            Err(Cancelled)
        );
    }
}
