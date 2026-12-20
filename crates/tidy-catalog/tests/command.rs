//! Exercise the actual command boundary, including stdout on partial failure.
use anyhow::Result;
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
};

struct Bench {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    index: PathBuf,
    media: PathBuf,
    source: String,
}

impl Bench {
    fn new() -> Result<Self> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let index = root.join("index");
        let media = root.join("media");
        let source = root.join("source");
        for path in [&index, &media, &source] {
            fs::create_dir(path)?;
        }
        let b = Self {
            _tmp: tmp,
            index,
            media,
            source: source.to_str().unwrap().to_owned(),
            root,
        };
        b.ok("init", &[])?;
        Ok(b)
    }
    fn invoke(&self, cmd: &str, args: &[&str]) -> Result<Output> {
        Ok(Command::new(env!("CARGO_BIN_EXE_mtidy-library"))
            .current_dir(&self.root)
            .arg(cmd)
            .arg(&self.index)
            .arg(&self.media)
            .args(args)
            .output()?)
    }
    fn ok(&self, cmd: &str, args: &[&str]) -> Result<Value> {
        let output = self.invoke(cmd, args)?;
        assert!(output.status.success(), "{cmd}: {output:?}");
        Ok(serde_json::from_slice(&output.stdout)?)
    }
    fn report(&self, cmd: &str, args: &[&str]) -> Result<Value> {
        let output = self.invoke(cmd, args)?;
        assert!(!output.status.success(), "{cmd}: {output:?}");
        Ok(serde_json::from_slice(&output.stdout)?)
    }
}

#[test]
fn operation_replay_lists_sources_and_signals_partial_intake() -> Result<()> {
    let b = Bench::new()?;
    fs::write(b.root.join("source/a.jpg"), b"ok")?;
    fs::write(b.root.join("source/b.mov"), b"")?;
    let request = &[b.source.as_str(), "--operation-id", "scan"];
    let scan = b.report("inventory", request)?;
    assert_eq!(scan["errors"], 1);
    assert_eq!(b.report("inventory", request)?, scan);
    let id = scan["batch_id"].as_str().unwrap();
    let list = b.ok("batches", &[])?;
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["batch_id"], id);
    let rows = b.ok("items", &[id, "1", "1"])?;
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["source_relpath"], "b.mov");
    assert_eq!(rows[0]["outcome"], "error");
    let request = &[b.source.as_str(), id, "--operation-id=receive"];
    let report = b.report("receive", request)?;
    assert_eq!(report["state"], "partial");
    assert_eq!(b.report("receive", request)?, report);
    assert_eq!(b.ok("items", &[id])?[0]["outcome"], "copied");
    let other = b.root.join("other");
    fs::create_dir(&other)?;
    assert!(
        !b.invoke(
            "inventory",
            &[other.to_str().unwrap(), "--operation-id", "scan"]
        )?
        .status
        .success()
    );
    Ok(())
}

#[test]
fn old_commands_work_and_conflicts_are_not_successful_exits() -> Result<()> {
    let b = Bench::new()?;
    fs::write(b.root.join("source/a.jpg"), b"one")?;
    let scan = b.ok("inventory", &[&b.source])?;
    let batch = scan["batch_id"].as_str().unwrap();
    b.ok("receive", &[&b.source, batch])?;
    b.ok("assemble", &[batch])?;
    let page = b.ok("page", &[])?;
    let item = &page["items"][0];
    let changes = json!([{"asset_id":item["asset_id"],"asset_rev":item["asset_rev"],"decision_rev":0,"action":"select"}]);
    fs::write(b.root.join("changes.json"), changes.to_string())?;
    let done = b.ok("decide", &["pick", "changes.json"])?;
    assert_eq!(done, b.ok("decide", &["pick", "changes.json"])?);
    let conflict = b.report("decide", &["stale", "changes.json"])?;
    assert_eq!(conflict["results"][0]["applied"], false);
    let query = json!({"query":{},"scope":"selected","representation":"originals"});
    fs::write(b.root.join("request.json"), query.to_string())?;
    fs::create_dir(b.root.join("delivery"))?;
    let request = &["delivery", "request.json", "--operation-id", "plan"];
    let preview = b.ok("plan", request)?;
    assert_eq!(preview, b.ok("plan", request)?);
    let request = &[
        preview["plan_id"].as_str().unwrap(),
        preview["digest"].as_str().unwrap(),
        "--operation-id",
        "deliver",
    ];
    let delivered = b.ok("deliver", request)?;
    assert_eq!(delivered["copied"], 1);
    assert_eq!(delivered, b.ok("deliver", request)?);
    fs::create_dir(b.root.join("snapshot"))?;
    let request = &["snapshot", "--operation-id", "save"];
    let snap = b.ok("snapshot", request)?;
    assert_eq!(snap, b.ok("snapshot", request)?);
    Ok(())
}

#[test]
fn malformed_invocations_do_not_open_or_migrate_a_library() -> Result<()> {
    let b = Bench::new()?;
    let db = Connection::open(b.index.join("catalog.sqlite"))?;
    db.pragma_update(None, "user_version", 1)?;
    drop(db);
    for (command, args) in [
        ("typo", vec![]),
        ("init", vec!["extra"]),
        ("receive", vec!["only-source"]),
        ("inventory", vec!["input", "--operation-id"]),
        ("decide", vec!["op", "missing.json"]),
        ("items", vec!["batch", "0", "257"]),
        (
            "inventory",
            vec!["x", "--operation-id=one", "--operation-id", "two"],
        ),
    ] {
        assert!(!b.invoke(command, &args)?.status.success());
    }
    assert!(
        !fs::read_dir(&b.index)?
            .flatten()
            .any(|f| f.file_name().to_string_lossy().starts_with("migration-"))
    );
    Ok(())
}
