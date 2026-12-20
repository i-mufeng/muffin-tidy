//! Inventory precedes filtering. Report every visible entry (including directories,
//! hidden descendants, links, empty files and non-media) or the enumeration gap.
//! Keep one directory iterator per ancestor, never a full list of paths.
use crate::{MediaType, format::detect_media_type, paths::is_direct_path};
use anyhow::{Result, ensure};
use std::{
    fs,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum Kind {
    Photo,
    Video,
    Raw,
    Sidecar,
    Unknown,
    Directory,
    Other,
}

impl Kind {
    pub fn classify(path: &Path) -> Self {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        match ext.as_str() {
            "xmp" | "aae" => Self::Sidecar,
            "cr2" | "cr3" | "nef" | "nrw" | "arw" | "srf" | "sr2" | "dng" | "orf" | "rw2"
            | "raf" | "pef" | "ptx" | "rwl" | "srw" => Self::Raw,
            _ => match detect_media_type(path) {
                Some(MediaType::Vdo) => Self::Video,
                Some(_) => Self::Photo,
                None => Self::Unknown,
            },
        }
    }
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Photo => "photo",
            Self::Video => "video",
            Self::Raw => "raw",
            Self::Sidecar => "sidecar",
            Self::Unknown => "unknown",
            Self::Directory => "directory",
            Self::Other => "other",
        }
    }
}

#[derive(Debug)]
pub struct Entry {
    pub path: PathBuf,
    pub kind: Kind,
    pub hidden: bool,
    pub metadata: Option<fs::Metadata>,
    pub error: Option<String>,
    /// A directory or an entry could not be enumerated completely. Counts
    /// are lower bounds and this cannot be inferred from extension filters.
    pub gap: bool,
}

pub fn is_link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        meta.is_symlink()
    }
}

fn hidden(path: &Path, _metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN;
        if _metadata.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0 {
            return true;
        }
    }
    path.file_name()
        .is_some_and(|n| n.as_encoded_bytes().starts_with(b"."))
}

fn gap(path: PathBuf, kind: Kind, hidden: bool, error: impl ToString) -> Entry {
    Entry {
        path,
        kind,
        hidden,
        metadata: None,
        error: Some(error.to_string()),
        gap: true,
    }
}

/// The caller grants an existing canonical root. The root itself is reported
/// only if enumeration fails. Return false from the visitor to stop the walk.
pub fn discover(root: &Path, mut visit: impl FnMut(Entry) -> Result<bool>) -> Result<bool> {
    ensure!(
        is_direct_path(root) && root.is_dir(),
        "来源必须是已核验的目录"
    );
    let mut stack = vec![];
    match fs::read_dir(root) {
        Ok(entries) => stack.push((root.to_owned(), false, entries)),
        Err(e) => return visit(gap(root.into(), Kind::Directory, false, e)),
    }
    while let Some((parent, inherited, entries)) = stack.last_mut() {
        let Some(next) = entries.next() else {
            stack.pop();
            continue;
        };
        let path = match next {
            Ok(entry) => entry.path(),
            Err(e) => {
                if !visit(gap(parent.clone(), Kind::Directory, *inherited, e))? {
                    return Ok(false);
                }
                continue;
            }
        };
        let metadata = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(e) => {
                let kind = Kind::classify(&path);
                if !visit(gap(path, kind, *inherited, e))? {
                    return Ok(false);
                }
                continue;
            }
        };
        let hidden = *inherited || hidden(&path, &metadata);
        let kind = if is_link(&metadata) {
            Kind::Other
        } else if metadata.is_dir() {
            if !is_direct_path(&path) {
                if !visit(gap(path, Kind::Directory, hidden, "目录路径已变化"))? {
                    return Ok(false);
                }
                continue;
            }
            match fs::read_dir(&path) {
                Ok(entries) => stack.push((path.clone(), hidden, entries)),
                Err(e) => {
                    if !visit(gap(path, Kind::Directory, hidden, e))? {
                        return Ok(false);
                    }
                    continue;
                }
            }
            Kind::Directory
        } else if metadata.is_file() {
            Kind::classify(&path)
        } else {
            Kind::Other
        };
        if !visit(Entry {
            path,
            kind,
            hidden,
            metadata: Some(metadata),
            error: None,
            gap: false,
        })? {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn includes_hidden_children_unknown_sidecars_and_empty_media_before_filtering() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        fs::create_dir(root.join(".hidden")).unwrap();
        for name in [
            ".hidden/RAW.NEF",
            "A.JpG.xMp",
            "B.AAE",
            "empty.mov",
            "notes",
        ] {
            fs::write(root.join(name), b"").unwrap();
        }
        let mut rows = Vec::new();
        assert!(
            discover(&root, |entry| {
                assert!(!entry.gap);
                rows.push((entry.kind, entry.hidden));
                Ok(true)
            })
            .unwrap()
        );
        assert_eq!(rows.len(), 6);
        assert!(rows.contains(&(Kind::Directory, true)));
        assert!(rows.contains(&(Kind::Raw, true)));
        assert_eq!(rows.iter().filter(|(k, _)| *k == Kind::Sidecar).count(), 2);
        assert!(rows.contains(&(Kind::Video, false)));
        assert!(rows.contains(&(Kind::Unknown, false)));
        assert!(!discover(&root, |_| Ok(false)).unwrap());
    }
}
