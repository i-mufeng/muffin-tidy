//! Only in this unit-test binary. Parent terminates a separate writer process
//! without unwinding or executing destructors at each durability boundary.
use super::*;
use std::{
    env,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};
const ROOT: &str = "MUFFIN_TEST_KILL_LIBRARY";
const POINT: &str = "MUFFIN_TEST_KILL_STAGE";
const CONTENT: &[u8] = &[87; 160_000];

pub(super) fn checkpoint(name: &str) {
    if env::var(POINT).as_deref() == Ok(name) {
        let root = PathBuf::from(env::var_os(ROOT).unwrap());
        fs::write(root.join("ready"), name).unwrap();
        // Don't let a lost parent strand this process.
        thread::sleep(Duration::from_secs(60));
        panic!("test runner failed to kill writer");
    }
}

struct Fixture {
    _temp: tempfile::TempDir,
    index: PathBuf,
    media: PathBuf,
    input: PathBuf,
    root: PathBuf,
    batch: String,
}
impl Fixture {
    fn setup() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let index = root.join("index");
        let media = root.join("media");
        let input = root.join("input");
        for path in [&index, &media, &input] {
            fs::create_dir(path)?;
        }
        fs::write(input.join("a.jpg"), CONTENT)?;
        let mut cat = Catalog::create(&index, &media)?;
        let batch = cat
            .inventory_source("scan", &input, &Default::default())?
            .batch_id;
        Ok(Self {
            _temp: temp,
            root,
            index,
            media,
            input,
            batch,
        })
    }
    fn crash(point: &str) -> Result<Self> {
        let f = Self::setup()?;
        let mut child = Command::new(env::current_exe()?)
            .args(["--exact", "intake::faults::writer", "--nocapture"])
            .env(ROOT, &f.root)
            .env(POINT, point)
            .stdout(Stdio::null())
            .spawn()?;
        let started = Instant::now();
        while !f.root.join("ready").exists() {
            assert!(child.try_wait()?.is_none(), "child exited before {point}");
            if started.elapsed() > Duration::from_secs(30) {
                child.kill()?;
                child.wait()?;
                panic!("child did not reach {point}");
            }
            thread::sleep(Duration::from_millis(10));
        }
        child.kill()?;
        assert!(!child.wait()?.success());
        Ok(f)
    }
    fn open(&self) -> Result<Catalog> {
        Catalog::open(&self.index, &self.media)
    }
    fn check(&self, cat: &Catalog, count: i64) -> Result<()> {
        for table in ["files", "locations", "backup_pending"] {
            let actual: i64 =
                cat.conn
                    .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))?;
            assert_eq!(actual, count, "{table}");
        }
        let receipts: i64 = cat.conn.query_row(
            "SELECT count(*) FROM copy_operations WHERE phase='registered' AND receipt IS NOT NULL",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(receipts, count);
        let item = cat.items(&self.batch, 0, 1)?.remove(0);
        if count > 0 {
            let path = cat.verify_file(&item.file_id.unwrap())?;
            assert_eq!(fs::read(path)?, CONTENT);
            assert_eq!(item.outcome, "copied");
        } else {
            assert!(item.file_id.is_none());
        }
        Ok(())
    }
}

#[test]
fn writer() -> Result<()> {
    let Some(path) = env::var_os(ROOT) else {
        return Ok(());
    };
    let root = PathBuf::from(path);
    let mut cat = Catalog::open(&root.join("index"), &root.join("media"))?;
    let batch = cat.batches()?.remove(0).batch_id;
    let report = cat.start_import("start", &batch, &root.join("input"))?;
    panic!(
        "missed crash point: {report:?} {:?}",
        cat.items(&batch, 0, 1)?
    );
}

#[test]
fn kill_writer_at_each_durability_boundary() -> Result<()> {
    for point in ["reading", "verified", "published", "registered", "response"] {
        let f = Fixture::crash(point)?;
        let offline = f.root.join("offline");
        fs::rename(&f.input, &offline)?;
        for _ in 0..2 {
            let cat = f.open()?;
            f.check(&cat, i64::from(point != "reading"))?;
            let status = cat.import_report(&f.batch)?;
            assert_eq!(
                status.state,
                if point == "reading" {
                    "blocked"
                } else {
                    "succeeded"
                },
                "{point}"
            );
            let registered = tidy_fixtures::snapshot(&f.media.join("Originals")).len();
            assert_eq!(registered, usize::from(point != "reading"), "{point}");
        }
        fs::rename(offline, &f.input)?;
        let mut cat = f.open()?;
        let result = cat.start_import("start", &f.batch, &f.input)?;
        assert_eq!(
            result.state,
            "succeeded",
            "{point} {:?}",
            cat.items(&f.batch, 0, 1)?
        );
        let seq = cat.change_seq()?;
        assert_eq!(cat.start_import("start", &f.batch, &f.input)?, result);
        assert_eq!(cat.change_seq()?, seq);
        f.check(&cat, 1)?;
        assert!(tidy_fixtures::snapshot(&f.media.join(".staging")).is_empty());
        assert_eq!(tidy_fixtures::snapshot(&f.media.join("Originals")).len(), 1);
    }
    Ok(())
}

#[test]
fn unknown_targets_and_replaced_stages_survive_reopen() -> Result<()> {
    for point in ["reading", "verified", "published"] {
        let f = Fixture::crash(point)?;
        let conn = Connection::open(f.index.join(crate::DATABASE))?;
        let rel: String = conn.query_row(
            if point == "reading" {
                "SELECT staged_path FROM copy_operations"
            } else {
                "SELECT final_path FROM copy_operations"
            },
            [],
            |r| r.get(0),
        )?;
        drop(conn);
        let target = safe_path(&f.media, &rel)?;
        fs::create_dir_all(target.parent().unwrap())?;
        if target.exists() {
            fs::rename(&target, f.root.join("previous"))?;
        }
        // A byte-identical occupant still does not prove ownership.
        fs::write(&target, CONTENT)?;
        for _ in 0..2 {
            let mut cat = f.open()?;
            f.check(&cat, 0)?;
            let report = cat.start_import("start", &f.batch, &f.input)?;
            assert_eq!(report.errors, 1);
            f.check(&cat, 0)?;
            assert_eq!(fs::read(&target)?, CONTENT);
        }
    }
    Ok(())
}

#[test]
fn registration_failure_stops_batch_and_can_be_reconciled() -> Result<()> {
    let f = Fixture::setup()?;
    fs::write(f.input.join("b.mov"), b"later")?;
    let batch = {
        let mut cat = f.open()?;
        let batch = cat
            .inventory_source("scan2", &f.input, &Default::default())?
            .batch_id;
        cat.conn.execute_batch("CREATE TRIGGER fail_registration BEFORE INSERT ON files BEGIN SELECT RAISE(ABORT,'database or disk full'); END;")?;
        let error = cat.start_import("start", &batch, &f.input).unwrap_err();
        assert!(
            error.to_string().contains("database or disk full"),
            "{error:#}"
        );
        assert_eq!(tidy_fixtures::snapshot(&f.media.join("Originals")).len(), 1);
        assert_eq!(cat.import_report(&batch)?.pending, 2);
        cat.conn.execute_batch("DROP TRIGGER fail_registration;")?;
        assert!(
            cat.inventory_source("new", &f.input, &Default::default())
                .is_err()
        );
        assert!(cat.start_import("different", &batch, &f.input).is_err());
        batch
    };
    for _ in 0..2 {
        let cat = f.open()?;
        let report = cat.import_report(&batch)?;
        assert_eq!((report.copied, report.pending), (1, 1));
    }
    let mut cat = f.open()?;
    assert_eq!(cat.start_import("start", &batch, &f.input)?.copied, 2);
    assert_eq!(tidy_fixtures::snapshot(&f.media.join("Originals")).len(), 2);
    Ok(())
}

#[test]
fn media_space_exhaustion_blocks_before_writes() -> Result<()> {
    let f = Fixture::setup()?;
    let mut cat = f.open()?;
    cat.conn
        .execute("UPDATE import_items SET bytes=?", [i64::MAX])?;
    let report = cat.start_import("full", &f.batch, &f.input)?;
    assert_eq!((report.state.as_str(), report.pending), ("blocked", 1));
    assert!(tidy_fixtures::snapshot(&f.media.join(".staging")).is_empty());
    f.check(&cat, 0)?;
    Ok(())
}

#[test]
fn retry_reclaims_owned_partial_before_capacity_check() -> Result<()> {
    let f = Fixture::crash("reading")?;
    let mut cat = f.open()?;
    let stages = f.media.join(".staging");
    assert_eq!(tidy_fixtures::snapshot(&stages).len(), 1);
    let other = stages.join("unrelated.partial");
    fs::write(&other, b"others")?;
    cat.conn
        .execute("UPDATE import_items SET bytes=?", [i64::MAX])?;
    let report = cat.start_import("start", &f.batch, &f.input)?;
    assert_eq!(report.state, "blocked");
    assert_eq!(tidy_fixtures::snapshot(&stages).len(), 1);
    assert_eq!(fs::read(other)?, b"others");
    Ok(())
}
