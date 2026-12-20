//! W01 uses only independent synthetic local directories. No external phone,
//! synchronization service, network transport or real media are involved.
mod common;
use anyhow::Result;
use common::tempdir;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{fs, path::PathBuf};
use tempfile::TempDir;
use tidy_catalog::{
    Catalog, id,
    inbox::{BatchKey, InboxReceipt},
};

struct Fixture {
    index: TempDir,
    media: TempDir,
    source: TempDir,
}
fn item(path: &str, bytes: &[u8]) -> Value {
    json!({"path":path,"bytes":bytes.len(),"sha256":hex::encode(Sha256::digest(bytes))})
}
impl Fixture {
    fn new() -> Result<(Self, Catalog)> {
        let f = Self {
            index: tempdir()?,
            media: tempdir()?,
            source: tempdir()?,
        };
        fs::create_dir_all(f.dir().join("files/DCIM"))?;
        let catalog = Catalog::create(f.index.path(), f.media.path())?;
        Ok((f, catalog))
    }
    fn dir(&self) -> PathBuf {
        self.source.path().join("phone01/tuesday")
    }
    fn files(&self) -> PathBuf {
        self.dir().join("files/DCIM")
    }
    fn manifest(&self) -> Value {
        json!({"schema_version":1,"device_id":"phone01","batch_id":"tuesday","files":[item("DCIM/a.jpg",b"one"),item("DCIM/b.jpg",b"two")]})
    }
    fn write(&self, m: &Value) -> Result<()> {
        fs::write(self.dir().join("complete.json"), serde_json::to_vec(m)?)?;
        Ok(())
    }
    fn fill(&self) -> Result<()> {
        fs::write(self.files().join("a.jpg"), b"one")?;
        fs::write(self.files().join("b.jpg"), b"two")?;
        self.write(&self.manifest())
    }
    fn key(&self, c: &Catalog) -> Result<BatchKey> {
        Ok(c.inbox(self.source.path())?.rows[0].submission.clone())
    }
    fn receive(&self, c: &mut Catalog, key: &BatchKey) -> Result<InboxReceipt> {
        c.receive_inbox_with(&id(), self.source.path(), key, |_| true)
    }
    fn open(&self) -> Result<Catalog> {
        Catalog::open(self.index.path(), self.media.path())
    }
}

#[test]
fn no_admission_of_unfinished_mismatched_or_unlisted_bytes() -> Result<()> {
    let (f, mut c) = Fixture::new()?;
    let seq = c.change_seq()?;
    let source = f.source.path();
    assert_eq!(c.inbox(source)?.rows[0].state, "waiting");
    fs::write(f.files().join("a.jpg"), b"one")?;
    f.write(&f.manifest())?;
    let key = f.key(&c)?;
    assert!(f.receive(&mut c, &key).is_err());
    for data in [b"t".as_slice(), b"too", b"twoooo"] {
        fs::write(f.files().join("b.jpg"), data)?;
        assert!(f.receive(&mut c, &key).is_err());
    }
    f.fill()?;
    fs::write(f.files().join("other.partial"), b"unlisted")?;
    assert!(f.receive(&mut c, &key).is_err());
    assert_eq!(c.change_seq()?, seq);
    assert_eq!(c.stats()?.files, 0);
    assert!(c.batches()?.is_empty());
    assert_eq!(fs::read(f.files().join("other.partial"))?, b"unlisted");
    Ok(())
}

#[test]
fn registration_is_idempotent_and_manifest_bound_across_reopen_and_restore() -> Result<()> {
    let (f, mut c) = Fixture::new()?;
    f.fill()?;
    let key = f.key(&c)?;
    let r = c.receive_inbox_with("arrived", f.source.path(), &key, |_| true)?;
    let seq = c.change_seq()?;
    assert_eq!((r.files, r.bytes), (2, 6));
    assert_eq!(c.stats()?.device_unverified, 2);
    assert_eq!(c.stats()?.unassembled, 0);
    assert_eq!(c.stats()?.pending_backup, 2);
    assert_eq!(c.inbox(f.source.path())?.rows[0].receipt, Some(r.clone()));
    let mut reordered = f.manifest();
    reordered["files"].as_array_mut().unwrap().reverse();
    f.write(&reordered)?;
    assert_eq!(f.key(&c)?, key);
    assert_eq!(
        c.receive_inbox_with("arrived", f.source.path(), &key, |_| true)?,
        r
    );
    drop(c);
    let mut c = f.open()?;
    assert_eq!(f.receive(&mut c, &key)?, r);
    assert_eq!(c.change_seq()?, seq);
    assert_eq!(c.batches()?.len(), 1);
    assert_eq!(fs::read(f.files().join("a.jpg"))?, b"one");
    let snapshots = tempdir()?;
    let snap = c.snapshot("snap", snapshots.path())?;
    fs::remove_file(snapshots.path().join("catalog.sqlite"))?;
    let (index, media) = (tempdir()?, tempdir()?);
    let mut restored = Catalog::restore(
        snapshots.path(),
        &snap.digest,
        index.path(),
        media.path(),
        true,
    )?;
    assert_eq!(f.receive(&mut restored, &key)?, r);
    let mut conflict = f.manifest();
    conflict["files"][0] = item("DCIM/a.jpg", b"bad");
    f.write(&conflict)?;
    assert_eq!(c.inbox(f.source.path())?.rows[0].state, "blocked");
    assert!(f.receive(&mut c, &key).is_err());
    f.fill()?;
    let managed = c.file_path(&c.items(&r.import_id, 0, 5)?[0].file_id.clone().unwrap())?;
    fs::write(managed, b"bad")?;
    assert!(f.receive(&mut c, &key).is_err());
    assert_eq!(c.batches()?.len(), 1);
    Ok(())
}

#[test]
fn interruption_and_source_replacement_resume_only_verified_members() -> Result<()> {
    let (f, mut c) = Fixture::new()?;
    f.fill()?;
    let key = f.key(&c)?;
    let source = f.source.path();
    assert!(
        c.receive_inbox_with("pre", source, &key, |_| false)
            .is_err()
    );
    assert!(c.batches()?.is_empty());
    assert!(
        c.receive_inbox_with("pause", source, &key, |n| n < 3)
            .is_err()
    );
    assert_eq!(c.stats()?.files, 1);
    let row = &c.inbox(source)?.rows[0];
    assert_eq!(row.state, "paused");
    assert!(row.receipt.is_none());
    assert_eq!(row.remaining_bytes, 3);
    let batch = c.batches()?.remove(0);
    assert_eq!(batch.origin.as_deref(), Some("inbox"));
    assert!(
        c.start_import("bypass", &batch.batch_id, &f.dir().join("files"))
            .is_err()
    );
    drop(c);
    let mut c = f.open()?;
    fs::write(f.files().join("b.jpg"), b"xxx")?;
    assert!(f.receive(&mut c, &key).is_err());
    assert_eq!(c.stats()?.files, 1);
    f.fill()?;
    let r = f.receive(&mut c, &key)?;
    assert_eq!(c.batches()?.len(), 1);
    assert_eq!(c.stats()?.files, 2);
    assert_eq!(r.files, 2);
    assert_eq!(fs::read(f.files().join("b.jpg"))?, b"two");
    Ok(())
}

#[test]
fn a_last_moment_source_change_never_gets_a_first_receipt() -> Result<()> {
    for name in ["a.jpg", "incoming.partial"] {
        let (f, mut c) = Fixture::new()?;
        f.fill()?;
        let key = f.key(&c)?;
        let mut modified = false;
        assert!(
            c.receive_inbox_with("late", f.source.path(), &key, |n| {
                if n == 6 && !modified {
                    fs::write(f.files().join(name), b"late bytes").unwrap();
                    modified = true;
                }
                true
            })
            .is_err()
        );
        assert!(modified);
        assert_eq!(c.stats()?.files, 2);
        assert!(c.inbox(f.source.path())?.rows[0].receipt.is_none());
        fs::remove_file(f.files().join(name))?;
        f.fill()?;
        assert_eq!(f.receive(&mut c, &key)?.files, 2);
        assert_eq!(c.batches()?.len(), 1);
    }
    Ok(())
}

#[test]
fn changed_manifest_or_disconnect_after_preview_never_acknowledges() -> Result<()> {
    let (f, mut c) = Fixture::new()?;
    f.fill()?;
    let key = f.key(&c)?;
    let mut wrong = f.manifest();
    wrong["files"][1] = item("DCIM/b.jpg", b"changed");
    f.write(&wrong)?;
    assert!(f.receive(&mut c, &key).is_err());
    assert_eq!(c.stats()?.files, 0);
    f.fill()?;
    let mut gone = false;
    assert!(
        c.receive_inbox_with("interrupt", f.source.path(), &key, |n| {
            if n == 3 && !gone {
                fs::remove_file(f.files().join("b.jpg")).unwrap();
                gone = true;
            }
            true
        })
        .is_err()
    );
    assert!(gone);
    assert_eq!(c.stats()?.files, 1);
    assert!(c.inbox(f.source.path())?.rows[0].receipt.is_none());
    f.fill()?;
    let mut altered = false;
    assert!(
        c.receive_inbox_with("race", f.source.path(), &key, |n| {
            if n >= 4 && !altered {
                f.write(&wrong).unwrap();
                altered = true
            }
            true
        })
        .is_err()
    );
    assert!(altered);
    assert_eq!(c.inbox(f.source.path())?.rows[0].state, "blocked");
    f.fill()?;
    assert_eq!(f.receive(&mut c, &key)?.files, 2);
    assert_eq!(c.batches()?.len(), 1);
    Ok(())
}

#[test]
fn invalid_or_oversized_submissions_and_overlapping_roots_fail_closed() -> Result<()> {
    let (f, c) = Fixture::new()?;
    assert!(c.inbox(f.media.path()).is_err());
    assert!(c.inbox(f.index.path()).is_err());
    for path in [
        "../a.jpg",
        "/a.jpg",
        "C:/a.jpg",
        ".hidden.jpg",
        "DCIM/A.jpg",
        "DCIM/other.tmp",
        "DCIM/./a.jpg",
    ] {
        let mut m = f.manifest();
        m["files"][1] = item(path, b"xxx");
        f.write(&m)?;
        assert_eq!(c.inbox(f.source.path())?.rows[0].state, "blocked", "{path}");
    }
    for (field, value) in [
        ("schema_version", json!(2)),
        ("device_id", json!("other")),
        ("files", json!([])),
        ("batch_id", json!("other")),
        ("extra", json!(1)),
    ] {
        let mut m = f.manifest();
        m[field] = value;
        f.write(&m)?;
        assert_eq!(c.inbox(f.source.path())?.rows[0].state, "blocked");
    }
    let mut m = f.manifest();
    m["files"][0]["bytes"] = json!(i64::MAX - 3);
    f.write(&m)?;
    let listing = c.inbox(f.source.path())?;
    assert!(listing.capacity_warning);
    assert_eq!(listing.rows[0].state, "blocked");
    assert!(c.batches()?.is_empty());
    Ok(())
}

#[test]
fn same_batch_id_from_another_device_has_independent_receipt_not_another_copy() -> Result<()> {
    let (f, mut c) = Fixture::new()?;
    f.fill()?;
    let key = f.key(&c)?;
    let a = c.receive_inbox_with("a", f.source.path(), &key, |_| true)?;
    let dir = f.source.path().join("phone02/tuesday");
    fs::create_dir_all(dir.join("files/DCIM"))?;
    let mut m = f.manifest();
    m["device_id"] = json!("phone02");
    for name in ["a.jpg", "b.jpg"] {
        fs::copy(f.files().join(name), dir.join("files/DCIM").join(name))?;
    }
    fs::write(dir.join("complete.json"), serde_json::to_vec(&m)?)?;
    let key2 = c.inbox(f.source.path())?.rows[1].submission.clone();
    assert!(
        c.receive_inbox_with("a", f.source.path(), &key2, |_| true)
            .is_err()
    );
    let b = f.receive(&mut c, &key2)?;
    assert_ne!(a.receipt_id, b.receipt_id);
    assert_eq!(c.stats()?.files, 2);
    assert_eq!(c.batches()?.len(), 2);
    assert_eq!(c.import_report(&b.import_id)?.reused, 2);
    Ok(())
}
