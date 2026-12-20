//! Black-box comparison against the signed-off v0.1.7 behaviours.
//! No fixture loader or diagnostic code is linked into mtidy.
use chrono::{DateTime, Local};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};
use tempfile::TempDir;
use tidy_fixtures::{MTIME, Row, populate, record, seed, snapshot};

fn stamp() -> String {
    DateTime::from_timestamp(MTIME, 0)
        .unwrap()
        .with_timezone(&Local)
        .format("%Y%m%d%H%M%S")
        .to_string()
}

fn target_name(date: &str, prefix: &str, seq: &str, source: &str) -> String {
    let ext = source.rsplit_once('.').unwrap().1;
    format!(
        "{}/{}/{}-{}-{}.{}",
        &date[..4],
        &date[4..6],
        prefix,
        date,
        seq,
        ext
    )
}

struct Case {
    dir: TempDir,
    src: PathBuf,
    dst: PathBuf,
}

impl Case {
    fn new(id: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let src = root.join("test photos");
        let dst = root.join("target");
        populate(id, &src);
        seed(id, &src, &dst, &stamp());
        Self { dir, src, dst }
    }

    fn cmd(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mtidy"));
        command
            .current_dir(self.dir.path())
            .env_remove("MTIDY_LOG")
            .args(["--log-format", "json", "--progress=false", "--summary"]);
        command
    }

    fn run(&self, id: &str, flags: &[&str]) -> Value {
        let mut cmd = self.cmd();
        cmd.args(["--log-level", "debug"]).args(flags);
        if id == "G05" {
            cmd.arg("-s")
                .arg(self.src.join("nested"))
                .arg("-s")
                .arg(&self.src)
                .arg("-t");
        } else {
            cmd.arg(&self.src);
        }
        let output = cmd.arg(&self.dst).output().unwrap();
        let raw = self.parse(output, i32::from(id == "G05"));
        let summary = &raw["summary"];
        assert_eq!(summary["failed"], 0, "{raw}");
        assert_eq!(summary["scan_errors"], u64::from(id == "G05"));
        assert_eq!(summary["incomplete_pairs"], 0);
        assert_eq!(summary["dry_run"], flags.contains(&"--dry-run"));
        raw
    }

    // Keep the original structured events without timestamps, absolute roots
    // or unrelated dependency logs. A file outside the test tree must fail.
    fn parse(&self, output: Output, code: i32) -> Value {
        assert_eq!(output.status.code(), Some(code), "{output:?}");
        let mut events = vec![];
        let mut summary = None;
        for line in String::from_utf8(output.stdout).unwrap().lines() {
            let event: Value = serde_json::from_str(line).unwrap();
            let mut fields = event["fields"].clone();
            if event["target"] == "mtidy::summary" {
                assert!(summary.replace(fields).is_none());
                continue;
            }
            if !matches!(
                fields["message"].as_str(),
                Some(
                    "预演导出"
                        | "导出文件"
                        | "目标已存在相同文件"
                        | "跳过批内重复"
                        | "LivePhoto 配对成功"
                        | "跳过空文件"
                )
            ) {
                continue;
            }
            for key in ["src", "dst", "image", "video", "path"] {
                if let Some(path) = fields[key].as_str() {
                    let root = if key == "dst" { &self.dst } else { &self.src };
                    let name = Path::new(path)
                        .strip_prefix(root)
                        .unwrap()
                        .to_str()
                        .unwrap();
                    fields[key] = Value::String(name.replace('\\', "/"));
                }
            }
            events.push(fields);
        }
        json!({"summary":summary.unwrap(), "events":events})
    }
}

fn expected(id: &str, input: &BTreeMap<String, String>) -> Vec<Row> {
    let edge = DateTime::parse_from_rfc3339("2024-02-01T00:00:00+08:00")
        .unwrap()
        .with_timezone(&Local)
        .format("%Y%m%d%H%M%S")
        .to_string();
    include_str!("fixtures/library-v1/cli.tsv")
        .lines()
        .filter(|line| line.starts_with(id))
        .enumerate()
        .map(|(input_order, line)| {
            let [
                _,
                source,
                role,
                pair_reason,
                time_source,
                result,
                prefix,
                seq,
            ]: [&str; 8] = line
                .split_whitespace()
                .collect::<Vec<_>>()
                .try_into()
                .unwrap();
            let date = match source {
                "dated.jpg" | "dated.mov" => "20240506123456".to_string(),
                "edge.mp4" => edge.clone(),
                _ => stamp(),
            };
            Row {
                input_order,
                source: source.into(),
                role: role.into(),
                pair_reason: pair_reason.into(),
                time_source: time_source.into(),
                result: result.into(),
                relative_target: (prefix != "-").then(|| target_name(&date, prefix, seq, source)),
                digest: input[source].clone(),
                warning_code: (result == "error").then(|| "empty-media".into()),
            }
        })
        .collect()
}

/// Existing-file events only carry the destination. G04 and G07 reserve
/// exactly one such slot whose first matching source is known beforehand.
fn rows(input: &BTreeMap<String, String>, raw: &Value) -> Vec<Row> {
    let events = raw["events"].as_array().unwrap();
    input
        .iter()
        .enumerate()
        .map(|(input_order, (source, digest))| {
            let pair = events
                .iter()
                .find(|e| e["image"] == source.as_str() || e["video"] == source.as_str());
            let copy = events.iter().find(|e| e["src"] == source.as_str());
            let empty = events
                .iter()
                .any(|e| e["path"] == source.as_str() && e["message"] == "跳过空文件");
            let (result, event) = match copy {
                Some(e) if e["message"] == "跳过批内重复" => ("duplicate", Some(e)),
                Some(e) => ("copied", Some(e)),
                None if empty => ("error", None),
                None => (
                    "existing",
                    Some(
                        events
                            .iter()
                            .find(|e| e["message"] == "目标已存在相同文件")
                            .unwrap(),
                    ),
                ),
            };
            let relative_target = event.and_then(|e| e["dst"].as_str()).map(str::to_owned);
            let video = source.ends_with(".mov") || source.ends_with(".mp4");
            let embedded = pair.is_none()
                && relative_target
                    .as_ref()
                    .is_some_and(|d| d.contains("/Lpo-"));
            let role = match (pair.is_some(), video, embedded) {
                (true, true, _) => "motion",
                (true, false, _) => "still",
                (_, _, true) => "embedded",
                (_, true, _) => "video",
                _ => "photo",
            };
            // The v0.1.7 event does not expose a matcher enum. Distinguish the
            // known ID-bearing samples only after the CLI actually paired them.
            let reason = match pair {
                Some(e) if matches!(e["image"].as_str(), Some("one/id.jpg" | "two/id.jpg")) => {
                    "repeated-id-local"
                }
                Some(e) if e["image"] == "a/shot.jpg" => "id",
                Some(_) => "name",
                None if embedded => "embedded",
                _ => "none",
            };
            let time = match (role, event.and_then(|e| e["time_source"].as_str())) {
                ("motion", _) => "anchor",
                (_, Some("ExifDateTime")) if video => "quicktime",
                (_, Some("ExifDateTime")) => "exif",
                (_, Some("FileModified")) => "mtime",
                (_, None) if result != "copied" => "mtime",
                _ => panic!("unexpected time evidence: {event:?}"),
            };
            Row {
                input_order,
                source: source.clone(),
                role: role.into(),
                pair_reason: reason.into(),
                time_source: time.into(),
                relative_target,
                digest: digest.clone(),
                result: result.into(),
                warning_code: empty.then(|| "empty-media".into()),
            }
        })
        .collect()
}

fn tree(root: &Path) -> (BTreeMap<String, String>, Vec<PathBuf>) {
    let directories = walkdir::WalkDir::new(root)
        .sort_by_file_name()
        .into_iter()
        .map(Result::unwrap)
        .filter(|e| !e.file_type().is_file())
        .map(|e| e.path().strip_prefix(root).unwrap().to_path_buf())
        .collect();
    (snapshot(root), directories)
}

#[test]
fn verify_library_v1() {
    for &id in tidy_fixtures::CASES.iter().filter(|&&id| id != "G06") {
        let case = Case::new(id);
        let input = snapshot(&case.src);
        let before = tree(case.dir.path());
        let expected_rows = expected(id, &input);
        let preview = case.run(id, &["--dry-run"]);
        assert_eq!(
            tree(case.dir.path()),
            before,
            "{id} dry-run changed the filesystem"
        );
        let preview_rows = rows(&input, &preview);
        let mut expected_output = snapshot(&case.dst);
        let initial_output = expected_output.clone();
        for row in &expected_rows {
            if row.result == "copied" {
                assert!(
                    expected_output
                        .insert(row.relative_target.clone().unwrap(), row.digest.clone())
                        .is_none()
                );
            }
        }
        let actual = case.run(id, &[]);
        let normalized = rows(&input, &actual);
        let finished = tree(case.dir.path());
        let output = snapshot(&case.dst);
        let replay = case.run(id, &[]);
        record(
            id,
            "cli-0.1.7",
            &json!({
                "preview":preview, "actual":actual, "replay":replay,
                "expected":expected_rows,
                "logical_items":normalized.iter().filter(|r| r.role != "motion" && r.result != "error").count(),
                "target_before":initial_output, "target_after":output, "target_retry":snapshot(&case.dst)
            }),
            &normalized,
        );
        assert_eq!(preview_rows, expected_rows, "{id}: {preview}");
        assert_eq!(normalized, expected_rows, "{id}: {actual}");
        for stat in [
            "scanned",
            "exported",
            "skipped_duplicate",
            "existing",
            "scan_errors",
        ] {
            assert_eq!(actual["summary"][stat], preview["summary"][stat]);
        }
        let n = |result: &str| normalized.iter().filter(|r| r.result == result).count();
        assert_eq!(actual["summary"]["scanned"], input.len() - n("error"));
        assert_eq!(actual["summary"]["exported"], n("copied"));
        assert_eq!(actual["summary"]["skipped_duplicate"], n("duplicate"));
        assert_eq!(actual["summary"]["existing"], n("existing"));
        assert_eq!(output, expected_output, "{id}");
        assert_eq!(replay["summary"]["exported"], 0);
        assert_eq!(replay["summary"]["existing"], n("existing") + n("copied"));
        assert_eq!(tree(case.dir.path()), finished);
        assert_eq!(snapshot(&case.src), input);
    }
}

#[test]
fn reordered_roots_keep_all_pair_members() {
    let case = Case::new("G02");
    let input = snapshot(&case.src);
    let out = case
        .cmd()
        .args(["--log-level", "debug", "-s"])
        .arg(case.src.join("two"))
        .arg("-s")
        .arg(case.src.join("b"))
        .arg("-s")
        .arg(&case.src)
        .arg("-t")
        .arg(&case.dst)
        .output()
        .unwrap();
    let raw = case.parse(out, 0);
    assert_eq!(raw["summary"]["scanned"], input.len());
    assert_eq!(raw["summary"]["exported"], input.len());
    let rows = rows(&input, &raw);
    let target = snapshot(&case.dst);
    assert_eq!(target.len(), input.len());
    for row in &rows {
        assert_eq!(target[row.relative_target.as_ref().unwrap()], row.digest);
    }
    for (photo, motion) in [
        ("a/shot.jpg", "b/renamed.mov"),
        ("one/id.jpg", "one/id.mov"),
        ("two/id.jpg", "two/id.mov"),
        ("triple/A.jpg", "triple/A.mov"),
        ("alpha.jpg", "alpha.mov"),
        ("beta.jpg", "beta.mov"),
    ] {
        let stem = |source: &str| {
            Path::new(
                rows.iter()
                    .find(|r| r.source == source)
                    .unwrap()
                    .relative_target
                    .as_ref()
                    .unwrap(),
            )
            .with_extension("")
        };
        assert_eq!(stem(photo), stem(motion));
        assert!(
            raw["events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["image"] == photo && e["video"] == motion),
            "{photo} must pair with {motion}"
        );
    }
}

#[test]
fn late_collision_must_not_overwrite_or_split_the_new_pair() {
    let case = Case::new("G04");
    let input = snapshot(&case.src);
    let before = tree(case.dir.path());
    assert_eq!(case.run("G04", &["--dry-run"])["summary"]["exported"], 1);
    assert_eq!(tree(case.dir.path()), before);
    let conflict = case
        .dst
        .join(target_name(&stamp(), "Lpo", "01", "live.mov"));
    fs::write(conflict, b"unrelated video").unwrap();
    let mut expected = snapshot(&case.dst);
    for (name, digest) in &input {
        expected.insert(target_name(&stamp(), "Lpo", "02", name), digest.clone());
    }
    assert_eq!(case.run("G04", &[])["summary"]["exported"], 2);
    assert_eq!(snapshot(&case.dst), expected);
    assert_eq!(case.run("G04", &[])["summary"]["exported"], 0);
    assert_eq!(snapshot(&case.dst), expected);
    assert_eq!(snapshot(&case.src), input);
}

#[test]
fn dedup_and_conflict_flags_are_independent() {
    for (flags, copied, existing, duplicate) in [
        (vec![], 0, 1, 1),
        (vec!["--no-dedup"], 0, 2, 0),
        (vec!["--no-conflict-check"], 1, 0, 1),
        (vec!["--no-dedup", "--no-conflict-check"], 2, 0, 0),
    ] {
        let case = Case::new("G07");
        let input = snapshot(&case.src);
        let mut expected = snapshot(&case.dst);
        let mut next = 2;
        for _ in 0..2 {
            let before = tree(case.dir.path());
            let mut preview_flags = flags.clone();
            preview_flags.push("--dry-run");
            let preview = case.run("G07", &preview_flags);
            assert_eq!(tree(case.dir.path()), before);
            let actual = case.run("G07", &flags);
            for raw in [&preview, &actual] {
                assert_eq!(raw["summary"]["exported"], copied);
                assert_eq!(raw["summary"]["existing"], existing);
                assert_eq!(raw["summary"]["skipped_duplicate"], duplicate);
                let names: Vec<_> = raw["events"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|e| e["dst"].as_str())
                    .collect();
                let want: Vec<_> = (0..existing)
                    .map(|_| target_name(&stamp(), "Img", "01", "a.jpg"))
                    .chain(
                        (next..next + copied)
                            .map(|n| target_name(&stamp(), "Img", &format!("{n:02}"), "a.jpg")),
                    )
                    .collect();
                assert_eq!(names, want);
            }
            for n in next..next + copied {
                expected.insert(
                    target_name(&stamp(), "Img", &format!("{n:02}"), "a.jpg"),
                    input["a.jpg"].clone(),
                );
            }
            next += copied;
            assert_eq!(snapshot(&case.dst), expected);
            assert_eq!(snapshot(&case.src), input);
        }
    }
    let case = Case::new("G07");
    fs::rename(
        case.dst.join(target_name(&stamp(), "Img", "01", "a.jpg")),
        case.dst.join("unrelated.jpg"),
    )
    .unwrap();
    let result = case.run("G07", &[]);
    assert_eq!(result["summary"]["exported"], 1);
    assert_eq!(result["summary"]["existing"], 0);
    assert_eq!(result["summary"]["skipped_duplicate"], 1);
}

#[test]
fn positional_paths_false_overrides_and_config_errors() {
    let case = Case::new("G08");
    let before = tree(case.dir.path());
    for output in [
        case.cmd()
            .arg("--dry-run")
            .current_dir(&case.src)
            .arg(&case.dst)
            .output()
            .unwrap(),
        case.cmd()
            .arg("--dry-run")
            .arg(&case.dst)
            .arg("-s")
            .arg(&case.src)
            .output()
            .unwrap(),
    ] {
        let preview = case.parse(output, 0);
        assert_eq!(preview["summary"]["dry_run"], true);
        assert_eq!(preview["summary"]["exported"], 2);
        assert_eq!(tree(case.dir.path()), before);
    }
    let invalid = case
        .cmd()
        .arg(&case.src)
        .arg(&case.dst)
        .arg("-t")
        .arg(&case.dst)
        .output()
        .unwrap();
    assert_eq!(invalid.status.code(), Some(2));
    assert_eq!(tree(case.dir.path()), before);

    let config = case.dir.path().join("mtidy.toml");
    fs::write(
        &config,
        "[general]\ndry_run=true\nrecursive=true\n[logging]\nlevel='off'\n",
    )
    .unwrap();
    let from_env = case
        .cmd()
        .env("MTIDY_LOG", "info")
        .arg(&case.src)
        .arg(&case.dst)
        .output()
        .unwrap();
    let preview = case.parse(from_env, 0);
    assert_eq!(preview["summary"]["dry_run"], true);
    assert_eq!(preview["events"].as_array().unwrap().len(), 2);
    assert!(snapshot(&case.dst).is_empty());
    let flags = case
        .cmd()
        .env("MTIDY_LOG", "info")
        .args(["--dry-run=false", "--recursive=false", "--log-level", "off"])
        .arg(&case.src)
        .arg(&case.dst)
        .output()
        .unwrap();
    let actual = case.parse(flags, 0);
    assert_eq!(actual["summary"]["dry_run"], false);
    assert_eq!(actual["summary"]["exported"], 1);
    assert_eq!(actual["events"], json!([]));
    assert_eq!(
        snapshot(&case.dst),
        BTreeMap::from([(
            target_name(&stamp(), "Img", "01", "a.jpg"),
            snapshot(&case.src)["a.jpg"].clone()
        )])
    );

    fs::write(config, "[general]\ndry_run=").unwrap();
    let before = tree(case.dir.path());
    let invalid = case
        .cmd()
        .args(["--log-file", "must-not-exist.log"])
        .arg(&case.src)
        .arg(&case.dst)
        .output()
        .unwrap();
    assert_eq!(invalid.status.code(), Some(2));
    assert!(invalid.stdout.is_empty());
    assert_eq!(tree(case.dir.path()), before);
}

#[test]
fn failed_first_copy_cannot_consume_duplicate() {
    let case = Case::new("G07");
    let year = case.dst.join(&stamp()[..4]);
    fs::rename(&year, case.dst.join("unrelated")).unwrap();
    fs::write(year, b"blocks first destination").unwrap();
    filetime::set_file_mtime(
        case.src.join("b.jpg"),
        filetime::FileTime::from_unix_time(1_500_000_000, 0),
    )
    .unwrap();
    let mut expected = snapshot(&case.dst);
    let raw = case.parse(
        case.cmd().arg(&case.src).arg(&case.dst).output().unwrap(),
        1,
    );
    assert_eq!(raw["summary"]["failed"], 1);
    assert_eq!(raw["summary"]["exported"], 1);
    assert_eq!(raw["summary"]["skipped_duplicate"], 0);
    let fallback = DateTime::from_timestamp(1_500_000_000, 0)
        .unwrap()
        .with_timezone(&Local)
        .format("%Y%m%d%H%M%S")
        .to_string();
    expected.insert(
        target_name(&fallback, "Img", "01", "b.jpg"),
        snapshot(&case.src)["b.jpg"].clone(),
    );
    assert_eq!(snapshot(&case.dst), expected);
}

#[test]
fn invalid_timescale_does_not_erase_a_valid_creation_timestamp() {
    let case = Case::new("G03");
    let path = case.src.join("invalid.mov");
    let mut bytes = fs::read(&path).unwrap();
    let offset = bytes.windows(4).position(|b| b == b"mvhd").unwrap() + 8;
    bytes[offset..offset + 4].copy_from_slice(&3_415_065_600u32.to_be_bytes());
    fs::write(&path, bytes).unwrap();
    let raw = case.run("G03", &[]);
    assert_eq!(raw["summary"]["exported"], 7);
    let date = DateTime::from_timestamp(3_415_065_600 - 2_082_844_800, 0)
        .unwrap()
        .with_timezone(&Local)
        .format("%Y%m%d%H%M%S")
        .to_string();
    let output = target_name(&date, "Vdo", "01", "invalid.mov");
    assert_eq!(
        snapshot(&case.dst)[&output],
        snapshot(&case.src)["invalid.mov"]
    );
}

#[cfg(windows)]
#[test]
fn windows_source_aliases_cannot_bypass_overlap_checks() {
    let case = Case::new("G05");
    let link = case.dir.path().join("source link");
    let source = snapshot(&case.src);
    let short = tidy_fixtures::short_alias(&case.src);
    let junction = tidy_fixtures::junction(&case.src, &link);
    record(
        "G05",
        "cli-windows-capabilities",
        &json!({
            "junction":junction,
            "short_alias":short.is_some(),
            "skip_reason":short.is_none().then_some("volume supplied no separate 8.3 name")
        }),
        &[],
    );
    for alias in [short, junction.then_some(link)].into_iter().flatten() {
        let dst = alias.join("new folder");
        let log = alias.join("run.log");
        let before = tree(case.dir.path());
        for output in [
            case.cmd().arg(&case.src).arg(&dst).output().unwrap(),
            case.cmd()
                .arg(&alias)
                .arg(case.src.join("nested"))
                .output()
                .unwrap(),
            case.cmd()
                .arg(&case.src)
                .arg(&case.dst)
                .arg("--log-file")
                .arg(&log)
                .output()
                .unwrap(),
        ] {
            assert_eq!(output.status.code(), Some(2), "{output:?}");
            assert_eq!(tree(case.dir.path()), before);
        }
        let result = case.cmd().arg(&alias).arg(&case.dst).output().unwrap();
        let raw = case.parse(result, 1); // empty.jpg
        assert_eq!(raw["summary"]["scan_errors"], 1);
        assert_eq!(
            snapshot(&case.dst),
            BTreeMap::from([(
                target_name(&stamp(), "Img", "01", "nested/one.jpg"),
                source["nested/one.jpg"].clone()
            )])
        );
        assert_eq!(snapshot(&case.src), source);
    }
}

#[test]
fn complete_pair_after_gap_precedes_free_and_partial_slots() {
    for partial in [true, false] {
        let case = Case::new("G04");
        if !partial {
            let dir = case.dst.join(&stamp()[..4]);
            fs::rename(dir, case.dir.path().join("unrelated")).unwrap();
        }
        for name in ["live.jpg", "live.mov"] {
            let path = case.dst.join(target_name(&stamp(), "Lpo", "03", name));
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::copy(case.src.join(name), path).unwrap();
        }
        let before = tree(case.dir.path());
        for flags in [vec!["--dry-run"], vec![]] {
            let raw = case.run("G04", &flags);
            assert_eq!(raw["summary"]["existing"], 2);
            assert_eq!(raw["summary"]["exported"], 0);
            assert_eq!(tree(case.dir.path()), before);
        }
    }
}
