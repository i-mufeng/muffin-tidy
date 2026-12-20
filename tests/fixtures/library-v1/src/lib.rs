//! Pinned, synthetic contract inputs for the CLI and native workspace tests.
//! These are structurally valid metadata fragments, not a codec benchmark.
use filetime::{FileTime, set_file_mtime};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs, io::Write, path::Path};

pub const FIXTURE_VERSION: &str = "library-v1";
pub const CASES: &[&str] = &["G01", "G02", "G03", "G04", "G05", "G06", "G07", "G08"];
pub const MTIME: i64 = 1_700_000_000;

#[derive(Clone, Debug, Serialize, Eq, PartialEq)]
pub struct Row {
    pub input_order: usize,
    pub source: String,
    pub role: String,
    pub pair_reason: String,
    pub time_source: String,
    pub relative_target: Option<String>,
    pub digest: String,
    pub result: String,
    pub warning_code: Option<String>,
}

pub fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub fn snapshot(root: &Path) -> BTreeMap<String, String> {
    walkdir::WalkDir::new(root)
        .into_iter()
        .map(Result::unwrap)
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| {
            let name = entry.path().strip_prefix(root).unwrap().to_str().unwrap();
            (
                name.replace('\\', "/"),
                digest(&fs::read(entry.path()).unwrap()),
            )
        })
        .collect()
}

/// Optional test artifacts. Only synthetic relative names may be supplied here.
pub fn record(case_id: &str, policy: &str, raw: &impl Serialize, rows: &[Row]) {
    let Some(dir) = std::env::var_os("MTIDY_FIXTURE_REPORT") else {
        return;
    };
    let dir = Path::new(&dir);
    assert!(dir.is_absolute(), "MTIDY_FIXTURE_REPORT must be absolute");
    assert!(CASES.contains(&case_id));
    assert!(
        policy
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ".-_".contains(c))
    );
    let sources: BTreeMap<_, _> = rows.iter().map(|r| (&r.source, &r.digest)).collect();
    let report = serde_json::json!({
        "fixture_version": FIXTURE_VERSION,
        "case_id": case_id,
        "policy": policy,
        "source_snapshot_sha256": digest(&serde_json::to_vec(&sources).unwrap()),
        "raw": raw,
        "rows": rows,
    });
    fs::create_dir_all(dir).unwrap();
    let path = dir.join(format!("{case_id}-{policy}.json"));
    fs::write(&path, serde_json::to_vec_pretty(&report).unwrap()).unwrap();
}

fn jpeg(app1: &[u8], marker: u8) -> Vec<u8> {
    let mut data = b"\xff\xd8\xff\xe0\0\x04\0\0\xff\xe1".to_vec();
    data.extend_from_slice(&((app1.len() + 2) as u16).to_be_bytes());
    data.extend_from_slice(app1);
    data.extend_from_slice(b"\xff\xd9");
    data.resize(4096, marker);
    data
}

fn xmp(attributes: &str, marker: u8) -> Vec<u8> {
    jpeg(
        format!("http://ns.adobe.com/xap/1.0/\0<rdf {attributes}/>").as_bytes(),
        marker,
    )
}

fn dated() -> Vec<u8> {
    let mut exif =
        b"Exif\0\0II\x2a\0\x08\0\0\0\x01\0\x03\x90\x02\0\x14\0\0\0\x1a\0\0\0\0\0\0\0".to_vec();
    exif.extend_from_slice(b"2024:05:06 12:34:56\0");
    jpeg(&exif, 0)
}

fn atom(name: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut bytes = ((data.len() + 8) as u32).to_be_bytes().to_vec();
    bytes.extend_from_slice(name);
    bytes.extend_from_slice(data);
    bytes
}

fn movie(marker: u8, created: u32, scale: u32, field: Option<(&str, &str)>) -> Vec<u8> {
    let mut header = [0u8; 100];
    header[4..8].copy_from_slice(&created.to_be_bytes());
    header[12..16].copy_from_slice(&scale.to_be_bytes());
    header[16..20].copy_from_slice(&3000u32.to_be_bytes());
    let mut moov = atom(b"mvhd", &header);
    let mut tkhd = [0u8; 84];
    tkhd[76..78].copy_from_slice(&480u16.to_be_bytes());
    tkhd[80..82].copy_from_slice(&360u16.to_be_bytes());
    let mut track = atom(b"tkhd", &tkhd);
    track.extend(atom(b"mdia", &atom(b"hdlr", b"\0\0\0\0\0\0\0\0vide")));
    moov.extend(atom(b"trak", &track));
    if let Some((name, text)) = field {
        let mut keys = b"\0\0\0\0\0\0\0\x01".to_vec();
        keys.extend(atom(b"mdta", name.as_bytes()));
        let mut data = b"\0\0\0\x01\0\0\0\0".to_vec();
        data.extend(text.as_bytes());
        let mut meta = atom(b"keys", &keys);
        meta.extend(atom(
            b"ilst",
            &atom(&1u32.to_be_bytes(), &atom(b"data", &data)),
        ));
        moov.extend(atom(b"meta", &meta));
    }
    let mut bytes = atom(b"ftyp", b"qt  \0\0\0\0qt  ");
    bytes.extend(atom(b"moov", &moov));
    bytes.extend(atom(b"mdat", &[marker; 8192]));
    bytes
}

fn put(root: &Path, name: &str, bytes: &[u8]) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::File::create_new(&path)
        .unwrap()
        .write_all(bytes)
        .unwrap();
    set_file_mtime(&path, FileTime::from_unix_time(MTIME, 0)).unwrap();
}

pub fn populate(case_id: &str, source: &Path) {
    let add = |name, bytes: Vec<u8>| put(source, name, &bytes);
    let photo = |marker| xmp("", marker);
    let clip = |marker| movie(marker, 0, 1000, None);
    let identified = |marker, id| {
        movie(
            marker,
            0,
            1000,
            Some(("com.apple.quicktime.content.identifier", id)),
        )
    };
    match case_id {
        "G01" | "G04" | "G06" => {
            add("live.jpg", photo(1));
            add("live.mov", clip(2));
            if case_id == "G01" {
                let mut motion = xmp("GCamera:MotionPhoto='1' GCamera:MicroVideoOffset='16'", 3);
                motion.extend_from_slice(b"\0\0\0\x10ftypmp42\0\0\0\0");
                add("motion.jpg", motion);
                add("clip.mp4", clip(4));
                add("a.jpg", photo(5));
                add("b.jpg", photo(5));
            }
        }
        "G02" => {
            add("triple/A.jpg", photo(1));
            add("triple/A.mov", clip(1));
            add("triple/A.mp4", clip(2));
            add("a/shot.jpg", xmp("apple-fi:Identifier='unique'", 3));
            add("b/renamed.mov", identified(4, "unique"));
            add("one/id.jpg", xmp("apple-fi:Identifier='repeated'", 5));
            add("one/id.mov", identified(6, "repeated"));
            add("two/id.jpg", xmp("apple-fi:Identifier='repeated'", 7));
            add("two/id.mov", identified(8, "repeated"));
            add("alpha.jpg", photo(9));
            add("alpha.mov", clip(10));
            add("beta.jpg", photo(9));
            add("beta.mov", clip(11));
        }
        "G03" => {
            add("dated.jpg", dated());
            add("dated.mov", movie(1, 3_415_065_600, 1000, None));
            add(
                "edge.mp4",
                movie(
                    2,
                    0,
                    1000,
                    Some((
                        "com.apple.quicktime.creationdate",
                        "2024-02-01T00:00:00+0800",
                    )),
                ),
            );
            add("invalid.mov", movie(3, 0, 0, None));
            add("plain.jpg", photo(4));
            add("plain.mp4", clip(5));
            add("unknown.jpg", photo(6));
        }
        "G05" => {
            add("nested/one.jpg", photo(1));
            add("empty.jpg", Vec::new());
        }
        "G07" => {
            add("a.jpg", photo(1));
            add("b.jpg", photo(1));
        }
        "G08" => {
            add("a.jpg", photo(1));
            add("nested/b.jpg", photo(2));
        }
        _ => panic!("unknown {FIXTURE_VERSION} case: {case_id}"),
    }
    let digest = digest(&serde_json::to_vec(&snapshot(source)).unwrap());
    let expected = include_str!("../sources.sha256")
        .lines()
        .filter_map(|line| line.split_once(' '))
        .find(|(id, _)| *id == case_id)
        .unwrap()
        .1;
    assert_eq!(digest, expected, "{case_id} source bytes or paths changed");
}

/// Pre-existing destinations for default cases; stamp is MTIME in local YYYYmmddHHMMSS.
pub fn seed(case_id: &str, source: &Path, target: &Path, stamp: &str) {
    assert!(CASES.contains(&case_id));
    assert!(stamp.len() == 14 && stamp.bytes().all(|c| c.is_ascii_digit()));
    fs::create_dir_all(target).unwrap();
    let dir = target.join(&stamp[..4]).join(&stamp[4..6]);
    match case_id {
        "G04" => {
            let bytes = fs::read(source.join("live.jpg")).unwrap();
            put(&dir, &format!("Lpo-{stamp}-01.jpg"), &bytes);
            put(&dir, &format!("Lpo-{stamp}-01.xmp"), b"original sidecar");
        }
        "G07" => {
            let bytes = fs::read(source.join("a.jpg")).unwrap();
            put(&dir, &format!("Img-{stamp}-01.jpg"), &bytes);
            put(target, "elsewhere.jpg", &bytes);
        }
        _ => {}
    }
}

/// Call only with a long final component (e.g. "test photos").
#[cfg(windows)]
pub fn short_alias(dir: &Path) -> Option<std::path::PathBuf> {
    use std::{
        ffi::OsString,
        os::windows::ffi::{OsStrExt, OsStringExt},
        path::PathBuf,
    };
    use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;
    let input: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
    let mut output = vec![0u16; 32768];
    // Both buffers stay valid throughout this call; input ends with NUL.
    let count =
        unsafe { GetShortPathNameW(input.as_ptr(), output.as_mut_ptr(), output.len() as u32) }
            as usize;
    assert!(
        count > 0 && count < output.len(),
        "GetShortPathNameW failed: {}",
        std::io::Error::last_os_error()
    );
    let path = PathBuf::from(OsString::from_wide(&output[..count]));
    if path.file_name() == dir.file_name() {
        eprintln!("G05 skipped short alias: volume supplied no separate 8.3 name");
        return None;
    }
    assert_eq!(path.canonicalize().unwrap(), dir.canonicalize().unwrap());
    Some(path)
}

#[cfg(windows)]
pub fn junction(dir: &Path, link: &Path) -> bool {
    use std::os::windows::process::CommandExt;
    let ordinary = |p: &Path| p.to_str().unwrap().trim_start_matches(r"\\?\").to_owned();
    assert!(!link.exists());
    let output = std::process::Command::new("powershell.exe")
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .env("FIXTURE_DIR", ordinary(dir))
        .env("FIXTURE_LINK", ordinary(link))
        .args(["-NoProfile", "-NonInteractive", "-Command", concat!(
            "$ErrorActionPreference='Stop'; ",
            "New-Item -ItemType Junction -Path $env:FIXTURE_LINK -Target $env:FIXTURE_DIR | Out-Null",
        )])
        .output().expect("Windows PowerShell required for G05 junction");
    assert!(
        output.status.success(),
        "G05 junction failed: {}",
        output.status
    );
    assert_eq!(link.canonicalize().unwrap(), dir.canonicalize().unwrap());
    true
}
