//! Freeze only the requested representation. A companion or a metadata hint
//! cannot be silently downgraded to an ordinary photograph or video.
use super::*;
use crate::{
    decisions::{Asset, Member},
    id, identity,
};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::params;
use sha1::Sha1;
use sha2::{Digest, Sha256};
use std::io::{Read, Seek, Write};
use tidy_core::{motion::read_jpeg_xmp_from, staging::hash_reader};

fn bmff_brand(head: &[u8; 12], size: u64, video: bool) -> bool {
    let len = u64::from(u32::from_be_bytes(head[..4].try_into().unwrap()));
    &head[4..8] == b"ftyp"
        && (16..=size).contains(&len)
        && if video {
            matches!(
                &head[8..],
                b"qt  " | b"mp41" | b"mp42" | b"isom" | b"iso2" | b"avc1"
            )
        } else {
            matches!(&head[8..], b"heic" | b"heix")
        }
}

fn check_format(m: &Member, mut f: &File, kind: &Kind) -> Result<()> {
    let mut head = [0; 12];
    f.read_exact(&mut head)?;
    f.rewind()?;
    let magic = match m.ext.as_str() {
        "jpg" | "jpeg" => {
            if matches!(kind, Kind::Photo) {
                if let Some(xml) = read_jpeg_xmp_from(&mut f)? {
                    ensure!(
                        ![
                            "MotionPhoto",
                            "MicroVideo",
                            "apple-fi:Identifier",
                            "LivePhoto"
                        ]
                        .iter()
                        .any(|tag| xml.contains(tag)),
                        "疑似动态照片，需单独验证"
                    );
                }
            }
            head.starts_with(b"\xff\xd8\xff")
        }
        "png" => head.starts_with(b"\x89PNG\r\n\x1a\n"),
        "mp4" | "mov" => bmff_brand(&head, m.bytes as u64, true),
        "heic" | "heif" => bmff_brand(&head, m.bytes as u64, false),
        "dng" | "nef" | "cr2" | "arw" => head.starts_with(b"MM\0*") || head.starts_with(b"II*\0"),
        _ => false,
    };
    ensure!(magic, "不支持的格式或文件头");
    f.rewind()?;
    Ok(())
}

fn select(a: &Asset, raw: bool) -> Result<(Kind, Vec<&Member>)> {
    let selected = a
        .members
        .iter()
        .filter(|m| m.role != "sidecar")
        .collect::<Vec<_>>();
    let roles = selected.iter().map(|m| m.role.as_str()).collect::<Vec<_>>();
    let main = selected.first().context("缺失主成员")?;
    Ok(match (raw, roles.as_slice()) {
        (false, ["photo"]) => (Kind::Photo, vec![main]),
        (false, ["photo", "raw"]) if matches!(main.ext.as_str(), "jpg" | "jpeg") => {
            (Kind::Photo, vec![main])
        }
        (true, ["raw"] | ["photo", "raw"]) => (Kind::Raw, vec![selected.last().unwrap()]),
        (false, ["video"]) => (Kind::Video, vec![main]),
        (false, ["embedded"]) => (Kind::Embedded, vec![main]),
        (false, ["still", "motion"]) if selected[1].ext == "mov" => (Kind::Live, selected),
        (false, ["still", "motion"]) if selected[1].ext == "mp4" => (Kind::Huawei, selected),
        _ => bail!("成员角色不明确或需要单独选择 RAW"),
    })
}
fn conflict(db: &rusqlite::Connection, id: &str, file_id: &str, role: &str) -> Result<bool> {
    Ok(db.prepare("SELECT 1 FROM asset_members m JOIN assets a ON a.asset_id=m.asset_id AND a.current_rev=m.asset_rev
      WHERE m.asset_id!=? AND a.state!='retired' AND m.file_id=? AND (m.role<>? OR m.role IN ('still','motion','embedded'))")?
        .exists(params![id,file_id,role])?)
}

fn build(
    cat: &Catalog,
    v: &Revision,
    compat: &Compatibility,
    raw: bool,
) -> Result<(Kind, Vec<Part>)> {
    let a = cat.asset(&v.asset_id).context("资产不存在或已退役")?;
    ensure!(
        a.asset_rev == v.asset_rev && a.decision_rev == v.decision_rev && a.decision == "select",
        "资产不再是此版本的精选"
    );
    ensure!(a.state == "complete", "资产缺件或尚未核对");
    let (kind, selected) = select(&a, raw)?;
    ensure!(compat.supported.contains(&kind), "当前部署未验证此媒体类型");
    let evidence: String = cat.conn.query_row(
        "SELECT capture_evidence FROM asset_versions WHERE asset_id=? AND asset_rev=?",
        params![a.asset_id, a.asset_rev],
        |r| r.get(0),
    )?;
    let roles: Vec<serde_json::Value> = serde_json::from_str(&evidence)?;
    let mut parts = Vec::new();
    for m in selected {
        ensure!(
            !conflict(&cat.conn, &a.asset_id, &m.file_id, &m.role)?,
            "文件已用于另一资产的动态或独立角色"
        );
        let meta = &roles
            .iter()
            .find(|p| p["file_id"] == m.file_id && p["role"] == m.role)
            .context("缺少成员证据")?["meta"];
        ensure!(meta.is_object(), "缺少成员证据");
        if matches!(kind, Kind::Photo | Kind::Video | Kind::Raw) {
            ensure!(
                meta["content_id"].is_null() && meta["embedded"] == false,
                "检测到动态标识，须单独核验"
            );
        }
        let path = cat.file_path(&m.file_id).context("原件不可用")?;
        let stamp = identity(&path)?;
        let mut src = File::open(&path)?;
        check_format(m, &src, &kind)?;
        let sha256: String = cat.conn.query_row(
            "SELECT sha256 FROM files WHERE file_id=?",
            [&m.file_id],
            |r| r.get(0),
        )?;
        let (local, wire) = hash(&mut src, None, m.bytes as u64)?;
        ensure!(sha256 == local && identity(&path)? == stamp, "原件已变化");
        ensure!(
            !parts.iter().any(|p: &Part| p.file_id == m.file_id),
            "多个成员共享同一文件，请人工核对"
        );
        parts.push(Part {
            file_id: m.file_id.clone(),
            role: m.role.clone(),
            ext: m.ext.clone(),
            bytes: m.bytes as u64,
            sha256,
            sha1: wire,
            source_identity: stamp,
            modified_ms: meta["mtime_ms"].as_i64().unwrap_or(0),
        });
    }
    Ok((kind, parts))
}

pub(super) fn candidate(
    cat: &Catalog,
    v: &Revision,
    compat: &Compatibility,
    raw: bool,
) -> Candidate {
    let mut c = Candidate {
        item_id: id(),
        revision: v.clone(),
        kind: None,
        parts: vec![],
        blocked: None,
    };
    match build(cat, v, compat, raw) {
        Ok((kind, parts)) => {
            c.kind = Some(kind);
            c.parts = parts;
        }
        Err(e) => {
            c.blocked = Some(e.to_string());
        }
    }
    c
}

// SHA-1 is only a wire checksum. Never authorize the bytes on that basis.
fn hash(src: &mut File, mut dest: Option<&mut File>, len: u64) -> Result<(String, String)> {
    let mut primary = Sha256::new();
    let mut wire = Sha1::new();
    let mut left = len;
    let mut buffer = vec![0; 128 * 1024];
    loop {
        let n = src.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        left = left.checked_sub(n as u64).context("文件变长")?;
        primary.update(&buffer[..n]);
        wire.update(&buffer[..n]);
        if let Some(d) = &mut dest {
            d.write_all(&buffer[..n])?;
        }
    }
    ensure!(left == 0 && len > 0, "文件长度变化");
    Ok((
        hex::encode(primary.finalize()),
        hex::encode(wire.finalize()),
    ))
}

fn verified(cat: &Catalog, part: &Part, mut copy: Option<&mut File>) -> Result<()> {
    let path = cat.file_path(&part.file_id)?;
    ensure!(identity(&path)? == part.source_identity, "原件被替换");
    let (sha256, sha1) = hash(&mut File::open(&path)?, copy.as_deref_mut(), part.bytes)?;
    ensure!(
        sha256 == part.sha256 && sha1 == part.sha1 && identity(&path)? == part.source_identity,
        "原件发生变化"
    );
    if let Some(file) = copy {
        file.sync_all()?;
        file.rewind()?;
        ensure!(hex::encode(hash_reader(file)?) == sha256, "暂存读回失败");
        file.rewind()?;
    }
    Ok(())
}
pub(super) fn recheck(cat: &Catalog, c: &Candidate) -> Result<()> {
    for m in &c.parts {
        ensure!(
            !conflict(&cat.conn, &c.revision.asset_id, &m.file_id, &m.role)?,
            "成员已同时用于其他动态或独立角色"
        );
        verified(cat, m, None)?;
    }
    Ok(())
}
pub(super) fn stage(cat: &Catalog, part: &Part) -> Result<File> {
    // The anonymous staging handle remains open through multipart transmission.
    let mut file = tempfile::tempfile_in(cat.media.join(".staging"))?;
    verified(cat, part, Some(&mut file))?;
    Ok(file)
}

#[cfg(test)]
#[test]
fn reject_ambiguous_container_brands() {
    assert!(!bmff_brand(b"\0\0\0\x10ftypheic", 24, true));
    assert!(!bmff_brand(b"\0\0\0\x10ftypmif1", 24, false));
    assert!(!bmff_brand(b"\0\0\0\x20ftypmp42", 24, true));
    assert!(bmff_brand(b"\0\0\0\x10ftypmp42", 24, true));
    assert!(bmff_brand(b"\0\0\0\x10ftypheic", 24, false));
}
