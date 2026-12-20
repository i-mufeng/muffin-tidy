use anyhow::{Result, bail};
use std::io::{self, Cursor, Read};
use tempfile::tempdir;
use tidy_catalog::{
    Catalog, id,
    intake::portable::{Device, Entry, Stream},
};

fn file(path: &str) -> Entry {
    Entry {
        path: path.into(),
        gap: false,
    }
}
struct Phone {
    bytes: Vec<Vec<u8>>,
    fail: Option<usize>,
    length: Option<u64>,
    late: bool,
    opens: Vec<usize>,
}
impl Phone {
    fn new(items: &[&[u8]]) -> Self {
        Self {
            bytes: items.iter().map(|p| p.to_vec()).collect(),
            fail: None,
            length: None,
            late: false,
            opens: Vec::new(),
        }
    }
}
struct Reply(Cursor<Vec<u8>>, bool);
impl Read for Reply {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.0.read(buf)?;
        if self.1 && n == 0 {
            return Err(io::Error::other("lost final callback"));
        }
        Ok(n)
    }
}
impl Device for Phone {
    fn open(&mut self, index: usize) -> Result<Stream<'_>> {
        self.opens.push(index);
        if self.fail == Some(index) {
            bail!("disconnect")
        }
        let data = self.bytes[index].clone();
        Ok(Stream {
            bytes: self.length.unwrap_or(data.len() as u64),
            reader: Box::new(Reply(Cursor::new(data), self.late)),
        })
    }
}

#[test]
fn disconnect_preserves_members_regrant_matches_by_path_and_receipts_are_immutable() -> Result<()> {
    let (index, media) = (tempdir()?, tempdir()?);
    let mut cat = Catalog::create(index.path(), media.path())?;
    let mut entries = vec![
        file("DCIM/A/a.jpg"),
        file("DCIM/B/a.jpg"),
        file("DCIM/B/a.xmp"),
    ];
    let mut dev = Phone::new(&[b"abc", b"def", b""]);
    dev.fail = Some(1);
    let first = cat.receive_portable("first", "phone", &entries, None, &mut dev, |_| true)?;
    assert_eq!((first.copied, first.errors, first.pending), (1, 1, 1));
    assert_eq!(cat.stats()?.files, 1);
    let batch = &first.batch_id;
    let details = cat.portable_items(batch, 0, 100)?;
    assert!(
        details[0]
            .actual
            .as_ref()
            .unwrap()
            .starts_with("Originals/")
    );
    assert_eq!(details[0].callback, "received");
    assert_eq!(details[1].callback, "error");
    assert_eq!(details[2].callback, "pending");
    drop(cat);
    let mut cat = Catalog::open(index.path(), media.path())?;
    entries.reverse();
    let mut fresh = Phone::new(&[b"", b"def", b"xyz"]);
    let changed =
        cat.receive_portable("bad", "phone", &entries, Some(batch), &mut fresh, |_| true)?;
    assert_eq!(changed.state, "partial");
    assert_eq!(fresh.opens, [2]);
    assert_eq!(cat.stats()?.files, 1);
    fresh.bytes[2] = b"abc".to_vec();
    let finish =
        cat.receive_portable("fresh", "phone", &entries, Some(batch), &mut fresh, |_| {
            true
        })?;
    assert_eq!(finish.state, "succeeded");
    assert_eq!(cat.stats()?.files, 3);
    let items = cat.portable_items(batch, 0, 100)?;
    assert_ne!(items[0].actual, items[1].actual);
    assert_eq!(items[0].callback, "matched");
    assert!(
        cat.items(batch, 0, 50)?
            .iter()
            .all(|i| i.source_verify == "device_unverified")
    );
    cat.assemble(batch)?;
    let prior = fresh.opens.len();
    let replay = cat.receive_portable("first", "phone", &entries, None, &mut fresh, |_| true)?;
    assert_eq!(first, replay);
    assert_eq!(fresh.opens.len(), prior);
    assert_eq!(cat.portable_history()?.len(), 1);
    assert!(
        cat.receive_portable(
            "other",
            "changed",
            &entries,
            Some(batch),
            &mut fresh,
            |_| true
        )
        .is_err()
    );
    assert!(
        cat.receive_portable(
            "other",
            "phone",
            &entries[..1],
            Some(batch),
            &mut fresh,
            |_| true
        )
        .is_err()
    );
    fresh.bytes[2] = b"XYZ".to_vec();
    assert_eq!(
        cat.receive_portable(
            "changed",
            "phone",
            &entries,
            Some(batch),
            &mut fresh,
            |_| true
        )?
        .state,
        "partial"
    );
    drop(cat);
    let cat = Catalog::open(index.path(), media.path())?;
    assert_eq!(cat.portable_history()?[0].state, "partial");
    assert_eq!(cat.portable_items(batch, 0, 1)?[0].callback, "error");
    Ok(())
}

#[test]
fn stream_errors_and_low_space_never_admit_partial_or_wrong_bytes() -> Result<()> {
    let (index, media) = (tempdir()?, tempdir()?);
    let mut cat = Catalog::create(index.path(), media.path())?;
    for (len, late) in [
        (0, false),
        (1, false),
        (48, false),
        (i64::MAX as u64, false),
        (3, true),
    ] {
        let mut dev = Phone::new(&[b"abc"]);
        dev.length = Some(len);
        dev.late = late;
        let batch =
            cat.receive_portable(&id(), "phone", &[file("A.jpg")], None, &mut dev, |_| true)?;
        assert_eq!(batch.errors, 1);
        assert_eq!(cat.stats()?.files, 0);
        assert!(
            cat.portable_items(&batch.batch_id, 0, 1)?[0]
                .actual
                .is_none()
        );
    }
    let mut dev = Phone::new(&[b"abc"]);
    let mut polls = 0;
    let entries = [file("camera.jpg")];
    let first = cat.receive_portable("cancel", "phone", &entries, None, &mut dev, |_| {
        polls += 1;
        polls < 3
    })?;
    assert_eq!(first.state, "cancelled");
    assert_eq!(cat.stats()?.files, 0);
    let resumed = cat.receive_portable(
        "resume",
        "phone",
        &entries,
        Some(&first.batch_id),
        &mut dev,
        |_| true,
    )?;
    assert_eq!(resumed.copied, 1);
    assert_eq!(cat.stats()?.files, 1);
    Ok(())
}

#[test]
fn gaps_and_unknowns_are_visible_and_invalid_paths_never_become_inputs() -> Result<()> {
    let (index, media) = (tempdir()?, tempdir()?);
    let mut cat = Catalog::create(index.path(), media.path())?;
    let mut dev = Phone::new(&[b"first", b"duplicate"]);
    for paths in [
        vec![file("same.jpg"), file("same.jpg")],
        vec![file("../unsafe.jpg")],
        vec![file("/outside.jpg")],
    ] {
        assert!(
            cat.receive_portable(&id(), "d", &paths, None, &mut dev, |_| true)
                .is_err()
        );
    }
    assert!(cat.portable_history()?.is_empty());
    let result = cat.receive_portable(
        "unknown",
        "d",
        &[file("readme.txt")],
        None,
        &mut dev,
        |_| true,
    )?;
    assert_eq!(result.excluded, 1);
    assert_ne!(result.state, "succeeded");
    assert!(dev.opens.is_empty());
    let entries = [
        file("photos/a.jpg"),
        Entry {
            path: "locked".into(),
            gap: true,
        },
    ];
    let report = cat.receive_portable("gaps", "d", &entries, None, &mut dev, |_| true)?;
    assert_eq!(report.state, "partial");
    assert!(!report.enumeration_complete);
    assert_eq!(
        cat.portable_items(&report.batch_id, 0, 1)?[0].callback,
        "gap"
    );
    assert_eq!(cat.stats()?.files, 1);
    assert!(
        cat.receive_portable(
            "bad",
            "d",
            &entries,
            Some(&report.batch_id),
            &mut dev,
            |_| true
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn interrupted_reconnect_never_inherits_prior_success() -> Result<()> {
    // The writer exits without dropping the connection or running any cleanup.
    // This checks process interruption, not physical loss of power.
    const KEY: &str = "MUFFIN_TEST_PORTABLE_RECONNECT_ROOT";
    let entries = [file("A.jpg"), file("B.jpg")];
    let mut phone = Phone::new(&[b"one", b"two"]);
    if let Some(root) = std::env::var_os(KEY) {
        let root = std::path::PathBuf::from(root);
        let mut c = Catalog::open(&root.join("index"), &root.join("media"))?;
        let b = c.portable_history()?.remove(0);
        c.receive_portable(
            "interrupt",
            "phone",
            &entries,
            Some(&b.batch_id),
            &mut phone,
            |n| {
                if n == 1 {
                    std::process::exit(71)
                }
                true
            },
        )?;
        panic!("did not reach second item")
    }
    let temp = tempdir()?;
    let index = temp.path().join("index");
    let media = temp.path().join("media");
    for path in [&index, &media] {
        std::fs::create_dir(path)?
    }
    let mut c = Catalog::create(&index, &media)?;
    let batch = c
        .receive_portable("first", "phone", &entries, None, &mut phone, |_| true)?
        .batch_id;
    drop(c);
    let status = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "interrupted_reconnect_never_inherits_prior_success",
        ])
        .env(KEY, temp.path())
        .status()?;
    assert_eq!(status.code(), Some(71));
    let mut c = Catalog::open(&index, &media)?;
    let history = c.portable_history()?;
    assert_eq!(history[0].state, "blocked");
    let rows = c.portable_items(&batch, 0, 2)?;
    assert_eq!(rows[0].callback, "matched");
    assert_eq!(rows[1].callback, "checking");
    assert!(
        c.receive_portable(
            "interrupt",
            "phone",
            &entries,
            Some(&batch),
            &mut phone,
            |_| true
        )
        .is_err()
    );
    let next = c.receive_portable("retry", "phone", &entries, Some(&batch), &mut phone, |_| {
        true
    })?;
    assert_eq!(next.state, "succeeded");
    assert_eq!(c.stats()?.files, 2);
    Ok(())
}
