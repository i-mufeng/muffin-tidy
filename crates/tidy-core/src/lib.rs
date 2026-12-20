//! Media observations and versioned policies shared by the CLI and workspace.
//! No UI, argument parsing, asset database or device handles live here.
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Existing modes keep their respective grouping rules. A future catalog
/// cannot assume an ambiguous or low-confidence match was confirmed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Policy {
    Cli017,
    Workspace023,
    Catalog1,
}

impl Policy {
    pub const fn id(self) -> &'static str {
        match self {
            Self::Cli017 => "cli-0.1.7",
            Self::Workspace023 => "workspace-0.2.3",
            Self::Catalog1 => "catalog-1",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaType {
    Img,
    Vdo,
    Lpo,
}

impl MediaType {
    pub const fn prefix(&self) -> &'static str {
        match self {
            Self::Img => "Img",
            Self::Vdo => "Vdo",
            Self::Lpo => "Lpo",
        }
    }
}

/// Borrowed from a single scan, indexed by input order. Lpo indicates an
/// already self-contained motion photo and must not consume an external file.
#[derive(Debug, Clone)]
pub struct Observation<'a> {
    pub path: &'a Path,
    pub media_type: MediaType,
    pub content_id: Option<&'a str>,
    pub make: Option<&'a str>,
    pub duration: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberRole {
    Photo,
    Video,
    Still,
    Motion,
    Embedded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeSource {
    ExifDateTime,
    QuickTime,
    VideoTrack,
    FileModified,
    FileCreated,
    Unknown,
}

pub mod copy;
pub mod delivery;
pub mod discovery;
pub mod format;
pub mod motion;
pub mod pairing;
pub mod paths;
pub mod plan;
pub mod quicktime;
pub mod staging;
pub mod time;
pub use time::TimeEvidence;

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum CopyOutcome {
    Planned,
    Copied,
    Existing,
    Duplicate,
    Failed,
    Cancelled,
}

#[cfg(test)]
mod tests {
    use super::*;
    use tidy_fixtures::{CASES, populate, snapshot};

    #[test]
    fn policy_and_wire_names_are_stable() {
        assert_eq!(Policy::Cli017.id(), "cli-0.1.7");
        assert_eq!(Policy::Workspace023.id(), "workspace-0.2.3");
        assert_eq!(Policy::Catalog1.id(), "catalog-1");
        for (ty, prefix) in [
            (MediaType::Img, "Img"),
            (MediaType::Vdo, "Vdo"),
            (MediaType::Lpo, "Lpo"),
        ] {
            assert_eq!(ty.prefix(), prefix);
            let wire = serde_json::to_value(&ty).unwrap();
            assert_eq!(wire, prefix.to_lowercase());
            assert_eq!(serde_json::from_value::<MediaType>(wire).unwrap(), ty);
        }
    }

    #[test]
    fn fixture_inputs_are_repeatable_and_independent_of_the_root() {
        let root = tempfile::tempdir().unwrap();
        for case in CASES {
            let path = root.path().join(case);
            let a = path.join("a");
            let b = path.join("b");
            populate(case, &a);
            populate(case, &b);
            let files = snapshot(&a);
            assert!(!files.is_empty(), "{case}");
            assert_eq!(files, snapshot(&b), "{case}");
        }
    }
}
