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
use std::io::{Read, Seek, SeekFrom, Write};
use tidy_core::{
    motion::{embedded_video, has_mpvd, read_jpeg_xmp_from},
    staging::hash_reader,
};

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

fn check_format(m: &Member, mut f: &File, kind: &Kind) -> Result<Option<(String, String)>> {
    let mut head = [0; 12];
    f.read_exact(&mut head)?;
    f.rewind()?;
    let mut motion = None;
    let magic = match m.ext.as_str() {
        "jpg" | "jpeg" => {
            let range = embedded_video(&mut f).context("内嵌动态范围或容器无法验证")?;
            ensure!(
                range.is_some() == (*kind == Kind::Embedded),
                "内嵌动态信息与当前成员角色冲突"
            );
            if let Some(range) = range {
                let len = range.end.checked_sub(range.start).context("视频范围错误")?;
                f.seek(SeekFrom::Start(range.start))?;
                motion = Some(hash(&mut f.take(len), None, len)?);
            }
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
        "mp4" | "mov" => {
            bmff_brand(&head, m.bytes as u64, true)
                && (m.role != "motion" || tidy_core::quicktime::valid_movie_in(&mut f, true))
        }
        "heic" | "heif" => {
            ensure!(!has_mpvd(&mut f)?, "HEIC 包含内嵌视频，不能作为静图发布");
            bmff_brand(&head, m.bytes as u64, false)
        }
        "dng" | "nef" | "cr2" | "arw" => head.starts_with(b"MM\0*") || head.starts_with(b"II*\0"),
        _ => false,
    };
    ensure!(magic, "不支持的格式或文件头");
    f.rewind()?;
    Ok(motion)
}

fn select(a: &Asset, raw: bool) -> Result<(Kind, Vec<&Member>)> {
    let mut selected = a
        .members
        .iter()
        .filter(|m| m.role != "sidecar")
        .collect::<Vec<_>>();
    if !raw
        && selected
            .iter()
            .any(|m| matches!(m.role.as_str(), "still" | "embedded"))
    {
        ensure!(
            selected.iter().filter(|m| m.role == "raw").count() <= 1,
            "动态照片附带多个 RAW，请先核对成员"
        );
        selected.retain(|m| m.role != "raw");
    }
    let roles = selected.iter().map(|m| m.role.as_str()).collect::<Vec<_>>();
    let main = selected.first().context("缺失主成员")?;
    Ok(match (raw, roles.as_slice()) {
        (false, ["photo"]) => (Kind::Photo, vec![main]),
        (false, ["photo", "raw"]) if matches!(main.ext.as_str(), "jpg" | "jpeg") => {
            (Kind::Photo, vec![main])
        }
        (true, ["raw"] | ["photo", "raw"]) => (Kind::Raw, vec![selected.last().unwrap()]),
        (false, ["video"]) => (Kind::Video, vec![main]),
        (false, ["embedded"]) if matches!(main.ext.as_str(), "jpg" | "jpeg") => {
            (Kind::Embedded, vec![main])
        }
        (false, ["still", "motion"])
            if matches!(main.ext.as_str(), "jpg" | "jpeg" | "heic" | "heif") =>
        {
            let kind = match selected[1].ext.as_str() {
                "mov" => Kind::Live,
                "mp4" => Kind::Huawei,
                _ => bail!("动态视频格式未经验证"),
            };
            (kind, selected)
        }
        _ => bail!("成员角色不明确或需要单独选择 RAW"),
    })
}
fn conflict(db: &rusqlite::Connection, id: &str, file_id: &str, role: &str) -> Result<bool> {
    Ok(db.prepare("SELECT 1 FROM asset_members m JOIN assets a ON a.asset_id=m.asset_id AND a.current_rev=m.asset_rev
      WHERE m.asset_id!=? AND a.state!='retired' AND m.file_id=? AND (m.role<>? OR m.role IN ('still','motion','embedded'))")?
        .exists(params![id,file_id,role])?)
}

fn check_identifiers(db: &rusqlite::Connection, asset: &str, parts: &mut [Part]) -> Result<()> {
    let mut identifiers = parts.iter().filter_map(|part| part.content_id.as_deref());
    let Some(identifier) = identifiers.next() else {
        return Ok(());
    };
    ensure!(
        !identifier.is_empty() && identifiers.all(|other| identifier.eq_ignore_ascii_case(other)),
        "动态成员的内容标识不一致"
    );
    ensure!(parts.len() == 2, "内嵌动态含有额外配对标识，需人工核对");
    let original = uuid::Uuid::parse_str(identifier).context("配对标识不是标准 UUID")?;
    ensure!(
        !original.is_nil() && original.to_string().eq_ignore_ascii_case(identifier),
        "配对标识不是标准 UUID"
    );
    ensure!(
        !db.prepare(
            "SELECT 1 FROM assets a JOIN asset_versions v
            ON v.asset_id=a.asset_id AND v.asset_rev=a.current_rev, json_each(v.capture_evidence) e
            WHERE a.asset_id!=? AND a.state!='retired'
            AND trim(json_extract(e.value, '$.meta.content_id'))=? COLLATE NOCASE"
        )?
        .exists(params![asset, identifier])?,
        "动态标识已用于另一资产，需人工核对"
    );
    // Stable for this exact pair, independent of import, plan, and album.
    // UUIDv8 leaves the payload layout to the application.
    let mut h = Sha256::new();
    h.update(b"muffin-tidy/immich/live-photo/cid/v1\0");
    h.update(parts[0].sha256.as_bytes());
    h.update(parts[1].sha256.as_bytes());
    h.update(original.as_bytes());
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&h.finalize()[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let replacement = uuid::Uuid::from_bytes(bytes);
    ensure!(replacement != original, "发布标识冲突");
    for part in parts.iter_mut().filter(|p| p.content_id.is_some()) {
        part.publication_cid = Some(replacement.to_string());
    }
    Ok(())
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
        } else {
            ensure!(
                meta["embedded"] == (kind == Kind::Embedded),
                "动态成员证据不匹配"
            );
            ensure!(
                m.role != "motion" || meta["valid_movie"] == true,
                "配对视频无法验证"
            );
        }
        let path = cat.file_path(&m.file_id).context("原件不可用")?;
        let stamp = identity(&path)?;
        let mut src = File::open(&path)?;
        let motion = check_format(m, &src, &kind)?;
        let observed = match m.ext.as_str() {
            "mov" | "mp4" => tidy_core::quicktime::quicktime_identifier_in(&mut src),
            "jpeg" | "jpg" | "heic" | "heif" => crate::assets::image_identifier(&src),
            _ => None,
        };
        ensure!(
            observed.as_deref() == meta["content_id"].as_str(),
            "当前配对标识与建库证据不一致"
        );
        super::remap::check_markers(&mut src, &m.ext, meta["content_id"].as_str().is_some())?;
        src.rewind()?;
        if let Some((local, _)) = &motion {
            ensure!(
                !cat.conn
                    .prepare("SELECT 1 FROM files WHERE sha256=?")?
                    .exists([local])?,
                "内嵌视频同时作为独立文件存在，需人工核对"
            );
        }
        let sha256 = cat.file_digest(&m.file_id)?;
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
            original_sha1: None,
            published_sha256: None,
            publication_cid: None,
            content_id: meta["content_id"]
                .as_str()
                .map(|value| value.trim().to_owned()),
            embedded_motion_sha256: motion.as_ref().map(|(local, _)| local.clone()),
            embedded_motion_sha1: motion.map(|(_, wire)| wire),
            source_identity: stamp,
            modified_ms: meta["mtime_ms"].as_i64().unwrap_or(0),
        });
    }
    check_identifiers(&cat.conn, &a.asset_id, &mut parts)?;
    Ok((kind, parts))
}

fn publication_copy(cat: &Catalog, part: &Part) -> Result<(File, String, String)> {
    let path = cat.file_path(&part.file_id)?;
    let mut source = File::open(&path)?;
    ensure!(identity(&path)? == part.source_identity, "原件被替换");
    let mut file = tempfile::tempfile_in(cat.media.join(".staging"))?;
    let original_digest = super::remap::publication_copy(
        &mut source,
        &mut file,
        &part.ext,
        part.content_id.as_deref().context("缺少原始配对标识")?,
        part.publication_cid
            .as_deref()
            .context("缺少发布配对标识")?,
    )?;
    ensure!(
        original_digest == part.sha256 && identity(&path)? == part.source_identity,
        "原件被替换"
    );
    file.sync_all()?;
    file.rewind()?;
    let (local, wire) = hash(&mut file, None, part.bytes)?;
    ensure!(local != part.sha256, "发布副本的标识未替换");
    file.rewind()?;
    Ok((file, local, wire))
}

fn freeze(
    cat: &Catalog,
    v: &Revision,
    compat: &Compatibility,
    raw: bool,
) -> Result<(Kind, Vec<Part>)> {
    let (kind, mut parts) = build(cat, v, compat, raw)?;
    for part in parts.iter_mut().filter(|p| p.publication_cid.is_some()) {
        let (_, local, wire) = publication_copy(cat, part)?;
        part.published_sha256 = Some(local);
        part.original_sha1 = Some(std::mem::replace(&mut part.sha1, wire));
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
    match freeze(cat, v, compat, raw) {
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
fn hash(src: &mut impl Read, mut dest: Option<&mut File>, len: u64) -> Result<(String, String)> {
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
        sha256 == part.sha256
            && sha1 == *part.original_sha1.as_ref().unwrap_or(&part.sha1)
            && identity(&path)? == part.source_identity,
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
pub(super) fn recheck(cat: &Catalog, c: &Candidate, compat: &Compatibility) -> Result<()> {
    // Reapply today's format and collision checks, including plans made by an
    // older release. The frozen preview must still describe the exact bytes.
    let (kind, parts) = build(cat, &c.revision, compat, c.kind == Some(Kind::Raw))?;
    let mut originals = c.parts.clone();
    for part in originals.iter_mut().filter(|p| p.publication_cid.is_some()) {
        part.sha1 = part.original_sha1.take().context("缺少原件摘要")?;
        part.published_sha256.take().context("缺少发布副本摘要")?;
    }
    ensure!(Some(kind) == c.kind && parts == originals, "成员证据已变化");
    Ok(())
}
pub(super) fn stage(cat: &Catalog, part: &Part) -> Result<File> {
    if part.publication_cid.is_some() {
        verified(cat, part, None)?;
        let (file, local, wire) = publication_copy(cat, part)?;
        ensure!(
            Some(local) == part.published_sha256 && wire == part.sha1,
            "发布副本与已确认的摘要不符"
        );
        return Ok(file);
    }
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
