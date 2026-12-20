//! Bounded QuickTime metadata reader shared by the CLI and the managed catalog.
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::Path;

// nom-exif 2.x reads mvhd as version 0 only. Read the versioned fields
// directly, never loading a moov or mdat payload into memory.
struct MovieHeader {
    version: u8,
    created: u64,
    scale: u32,
    duration: u64,
}

fn movie_header(file: &mut (impl Read + Seek), moov: Range<u64>) -> Option<MovieHeader> {
    let bounds = find_atom(file, moov, b"mvhd")?;
    let mut data = [0; 32];
    if bounds.end - bounds.start < data.len() as u64 {
        return None;
    }
    file.read_exact(&mut data).ok()?;
    match data[0] {
        0 => {
            let duration = u32::from_be_bytes(data[16..20].try_into().ok()?);
            Some(MovieHeader {
                version: 0,
                created: u32::from_be_bytes(data[4..8].try_into().ok()?) as u64,
                scale: u32::from_be_bytes(data[12..16].try_into().ok()?),
                duration: if duration == u32::MAX {
                    u64::MAX
                } else {
                    u64::from(duration)
                },
            })
        }
        1 => Some(MovieHeader {
            version: 1,
            created: u64::from_be_bytes(data[4..12].try_into().ok()?),
            scale: u32::from_be_bytes(data[20..24].try_into().ok()?),
            duration: u64::from_be_bytes(data[24..32].try_into().ok()?),
        }),
        _ => None,
    }
}

pub fn quicktime_time(path: &Path) -> Option<crate::TimeEvidence> {
    observed_time(path, crate::Policy::Cli017)
}

pub fn video_duration(path: &Path) -> Option<f64> {
    let mut file = File::open(path).ok()?;
    let end = file.metadata().ok()?.len();
    let moov = find_atom(&mut file, 0..end, b"moov")?;
    let h = movie_header(&mut file, moov)?;
    (h.scale != 0 && !matches!(h.duration, 0 | u64::MAX))
        .then(|| h.duration as f64 / f64::from(h.scale))
}

pub fn observed_time(path: &Path, policy: crate::Policy) -> Option<crate::TimeEvidence> {
    use crate::TimeEvidence;
    let mut file = File::open(path).ok()?;
    let end = file.metadata().ok()?.len();
    let moov = find_atom(&mut file, 0..end, b"moov")?;
    if let Some(value) =
        quicktime_text(&mut file, moov.clone(), b"com.apple.quicktime.creationdate")
    {
        if let Some(date) = TimeEvidence::quicktime_text(&value) {
            return Some(date);
        }
    }
    let header = movie_header(&mut file, moov)?;
    TimeEvidence::movie_header(policy, header.version, header.created)
}

fn video_track(file: &mut (impl Read + Seek), trak: Range<u64>) -> Option<()> {
    let media = find_atom(file, trak.clone(), b"mdia")?;
    let handler = find_atom(file, media, b"hdlr")?;
    if handler.end - handler.start < 12 {
        return None;
    }
    let mut header = [0u8; 12];
    file.read_exact(&mut header).ok()?;
    if &header[8..] != b"vide" {
        return None;
    }
    let tkhd = find_atom(file, trak, b"tkhd")?;
    let mut version = [0u8; 1];
    if tkhd.is_empty() {
        return None;
    }
    file.read_exact(&mut version).ok()?;
    let offset = match version[0] {
        0 => 76,
        1 => 88,
        _ => return None,
    };
    if tkhd.end - tkhd.start < offset + 8 {
        return None;
    }
    file.seek(SeekFrom::Start(tkhd.start + offset)).ok()?;
    let mut size = [0u8; 8];
    file.read_exact(&mut size).ok()?;
    let width = u32::from_be_bytes(size[..4].try_into().ok()?) >> 16;
    let height = u32::from_be_bytes(size[4..].try_into().ok()?) >> 16;
    (width > 0 && height > 0).then_some(())
}

fn valid_movie(file: &mut (impl Read + Seek), mut moov: Range<u64>, exact: bool) -> Option<()> {
    let header = movie_header(file, moov.clone())?;
    if header.scale == 0
        || matches!(header.duration, 0 | u64::MAX)
        || (!exact && header.duration > u64::from(header.scale) * 5)
    {
        return None;
    }
    // QuickTime movies may have audio or timed metadata tracks before the video.
    for _ in 0..128 {
        let track = find_atom(file, moov.clone(), b"trak")?;
        moov.start = track.end;
        if video_track(file, track).is_some() {
            return Some(());
        }
    }
    None
}

pub fn valid_companion(path: &Path, exact: bool) -> bool {
    File::open(path).is_ok_and(|mut file| valid_movie_in(&mut file, exact))
}

/// Inspect the already opened movie rather than reopening its path.
pub fn valid_movie_in(file: &mut (impl Read + Seek), exact: bool) -> bool {
    fn inspect(file: &mut (impl Read + Seek), exact: bool) -> Option<()> {
        let end = file.seek(SeekFrom::End(0)).ok()?;
        if find_atom(file, 0..end, b"mdat")?.is_empty() {
            return None;
        }
        let moov = find_atom(file, 0..end, b"moov")?;
        valid_movie(file, moov, exact)
    }
    inspect(file, exact).is_some()
}

// Seek over the payload. A zero size extends only to the enclosing bounds.
pub(crate) fn next_atom(
    file: &mut (impl Read + Seek),
    bounds: &mut Range<u64>,
) -> Option<([u8; 4], Range<u64>)> {
    let start = bounds.start;
    let remaining = bounds.end.checked_sub(start)?;
    if remaining < 8 {
        return None;
    }
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut header = [0u8; 8];
    file.read_exact(&mut header).ok()?;
    let short = u32::from_be_bytes(header[..4].try_into().ok()?) as u64;
    let (size, prefix) = match short {
        0 => (remaining, 8),
        1 if remaining >= 16 => {
            let mut large = [0; 8];
            file.read_exact(&mut large).ok()?;
            (u64::from_be_bytes(large), 16)
        }
        n => (n, 8),
    };
    if size > remaining || size < prefix {
        return None;
    }
    bounds.start = start + size;
    Some((header[4..].try_into().ok()?, start + prefix..bounds.start))
}

fn find_atom(
    file: &mut (impl Read + Seek),
    mut bounds: Range<u64>,
    kind: &[u8; 4],
) -> Option<Range<u64>> {
    for _ in 0..4096 {
        let (name, body) = next_atom(file, &mut bounds)?;
        if name == *kind {
            return Some(body);
        }
    }
    None
}

// Unlike an external movie, an embedded payload must occupy the entire declared
// range. Reject duplicate files, trailing garbage, and other ISO BMFF formats.
pub(crate) fn embedded_mp4(file: &mut (impl Read + Seek), mut bounds: Range<u64>) -> Option<()> {
    let (name, ftyp) = next_atom(file, &mut bounds)?;
    if &name != b"ftyp" || ftyp.end - ftyp.start < 8 || (ftyp.end - ftyp.start) % 4 != 0 {
        return None;
    }
    let mut brand = [0; 4];
    file.read_exact(&mut brand).ok()?;
    if !matches!(
        &brand,
        b"isom" | b"iso2" | b"iso4" | b"iso5" | b"iso6" | b"mp41" | b"mp42" | b"avc1"
    ) {
        return None;
    }
    let mut moov = None;
    let mut data = false;
    for _ in 0..4096 {
        if bounds.is_empty() {
            data.then_some(())?;
            return valid_movie(file, moov?, true);
        }
        let (name, body) = next_atom(file, &mut bounds)?;
        match &name {
            b"moov" if moov.is_none() => moov = Some(body),
            b"mdat" if !body.is_empty() => data = true,
            b"free" | b"skip" | b"wide" | b"uuid" | b"meta" | b"sidx" | b"moof" | b"mfra"
            | b"prft" | b"emsg" | b"pdin" | b"udta" => {}
            _ => return None,
        }
    }
    None
}

pub fn quicktime_identifier(path: &Path) -> Option<String> {
    quicktime_identifier_in(&mut File::open(path).ok()?)
}

/// Re-read metadata on an anonymous publication copy without reopening its path.
pub fn quicktime_identifier_in(file: &mut File) -> Option<String> {
    let end = file.metadata().ok()?.len();
    let moov = find_atom(file, 0..end, b"moov")?;
    quicktime_text(file, moov, b"com.apple.quicktime.content.identifier")
}

fn quicktime_text(file: &mut File, moov: std::ops::Range<u64>, key: &[u8]) -> Option<String> {
    // Apple 设备直接写入 moov/meta，部分转码工具使用 moov/udta/meta。
    let meta = find_atom(file, moov.clone(), b"meta").or_else(|| {
        let udta = find_atom(file, moov, b"udta")?;
        find_atom(file, udta, b"meta")
    })?;
    // QuickTime meta 无版本前缀，ISO BMFF meta 带 4 字节 version/flags。
    let (children, keys) = [meta.start.checked_add(4)?..meta.end, meta]
        .into_iter()
        .find_map(|bounds| find_atom(file, bounds.clone(), b"keys").map(|keys| (bounds, keys)))?;
    let len = usize::try_from(keys.end - keys.start).ok()?;
    if !(8..=524288).contains(&len) {
        return None;
    }
    let mut table = vec![0; len];
    file.read_exact(&mut table).ok()?;
    let count = u32::from_be_bytes(table[4..8].try_into().ok()?);
    let mut rest = &table[8..];
    for index in 1..=count {
        let size = u32::from_be_bytes(rest.get(..4)?.try_into().ok()?) as usize;
        if size < 8 {
            return None;
        }
        let entry = rest.get(..size)?;
        if &entry[4..8] == b"mdta" && &entry[8..] == key {
            let ilst = find_atom(file, children, b"ilst")?;
            let item = find_atom(file, ilst, &index.to_be_bytes())?;
            let data = find_atom(file, item, b"data")?;
            let len = usize::try_from(data.end - data.start).ok()?;
            if !(9..=264).contains(&len) {
                return None;
            }
            let mut text = vec![0; len];
            file.read_exact(&mut text).ok()?;
            if text[..4] != 1u32.to_be_bytes() {
                return None;
            }
            let id = std::str::from_utf8(&text[8..])
                .ok()?
                .trim_matches('\0')
                .trim();
            return (!id.is_empty()).then(|| id.to_owned());
        }
        rest = &rest[size..];
    }
    None
}
