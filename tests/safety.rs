use filetime::{FileTime, set_file_mtime};
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
};
use tempfile::TempDir;

struct Fixture {
    root: TempDir,
    src: PathBuf,
    dst: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        // tempfile creates dot-prefixed roots. These must not hide selected sources.
        let root = TempDir::new().unwrap();
        let src = root.path().join("原片");
        let dst = root.path().join("export");
        fs::create_dir(&src).unwrap();
        Self { root, src, dst }
    }
    fn cmd(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_mtidy"));
        cmd.current_dir(self.root.path())
            .env_remove("MTIDY_LOG")
            .arg(&self.src)
            .arg(&self.dst);
        cmd
    }
    fn run(&self, args: &[&str]) -> Output {
        let output = self.cmd().args(args).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }
    fn add(&self, path: &str, bytes: &[u8]) {
        let f = self.src.join(path);
        fs::create_dir_all(f.parent().unwrap()).unwrap();
        fs::write(&f, bytes).unwrap();
        set_file_mtime(&f, FileTime::from_unix_time(1_700_000_000, 0)).unwrap();
    }
    fn exported(&self) -> Vec<PathBuf> {
        walkdir::WalkDir::new(&self.dst)
            .sort_by_file_name()
            .into_iter()
            .map(|e| e.unwrap())
            .filter(|e| e.file_type().is_file())
            .map(|e| e.into_path())
            .collect()
    }
}

fn names(output: Output) -> Vec<String> {
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str::<serde_json::Value>(s).unwrap())
        .filter_map(|x| x["fields"]["dst"].as_str().map(String::from))
        .collect()
}

#[test]
fn external_exports_and_logs_do_not_enter_libraries_or_snapshots() {
    for marker in [".muffin-root", "bootstrap.json"] {
        let mut t = Fixture::new();
        t.add("kept.jpg", b"original");
        let managed = t.root.path().join("protected");
        fs::create_dir(&managed).unwrap();
        fs::write(managed.join(marker), b"reserved").unwrap();
        let log = managed.join("file.log");
        let output = t.cmd().arg("--log-file").arg(&log).output().unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert!(!log.exists());
        t.dst = managed.join("uncreated");
        assert_eq!(t.cmd().output().unwrap().status.code(), Some(2));
        assert!(!t.dst.exists());

        t.dst = t.root.path().join("normal");
        let month = t.dst.join("2023/11");
        fs::create_dir_all(&month).unwrap();
        let existing = month.join(marker);
        fs::write(&existing, b"reserved").unwrap();
        assert!(!t.cmd().output().unwrap().status.success());
        assert_eq!(t.exported(), vec![existing]);
    }
}

#[test]
fn live_photo_backfill_and_different_partner() {
    let t = Fixture::new();
    t.add("a.jpg", b"image");
    t.add("a.MOV", &short_mov(1));
    t.run(&[]);
    let pair = t.exported();
    assert_eq!(pair.len(), 2);
    let img = &pair[0];
    let mov = &pair[1];
    assert_eq!(img.file_stem(), mov.file_stem());
    assert!(
        img.file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("Lpo-")
    );
    fs::remove_file(mov).unwrap();
    t.run(&[]);
    assert_eq!(fs::read(mov).unwrap(), short_mov(1));
    t.add("b.jpg", b"image");
    t.add("b.MOV", &short_mov(2));
    t.run(&[]);
    assert_eq!(fs::read(mov).unwrap(), short_mov(1));
    assert_eq!(t.exported().len(), 4);
    t.run(&[]);
    assert_eq!(t.exported().len(), 4);
}

#[test]
fn conflict_on_second_member_never_truncates_video() {
    for args in [&[][..], &["--no-conflict-check"][..]] {
        let t = Fixture::new();
        t.add("a.jpg", b"main");
        t.add("a.MOV", &short_mov(3));
        t.run(&[]);
        let old = t.exported();
        fs::remove_file(&old[0]).unwrap();
        fs::write(&old[1], b"old").unwrap();
        t.run(args);
        assert_eq!(fs::read(&old[1]).unwrap(), b"old");
        assert!(!old[0].exists());
        let current = t.exported();
        assert_eq!(current.len(), 3);
        assert_eq!(current[1].file_stem(), current[2].file_stem());
        assert_eq!(fs::read(&current[2]).unwrap(), short_mov(3));
    }
}

#[test]
fn dry_run_and_real_assign_identical_names_and_valid_json() {
    let t = Fixture::new();
    t.add("a.jpg", b"first");
    t.add("b.JPG", b"second");
    let preview = names(t.run(&[
        "--dry-run",
        "--log-file",
        "preview.txt",
        "--log-format",
        "json",
    ]));
    assert!(!t.dst.exists() && !t.root.path().join("preview.txt").exists());
    assert_eq!(preview.len(), 2);
    assert_ne!(preview[0], preview[1]);
    let output = t.run(&["--log-format", "json", "--log-file", "run.jsonl"]);
    assert_eq!(
        output.stdout,
        fs::read(t.root.path().join("run.jsonl")).unwrap()
    );
    assert_eq!(preview, names(output));
}

#[test]
fn source_isolation_and_log_no_clobber() {
    let t = Fixture::new();
    t.add("photo.jpg", b"preserve");
    let source = t.src.join("photo.jpg");
    let existing = t.root.path().join("old.log");
    fs::write(&existing, b"keep").unwrap();
    for path in [&source, &existing, &t.src.join("unexpected.log")] {
        assert!(
            !t.cmd()
                .arg("--log-file")
                .arg(path)
                .output()
                .unwrap()
                .status
                .success()
        );
        assert!(
            t.cmd()
                .args(["--dry-run", "--log-file"])
                .arg(path)
                .output()
                .unwrap()
                .status
                .success()
        );
    }
    for target in [&t.src, &t.src.join("new/sub"), &t.root.path().to_path_buf()] {
        assert!(
            !Command::new(env!("CARGO_BIN_EXE_mtidy"))
                .arg(&t.src)
                .arg(target)
                .output()
                .unwrap()
                .status
                .success()
        );
    }
    assert_eq!(fs::read(source).unwrap(), b"preserve");
    assert_eq!(fs::read(existing).unwrap(), b"keep");
    assert!(
        !t.src.join("new").exists() && !t.src.join("unexpected.log").exists() && !t.dst.exists()
    );
}

#[test]
fn all_sources_checked_before_writing() {
    let t = Fixture::new();
    t.add("a.jpg", b"orig");
    let second = t.root.path().join("two");
    fs::create_dir(&second).unwrap();
    let dst = second.join("out");
    let result = Command::new(env!("CARGO_BIN_EXE_mtidy"))
        .arg("-s")
        .arg(&t.src)
        .arg("-s")
        .arg(&second)
        .arg("-t")
        .arg(&dst)
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(2));
    assert!(!dst.exists());
}

#[test]
fn config_defaults_explicit_overrides_and_invalid_config() {
    let t = Fixture::new();
    t.add("a.jpg", b"jpg");
    t.add("folder/b.jpg", b"nested");
    t.add(".hidden/c.jpg", b"hidden");
    let file = t.root.path().join("mtidy.toml");
    fs::write(
        &file,
        "[general]\ndry_run=true\nrecursive=false\n[logging]\nformat='json'\nfile=''\n",
    )
    .unwrap();
    assert_eq!(names(t.run(&[])).len(), 1);
    assert_eq!(names(t.run(&["--recursive", "--include-hidden"])).len(), 3);
    assert!(!t.dst.exists());
    fs::write(file, "[general]\ndry_run=").unwrap();
    assert_eq!(t.cmd().output().unwrap().status.code(), Some(2));
    assert!(!t.dst.exists());
}

#[test]
fn no_dedup_and_no_conflict_check_do_not_override_each_other() {
    let t = Fixture::new();
    t.add("a.jpg", b"a");
    t.add("b.jpg", b"a");
    t.run(&["--no-dedup"]);
    assert_eq!(t.exported().len(), 1);
    t.run(&["--no-conflict-check"]);
    assert_eq!(t.exported().len(), 2);
    t.run(&["--no-dedup", "--no-conflict-check"]);
    assert_eq!(t.exported().len(), 4);
}

fn jpeg_with_app1(payload: &[u8]) -> Vec<u8> {
    let mut jpeg = b"\xff\xd8\xff\xe0\0\x04\0\0\xff\xe1".to_vec();
    jpeg.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
    jpeg.extend_from_slice(payload);
    jpeg.extend_from_slice(b"\xff\xd9");
    jpeg.resize(4096, 0);
    jpeg
}

#[test]
fn valid_xmp_and_malformed_segment_lengths() {
    let t = Fixture::new();
    let mut motion=jpeg_with_app1(b"http://ns.adobe.com/xap/1.0/\0<rdf GCamera:MotionPhoto='1' GCamera:MicroVideoOffset='16' />");
    motion.extend_from_slice(b"\0\0\0\x10ftypmp42\0\0\0\0");
    t.add("motion.jpg", &motion);
    t.add("zero.jpg", b"\xff\xd8\xff\xe1\0\0!\xff\xd9");
    t.add("one.jpg", b"\xff\xd8\xff\xe1\0\x01!\xff\xd9");
    t.run(&[]);
    assert_eq!(t.exported().len(), 3);
    assert_eq!(
        t.exported()
            .iter()
            .filter(|p| p.file_name().unwrap().to_str().unwrap().starts_with("Lpo-"))
            .count(),
        1
    );
}

fn exif_jpeg(ts: &str) -> Vec<u8> {
    let mut payload =
        b"Exif\0\0II\x2a\0\x08\0\0\0\x01\0\x03\x90\x02\0\x14\0\0\0\x1a\0\0\0\0\0\0\0".to_vec();
    payload.extend_from_slice(ts.as_bytes());
    payload.push(0);
    jpeg_with_app1(&payload)
}

#[test]
fn exif_date_overrides_mtime_and_anchors_both_members() {
    let t = Fixture::new();
    t.add("p.jpg", &exif_jpeg("2024:05:06 12:34:56"));
    t.add("p.mov", &short_mov(4));
    t.run(&[]);
    assert!(t.dst.join("2024/05/Lpo-20240506123456-01.jpg").is_file());
    assert!(t.dst.join("2024/05/Lpo-20240506123456-01.mov").is_file());
}

#[test]
fn export_exit_codes_distinguish_partial_and_total_failure() {
    let t = Fixture::new();
    t.add("a.jpg", &exif_jpeg("2024:05:06 12:34:56"));
    fs::create_dir(&t.dst).unwrap();
    fs::write(t.dst.join("2024"), b"reserved").unwrap();
    assert_eq!(t.cmd().output().unwrap().status.code(), Some(2));
    t.add("b.jpg", &exif_jpeg("2025:05:06 12:34:56"));
    assert_eq!(t.cmd().output().unwrap().status.code(), Some(1));
    assert_eq!(fs::read(t.dst.join("2024")).unwrap(), b"reserved");
    assert!(t.dst.join("2025/05/Img-20250506123456-01.jpg").is_file());
}

#[cfg(unix)]
#[test]
fn existing_symlink_in_destination_must_not_redirect_to_source() {
    let t = Fixture::new();
    t.add("a.jpg", &exif_jpeg("2024:05:06 12:34:56"));
    fs::create_dir(&t.dst).unwrap();
    std::os::unix::fs::symlink(&t.src, t.dst.join("2024")).unwrap();
    assert_eq!(t.cmd().output().unwrap().status.code(), Some(2));
    assert!(!t.src.join("05").exists());
}

#[test]
fn json_summary_respects_summary_flag_independently_of_log_level() {
    let t = Fixture::new();
    t.add("one.jpg", b"hello");
    for level in ["warn", "error", "off"] {
        let out = t.run(&[
            "--log-format",
            "json",
            "--log-level",
            level,
            "--dry-run",
            "--summary",
        ]);
        let summary: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(summary["fields"]["exported"], 1);
        assert_eq!(summary["fields"]["failed"], 0);
    }
    assert!(
        t.run(&[
            "--log-format",
            "json",
            "--log-level",
            "warn",
            "--summary=false",
            "--dry-run"
        ])
        .stdout
        .is_empty()
    );
}

#[test]
fn empty_companion_is_reported_without_losing_the_image() {
    let t = Fixture::new();
    t.add("one.jpg", b"hello");
    t.add("one.mov", b"");
    assert_eq!(t.cmd().output().unwrap().status.code(), Some(1));
    assert_eq!(t.exported().len(), 1);
    assert_eq!(fs::read(&t.exported()[0]).unwrap(), b"hello");
}

#[cfg(windows)]
#[test]
fn hidden_file_and_directory_require_explicit_opt_in() {
    let t = Fixture::new();
    t.add("hidden.jpg", b"a");
    t.add("invisible/x.jpg", b"b");
    for name in ["hidden.jpg", "invisible"] {
        assert!(
            Command::new("attrib.exe")
                .arg("+H")
                .arg(t.src.join(name))
                .status()
                .unwrap()
                .success()
        );
    }
    assert!(names(t.run(&["--log-format", "json", "--dry-run"])).is_empty());
    assert_eq!(
        names(t.run(&["--include-hidden", "--log-format", "json", "--dry-run"])).len(),
        2
    );
}

#[cfg(windows)]
#[test]
fn target_case_variation_does_not_duplicate_content() {
    let t = Fixture::new();
    let jpg = exif_jpeg("2024:05:06 12:34:56");
    t.add("one.jpg", &jpg);
    fs::create_dir_all(t.dst.join("2024/05")).unwrap();
    fs::write(t.dst.join("2024/05/IMG-20240506123456-01.JPG"), &jpg).unwrap();
    t.run(&[]);
    assert_eq!(t.exported().len(), 1);
}

fn atom(name: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut result = ((data.len() + 8) as u32).to_be_bytes().to_vec();
    result.extend_from_slice(name);
    result.extend_from_slice(data);
    result
}
fn track(ms: u32) -> Vec<u8> {
    let mut mvhd = [0u8; 100];
    mvhd[12..16].copy_from_slice(&1000u32.to_be_bytes());
    mvhd[16..20].copy_from_slice(&ms.to_be_bytes());
    let mut moov = atom(b"mvhd", &mvhd);
    let mut tkhd = [0u8; 84];
    tkhd[76..78].copy_from_slice(&480u16.to_be_bytes());
    tkhd[80..82].copy_from_slice(&360u16.to_be_bytes());
    let mut trak = atom(b"tkhd", &tkhd);
    trak.extend(atom(b"mdia", &atom(b"hdlr", b"\0\0\0\0\0\0\0\0vide")));
    moov.extend(atom(b"trak", &trak));
    moov
}
fn short_mov(marker: u8) -> Vec<u8> {
    let mut bytes = quicktime(&track(3000));
    *bytes.last_mut().unwrap() = marker;
    bytes
}
fn quicktime(body: &[u8]) -> Vec<u8> {
    let mut movie = atom(b"ftyp", b"qt  \0\0\0\0qt  ");
    movie.extend(atom(b"moov", body));
    movie.extend(atom(b"mdat", &[0u8; 8192]));
    movie
}

#[test]
fn unspecified_quicktime_time_uses_mtime_and_valid_time_is_preserved() {
    for (created, year) in [(0u32, "2023"), (3_415_065_600u32, "2012")] {
        let t = Fixture::new();
        let mut body = vec![0u8; 100];
        body[4..8].copy_from_slice(&created.to_be_bytes());
        body[12..16].copy_from_slice(&1000u32.to_be_bytes());
        t.add("test.mov", &quicktime(&atom(b"mvhd", &body)));
        t.run(&[]);
        assert!(t.dst.join(year).is_dir(), "{:?}", t.exported());
    }
}

fn identified_mov(id: &str, nested: bool) -> Vec<u8> {
    let mut keys = b"\0\0\0\0\0\0\0\x01".to_vec();
    keys.extend(atom(b"mdta", b"com.apple.quicktime.content.identifier"));
    let mut data = b"\0\0\0\x01\0\0\0\0".to_vec();
    data.extend(id.as_bytes());
    let mut meta = atom(b"keys", &keys);
    meta.extend(atom(
        b"ilst",
        &atom(&1u32.to_be_bytes(), &atom(b"data", &data)),
    ));
    let mut moov = track(3000);
    if nested {
        meta.splice(..0, [0u8; 4]);
        moov.extend(atom(b"udta", &atom(b"meta", &meta)));
    } else {
        moov.extend(atom(b"meta", &meta));
    }
    quicktime(&moov)
}
#[test]
fn apple_makernote_and_xmp_only_match_the_corresponding_identifier() {
    let id = "D72EBF6F-AB86-4FDA-8E21-728FFA54D852";
    let mut exif=hex::decode("4578696600004d4d002a00000008000187690004000000010000001a000000000001927c0007000000450000002c00000000").unwrap();
    exif.extend_from_slice(b"Apple iOS\0\0\x01MM\0\x01\0\x11\0\x02\0\0\0\x25\0\0\0\x20\0\0\0\0");
    exif.extend_from_slice(id.as_bytes());
    exif.push(0);
    let xmp =
        |key: &str| format!("http://ns.adobe.com/xap/1.0/\0<rdf {key} = '{id}'/>").into_bytes();
    for (payload, expected) in [
        (exif, 2),
        (xmp("apple-fi:Identifier"), 2),
        (xmp("MonumentIdentifier"), 0),
        (xmp("xmpMM:InstanceIdentifier"), 0),
    ] {
        for nested in [false, true] {
            let t = Fixture::new();
            t.add("shot.jpg", &jpeg_with_app1(&payload));
            t.add("movie.mov", &identified_mov(id, nested));
            t.run(&[]);
            assert_eq!(
                t.exported()
                    .iter()
                    .filter(|p| p.file_name().unwrap().to_str().unwrap().starts_with("Lpo-"))
                    .count(),
                expected
            );
        }
    }
}

#[test]
fn long_or_invalid_video_and_residual_xmp_remain_independent() {
    let t = Fixture::new();
    t.add("long.jpg", b"photo");
    t.add("long.mov", &quicktime(&track(120_000)));
    t.add("short.jpg", b"other");
    t.add("short.mov", b"broken");
    t.add(
        "stripped.jpg",
        &jpeg_with_app1(b"http://ns.adobe.com/xap/1.0/\0<rdf GCamera:MotionPhoto='1' />"),
    );
    t.run(&[]);
    let exported = t.exported();
    assert_eq!(exported.len(), 5);
    assert!(
        exported
            .iter()
            .all(|f| !f.file_name().unwrap().to_string_lossy().starts_with("Lpo-"))
    );
}

#[test]
fn identical_id_cannot_hide_video_with_no_track() {
    let t = Fixture::new();
    t.add(
        "one.jpg",
        &jpeg_with_app1(b"http://ns.adobe.com/xap/1.0/\0<rdf apple-fi:Identifier='matching-id'/>"),
    );
    let mut broken = identified_mov("matching-id", false);
    let offset = broken.windows(4).position(|b| b == b"trak").unwrap();
    broken[offset..offset + 4].copy_from_slice(b"free");
    t.add("two.mov", &broken);
    t.run(&[]);
    let exported = t.exported();
    assert_eq!(exported.len(), 2);
    assert!(
        exported
            .iter()
            .all(|p| !p.file_name().unwrap().to_string_lossy().starts_with("Lpo-"))
    );
}

#[test]
fn log_cannot_block_creation_of_target() {
    let t = Fixture::new();
    t.add("one.jpg", b"photo");
    let target = t.dst.join("deep");
    let status = Command::new(env!("CARGO_BIN_EXE_mtidy"))
        .arg(&t.src)
        .arg(&target)
        .arg("--log-file")
        .arg(&t.dst)
        .output()
        .unwrap()
        .status;
    assert_eq!(status.code(), Some(2));
    assert!(!t.dst.exists());
    #[cfg(windows)]
    {
        let status = t
            .cmd()
            .arg("--log-file")
            .arg(t.root.path().join("EXPORT"))
            .output()
            .unwrap()
            .status;
        assert_eq!(status.code(), Some(2));
        assert!(!t.dst.exists());
    }
}

#[cfg(windows)]
#[test]
fn short_and_extended_paths_have_identical_isolation_rules() {
    let t = Fixture::new();
    let deep = |root: &std::path::Path| {
        root.join("a".repeat(110))
            .join("b".repeat(110))
            .join("deep")
    };
    let nested = deep(&t.src);
    fs::create_dir_all(&nested).unwrap();
    fs::write(nested.join("a.jpg"), b"photo").unwrap();
    let run = |src: &std::path::Path, dst: &std::path::Path| {
        Command::new(env!("CARGO_BIN_EXE_mtidy"))
            .arg(src)
            .arg(dst)
            .output()
            .unwrap()
            .status
            .code()
    };
    assert_eq!(run(&t.src, &nested), Some(2));
    assert_eq!(run(&t.src, &nested.join("new")), Some(2));
    assert_eq!(run(&nested, &t.src), Some(2));
    for dst in [
        &nested.join("report.log"),
        &t.src.join("logs").join("test.log"),
    ] {
        assert_eq!(
            t.cmd()
                .arg("--log-file")
                .arg(dst)
                .output()
                .unwrap()
                .status
                .code(),
            Some(2)
        );
        assert!(!dst.exists());
    }
    assert!(!nested.join("new").exists());
    assert_eq!(fs::read_dir(&nested).unwrap().count(), 1);
    let dest = deep(&t.dst);
    let preview = Command::new(env!("CARGO_BIN_EXE_mtidy"))
        .arg(&t.src)
        .arg(&dest)
        .args(["--dry-run", "--log-format", "json"])
        .output()
        .unwrap();
    assert!(preview.status.success() && !dest.exists());
    let predicted = names(preview);
    assert_eq!(predicted.len(), 1);
    assert_eq!(run(&t.src, &dest), Some(0));
    assert_eq!(fs::read(&predicted[0]).unwrap(), b"photo");
    assert_eq!(run(&t.src, &dest), Some(0));
    assert_eq!(t.exported().len(), 1);
}

#[test]
fn sidecars_survive_repeat_import_and_pair_repair() {
    let t = Fixture::new();
    t.add("pair.jpg", b"photo");
    t.add("pair.mov", &short_mov(7));
    t.add("independent.jpg", b"other");
    t.run(&[]);
    let original = t.exported();
    for path in &original {
        if path.extension().unwrap() == "jpg" {
            fs::write(path.with_extension("xmp"), b"restore").unwrap();
            fs::write(path.with_extension("json"), b"metadata").unwrap();
        }
    }
    t.run(&[]);
    assert_eq!(t.exported().len(), 7);
    let video = original
        .iter()
        .find(|p| p.extension().unwrap() == "mov")
        .unwrap();
    fs::remove_file(video).unwrap();
    t.run(&[]);
    assert_eq!(fs::read(video).unwrap(), short_mov(7));
    assert_eq!(fs::read(video.with_extension("xmp")).unwrap(), b"restore");
    assert_eq!(t.exported().len(), 7);

    let still = original
        .iter()
        .find(|p| p.file_name().unwrap().to_string_lossy().starts_with("Img-"))
        .unwrap();
    fs::remove_file(still).unwrap();
    t.run(&[]);
    assert!(!still.exists(), "a sidecar-only stem stays reserved");
    assert_eq!(t.exported().len(), 7);
}

#[test]
fn multi_source_pairs_once_even_with_overlapping_sources() {
    let t = Fixture::new();
    t.add(
        "a/shot.jpg",
        &jpeg_with_app1(b"http://ns.adobe.com/xap/1.0/\0<x apple-fi:Identifier='group-id'/>"),
    );
    t.add("b/renamed.mov", &identified_mov("group-id", false));
    let a = t.src.join("a");
    let b = t.src.join("b");
    for sources in [vec![&a, &b], vec![&t.src, &b], vec![&b, &a, &t.src]] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_mtidy"));
        for source in sources {
            cmd.arg("-s").arg(source);
        }
        let output = cmd
            .arg("-t")
            .arg(&t.dst)
            .args([
                "--dry-run",
                "--log-format",
                "json",
                "--no-dedup",
                "--no-conflict-check",
            ])
            .output()
            .unwrap();
        assert!(output.status.success());
        let paths = names(output);
        assert_eq!(paths.len(), 2);
        assert!(paths.iter().all(|path| path.contains("Lpo-")));
    }
}

#[test]
fn repeated_ids_only_pair_when_same_directory_and_stem_are_unambiguous() {
    let t = Fixture::new();
    for name in ["a", "b"] {
        t.add(
            &format!("{name}/shot.jpg"),
            &jpeg_with_app1(b"http://ns.adobe.com/xap/1.0/\0<x apple-fi:Identifier='group-id'/>"),
        );
        t.add(
            &format!("{name}/shot.mov"),
            &identified_mov("group-id", false),
        );
    }
    t.run(&[]);
    assert_eq!(t.exported().len(), 2);
    assert!(
        t.exported()
            .iter()
            .all(|p| p.file_name().unwrap().to_string_lossy().starts_with("Lpo-"))
    );
}

#[test]
fn closed_stdout_does_not_stop_copy_or_file_log() {
    use std::process::Stdio;
    for format in ["text", "json"] {
        let t = Fixture::new();
        t.add("photo.jpg", b"photo");
        let mut child = t
            .cmd()
            .args([
                "--progress=false",
                "--log-format",
                format,
                "--log-file",
                "report.log",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        drop(child.stdout.take());
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(t.exported().len(), 1);
        assert!(
            fs::read_to_string(t.root.path().join("report.log"))
                .unwrap()
                .contains("导出文件")
        );
    }
}

fn v1_header() -> Vec<u8> {
    let mut mvhd = [0u8; 112];
    mvhd[0] = 1;
    mvhd[4..12].copy_from_slice(&3_415_065_600u64.to_be_bytes());
    mvhd[20..24].copy_from_slice(&1000u32.to_be_bytes());
    mvhd[24..32].copy_from_slice(&3000u64.to_be_bytes());
    atom(b"mvhd", &mvhd)
}

#[test]
fn version_one_movie_header_supports_archive_dates_and_pairing() {
    let t = Fixture::new();
    let mut moov = v1_header();
    // Preserve the synthetic video track after replacing its v0 movie header.
    moov.extend_from_slice(&track(3000)[108..]);
    t.add("archived.mp4", &quicktime(&moov));
    t.add("pair.jpg", b"photo");
    t.add("pair.mov", &quicktime(&moov));
    t.run(&[]);
    assert!(t.dst.join("2012/03").is_dir());
    let names = t.exported();
    assert_eq!(
        names
            .iter()
            .filter(|p| p.file_name().unwrap().to_string_lossy().starts_with("Lpo-"))
            .count(),
        2
    );
}

#[test]
fn explicit_creation_date_precedes_movie_epoch() {
    let t = Fixture::new();
    let mut keys = b"\0\0\0\0\0\0\0\x01".to_vec();
    keys.extend(atom(b"mdta", b"com.apple.quicktime.creationdate"));
    let mut meta = atom(b"keys", &keys);
    let text = b"\0\0\0\x01\0\0\0\0\x32\x30\x32\x31-05-12T11:12:00+0800";
    meta.extend(atom(
        b"ilst",
        &atom(&1u32.to_be_bytes(), &atom(b"data", text)),
    ));
    let mut moov = v1_header();
    moov.extend(atom(b"meta", &meta));
    t.add("explicit.mov", &quicktime(&moov));
    t.run(&[]);
    assert!(t.dst.join("2021/05").is_dir());
}

#[test]
fn same_id_with_zero_time_scale_must_not_pair() {
    let t = Fixture::new();
    t.add(
        "one.jpg",
        &jpeg_with_app1(b"http://ns.adobe.com/xap/1.0/\0<x apple-fi:Identifier='matching-id'/>"),
    );
    let mut invalid = identified_mov("matching-id", false);
    let offset = invalid.windows(4).position(|b| b == b"mvhd").unwrap() + 4;
    invalid[offset + 12..offset + 16].fill(0);
    t.add("two.mov", &invalid);
    t.run(&[]);
    assert_eq!(t.exported().len(), 2);
    assert!(
        t.exported()
            .iter()
            .all(|p| !p.file_name().unwrap().to_string_lossy().starts_with("Lpo-"))
    );
}

#[test]
fn five_digit_local_movie_year_falls_back_to_real_modification_time() {
    let t = Fixture::new();
    let mut header = v1_header();
    // Enough separation from the boundary for every local UTC offset.
    header[12..20].copy_from_slice(&255_485_318_400u64.to_be_bytes());
    t.add("future.mov", &quicktime(&header));
    t.run(&[]);
    assert!(t.dst.join("2023/11").is_dir());
    let files = t.exported();
    assert_eq!(files.len(), 1);
    assert_eq!(
        files[0]
            .file_stem()
            .unwrap()
            .to_str()
            .unwrap()
            .split('-')
            .nth(1)
            .unwrap()
            .len(),
        14
    );
}

#[cfg(windows)]
#[test]
fn invalid_modification_time_reports_scan_failure_instead_of_inventing_a_date() {
    let t = Fixture::new();
    t.add("future.jpg", b"invalid metadata");
    let source = t.src.join("future.jpg");
    set_file_mtime(&source, FileTime::from_unix_time(253_433_923_200, 0)).unwrap();
    let out = t
        .cmd()
        .args(["--log-format", "json", "--log-level", "error"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["fields"]["scan_errors"], 1);
    assert_eq!(fs::read(source).unwrap(), b"invalid metadata");
    assert!(!t.dst.exists());
}
