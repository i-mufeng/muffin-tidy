use anyhow::Result;
use std::{fs, path::PathBuf};
use tidy_catalog::{Catalog, intake::InventoryOptions};
use tidy_fixtures::{populate, snapshot};

struct Library {
    _temp: tempfile::TempDir,
    cat: Catalog,
    input: PathBuf,
}

impl Library {
    fn new() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let index = root.join("index");
        let media = root.join("media");
        let input = root.join("input");
        for p in [&index, &media, &input] {
            fs::create_dir(p)?;
        }
        let cat = Catalog::create(&index, &media)?;
        Ok(Self {
            cat,
            input,
            _temp: temp,
        })
    }
}
#[test]
fn g01_reuses_bytes_keeps_six_sources_and_replays_receipts() -> Result<()> {
    let Library {
        mut cat,
        input,
        _temp,
    } = Library::new()?;
    populate("G01", &input);
    let before = snapshot(&input);
    let options = InventoryOptions::default();
    let scan = cat.inventory_source("scan", &input, &options)?;
    assert_eq!(scan.candidates, 6);
    assert!(scan.enumeration_complete && scan.space_ok);
    assert_eq!(
        scan.upper_bytes,
        before
            .keys()
            .map(|n| input.join(n).metadata().unwrap().len())
            .sum::<u64>()
    );
    assert_eq!(cat.inventory_source("scan", &input, &options)?, scan);
    assert!(
        cat.inventory_source(
            "scan",
            &input,
            &InventoryOptions {
                include_hidden: true,
                ..Default::default()
            }
        )
        .is_err()
    );
    let report = cat.start_import("run", &scan.batch_id, &input)?;
    assert_eq!(
        (report.copied, report.reused, report.pending, report.errors),
        (5, 1, 0, 0)
    );
    let seq = cat.change_seq()?;
    assert_eq!(cat.start_import("run", &scan.batch_id, &input)?, report);
    assert_eq!(cat.change_seq()?, seq);
    let rows = cat.items(&scan.batch_id, 0, 6)?;
    assert_eq!(rows.len(), 6);
    assert_eq!(rows[0].file_id, rows[1].file_id);
    for row in rows {
        let path = cat.verify_file(&row.file_id.unwrap())?;
        assert_eq!(fs::read(path)?, fs::read(input.join(row.source_relpath))?);
    }
    let again = cat.inventory_source("another", &input, &options)?;
    assert!(cat.start_import("run", &again.batch_id, &input).is_err());
    let second = cat.start_import("next", &again.batch_id, &input)?;
    assert_eq!((second.copied, second.reused), (0, 6));
    assert_eq!(snapshot(&cat.media().join("Originals")).len(), 5);
    assert_eq!(cat.batches()?.len(), 2);
    assert_eq!(snapshot(&input), before);
    Ok(())
}

#[test]
fn device_session_and_explicit_exclusions_are_persistent() -> Result<()> {
    let Library {
        mut cat,
        input,
        _temp,
    } = Library::new()?;
    fs::create_dir(input.join(".hidden"))?;
    for (name, data) in [
        ("empty.jpg", ""),
        ("photo.NEF", "raw"),
        ("photo.jpg.xMp", ""),
        ("edit.AAE", ""),
        (".hidden/a.MOV", "video"),
        ("tool.exe", "inert"),
    ] {
        fs::write(input.join(name), data)?;
    }
    let s = cat.inventory_source("default", &input, &Default::default())?;
    assert_eq!(
        (
            s.candidates,
            s.excluded,
            s.errors,
            s.unknown,
            s.upper_bytes,
            s.largest_bytes
        ),
        (3, 2, 1, 1, 3, 3)
    );
    let r = cat.start_import("go", &s.batch_id, &input)?;
    assert_eq!(
        (r.copied, r.reused, r.errors, r.state.as_str()),
        (2, 1, 1, "partial")
    );
    let opts = InventoryOptions {
        include_hidden: true,
        include_unknown: true,
        device_copy: true,
    };
    let s = cat.inventory_source("device", &input, &opts)?;
    assert_eq!(
        (s.candidates, s.excluded, s.unknown, s.errors),
        (5, 0, 1, 1)
    );
    let r = cat.start_import("device-go", &s.batch_id, &input)?;
    assert_eq!((r.copied, r.reused, r.errors), (2, 3, 1));
    let rows = cat.items(&s.batch_id, 0, 100)?;
    assert_eq!(rows.len(), 7);
    assert!(
        rows.iter()
            .all(|item| item.source_verify == "device_unverified")
    );
    let tool = rows.iter().find(|r| r.kind == "unknown").unwrap();
    let path = cat.verify_file(tool.file_id.as_ref().unwrap())?;
    assert_eq!(path.extension().unwrap(), "bin");
    assert_eq!(fs::read(path)?, b"inert");
    assert_eq!(cat.items(&s.batch_id, 6, 1)?.len(), 1);
    assert!(cat.items(&s.batch_id, 0, 257).is_err());
    Ok(())
}

#[test]
fn only_matching_roots_and_unchanged_files_can_be_retried() -> Result<()> {
    let Library {
        mut cat,
        input,
        _temp,
    } = Library::new()?;
    for path in [cat.media(), cat.root(), input.parent().unwrap()].map(PathBuf::from) {
        assert!(
            cat.inventory_source("overlap", &path, &Default::default())
                .is_err()
        );
    }
    fs::write(input.join("a.jpg"), "first")?;
    let b = cat
        .inventory_source("scan", &input, &Default::default())?
        .batch_id;
    let offline = input.with_extension("offline");
    fs::rename(&input, &offline)?;
    fs::create_dir(&input)?;
    fs::write(input.join("a.jpg"), "first")?;
    assert!(cat.start_import("changed", &b, &input).is_err());
    assert!(cat.start_import("moved", &b, &offline).is_err());
    fs::rename(&input, input.with_extension("other"))?;
    fs::rename(&offline, &input)?;
    let a = input.join("a.jpg");
    let modified = filetime::FileTime::from_last_modification_time(&a.metadata()?);
    fs::rename(&a, input.join("old"))?;
    fs::write(&a, "other")?;
    filetime::set_file_mtime(&a, modified)?;
    let failed = cat.start_import("changed", &b, &input)?;
    assert_eq!((failed.copied, failed.errors), (0, 1));
    assert!(snapshot(&cat.media().join("Originals")).is_empty());
    let fresh = cat
        .inventory_source("rescan", &input, &Default::default())?
        .batch_id;
    assert_eq!(cat.start_import("next", &fresh, &input)?.copied, 1);
    Ok(())
}

#[test]
fn cancelled_scans_are_not_receivable_partial_copies_resume_without_recounting() -> Result<()> {
    let Library {
        mut cat,
        input,
        _temp,
    } = Library::new()?;
    for name in ["a.jpg", "b.mov"] {
        fs::write(input.join(name), name)?;
    }
    let partial = cat.inventory_source_with("stop", &input, &Default::default(), |n| n == 0)?;
    assert!(!partial.enumeration_complete);
    assert!(
        cat.start_import("reject", &partial.batch_id, &input)
            .is_err()
    );
    let b = cat
        .inventory_source("scan", &input, &Default::default())?
        .batch_id;
    let stopped = cat.start_import_with("pause", &b, &input, |n| n == 0)?;
    assert_eq!(
        (stopped.state.as_str(), stopped.copied, stopped.pending),
        ("cancelled", 1, 1)
    );
    let finished = cat.start_import("resume", &b, &input)?;
    assert_eq!(
        (finished.state.as_str(), finished.copied, finished.pending),
        ("succeeded", 2, 0)
    );
    assert_eq!(cat.start_import("pause", &b, &input)?, stopped);
    assert_eq!(cat.import_report(&b)?, finished);
    Ok(())
}

#[test]
fn a_damaged_existing_original_is_never_trusted_or_overwritten() -> Result<()> {
    let Library {
        mut cat,
        input,
        _temp,
    } = Library::new()?;
    fs::write(input.join("a.jpg"), "abc")?;
    let first = cat
        .inventory_source("scan", &input, &Default::default())?
        .batch_id;
    assert_eq!(cat.start_import("start", &first, &input)?.copied, 1);
    let key = cat.items(&first, 0, 1)?.remove(0).file_id.unwrap();
    let bad = cat.verify_file(&key)?;
    fs::write(&bad, "123")?;
    let second = cat
        .inventory_source("again", &input, &Default::default())?
        .batch_id;
    let report = cat.start_import("repair", &second, &input)?;
    assert_eq!((report.copied, report.reused), (1, 0));
    assert_eq!(fs::read(bad)?, b"123");
    assert_eq!(fs::read(cat.verify_file(&key)?)?, b"abc");
    Ok(())
}

#[cfg(unix)]
#[test]
fn links_invalid_names_and_cycles_never_grant_access() -> Result<()> {
    use std::os::unix::fs::symlink;
    let Library {
        mut cat,
        input,
        _temp,
    } = Library::new()?;
    symlink(&input, input.join("loop"))?;
    symlink(cat.media(), input.join("external"))?;
    let redirected = input.with_extension("alias");
    symlink(&input, &redirected)?;
    assert!(
        cat.inventory_source("redirect", &redirected, &Default::default())
            .is_err()
    );
    // APFS rejects invalid UTF-8 before discovery can observe it. A literal
    // backslash is representable on both filesystems, but unsafe as a portable path.
    fs::write(input.join(r"bad\path.jpg"), b"bad")?;
    fs::write(input.join("nul.JPG"), b"bad")?;
    fs::write(input.join("ok.JPG"), b"good")?;
    let scan = cat.inventory_source("scan", &input, &Default::default())?;
    assert!(!scan.enumeration_complete);
    assert_eq!((scan.candidates, scan.excluded, scan.errors), (1, 2, 2));
    let report = cat.start_import("start", &scan.batch_id, &input)?;
    assert_eq!((report.copied, report.errors), (1, 2));
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn non_utf8_entry_is_reported_without_rewriting_its_name() -> Result<()> {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
    let Library {
        mut cat,
        input,
        _temp,
    } = Library::new()?;
    fs::write(input.join(OsStr::from_bytes(b"bad\xff.jpg")), b"bad")?;
    let scan = cat.inventory_source("invalid", &input, &Default::default())?;
    assert!(!scan.enumeration_complete);
    assert_eq!((scan.candidates, scan.errors), (0, 1));
    assert!(cat.items(&scan.batch_id, 0, 1)?[0].file_id.is_none());
    Ok(())
}

#[cfg(windows)]
#[test]
fn locked_source_and_busy_reusable_copy_can_be_retried_without_relocation() -> Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    let Library {
        mut cat,
        input,
        _temp,
    } = Library::new()?;
    let source = input.join("a.jpg");
    fs::write(&source, b"abc")?;
    let lock = |p: &std::path::Path| fs::File::options().read(true).share_mode(0).open(p);
    let held = lock(&source)?;
    let first = cat.inventory_source("scan", &input, &Default::default())?;
    assert_eq!((first.candidates, first.errors), (0, 1));
    drop(held);
    let report = cat.start_import("resume", &first.batch_id, &input)?;
    assert_eq!(report.copied, 1, "{:?}", cat.items(&first.batch_id, 0, 1)?);
    let key = cat.items(&first.batch_id, 0, 1)?.remove(0).file_id.unwrap();
    let saved = cat.verify_file(&key)?;
    let held = lock(&saved)?;
    let next = cat.inventory_source("next", &input, &Default::default())?;
    let report = cat.start_import("blocked", &next.batch_id, &input)?;
    assert_eq!((report.errors, report.copied, report.reused), (1, 0, 0));
    drop(held);
    assert_eq!(cat.verify_file(&key)?, saved);
    let report = cat.start_import("retry", &next.batch_id, &input)?;
    assert_eq!((report.copied, report.reused), (0, 1));
    assert_eq!(snapshot(&cat.media().join("Originals")).len(), 1);
    Ok(())
}
