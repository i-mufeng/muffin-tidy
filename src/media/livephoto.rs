use quick_xml::{Reader, events::Event};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

#[derive(Default)]
struct Xmp {
    motion: bool,
    legacy_offset: Option<u64>,
    directory_length: Option<u64>,
    identifier: Option<String>,
}

fn parse_xmp(xml: &str) -> Option<Xmp> {
    let mut reader = Reader::from_str(xml);
    let mut xmp = Xmp::default();
    loop {
        match reader.read_event().ok()? {
            Event::Start(tag) | Event::Empty(tag) => {
                let mut mp4 = false;
                let mut video_item = false;
                let mut length = None;
                for attr in tag.attributes() {
                    let attr = attr.ok()?;
                    let value = std::str::from_utf8(&attr.value).ok()?.trim();
                    match std::str::from_utf8(attr.key.as_ref()).ok()? {
                        "Camera:MotionPhoto"
                        | "GCamera:MotionPhoto"
                        | "GCamera:MicroVideo"
                        | "Camera:MicroVideo"
                        | "MicroVideo:MicroVideo" => {
                            xmp.motion |= value == "1";
                        }
                        "GCamera:MicroVideoOffset"
                        | "Camera:MicroVideoOffset"
                        | "MicroVideo:MicroVideoOffset" => xmp.legacy_offset = value.parse().ok(),
                        "apple-fi:Identifier" if !value.is_empty() && value.len() <= 256 => {
                            xmp.identifier = Some(value.to_owned());
                        }
                        "Item:Mime" => mp4 = value == "video/mp4",
                        "Item:Semantic" => video_item = value == "MotionPhoto",
                        "Item:Length" => length = value.parse().ok(),
                        _ => {}
                    }
                }
                if mp4 && video_item {
                    xmp.directory_length = length;
                }
            }
            Event::Eof => return Some(xmp),
            _ => {}
        }
    }
}

// XMP 标记可在转存时残留。只有范围有效且确实以 MP4 文件头开始时才提供播放。
fn verified_offset(file: &mut File, xmp: &Xmp) -> Option<u64> {
    if !xmp.motion {
        return None;
    }
    let end = file.metadata().ok()?.len();
    let header_end = file.stream_position().ok()?;
    for len in [xmp.directory_length, xmp.legacy_offset]
        .into_iter()
        .flatten()
    {
        let Some(start) = end.checked_sub(len) else {
            continue;
        };
        if len < 16 || start <= header_end {
            continue;
        }
        file.seek(SeekFrom::Start(start)).ok()?;
        let mut header = [0u8; 8];
        file.read_exact(&mut header).ok()?;
        let size = u32::from_be_bytes(header[..4].try_into().ok()?) as u64;
        if &header[4..] == b"ftyp" && (16..=len).contains(&size) {
            return Some(len);
        }
    }
    None
}

fn jpeg_xmp(file: &mut File) -> Option<Xmp> {
    file.rewind().ok()?;
    parse_xmp(&read_jpeg_xmp_from(file).ok()??)
}

pub fn read_xmp_data(path: &Path) -> (bool, Option<String>) {
    let Ok(mut file) = File::open(path) else {
        return (false, None);
    };
    let Some(xmp) = jpeg_xmp(&mut file) else {
        return (false, None);
    };
    (verified_offset(&mut file, &xmp).is_some(), xmp.identifier)
}

#[cfg(test)]
fn motion_photo_offset_in(file: &mut File) -> Option<u64> {
    let xmp = jpeg_xmp(file)?;
    verified_offset(file, &xmp)
}

/// JPEG 段有明确长度；仅读取头部，绝不进入 SOS 后的压缩图像或尾部视频。
/// 512 KiB 是畸形/超长头部的总预算，不再是每张照片固定的读取量。
fn read_jpeg_xmp_from(reader: impl Read) -> anyhow::Result<Option<String>> {
    const XMP_HEADER: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
    let mut reader = reader.take(512 * 1024);
    let mut pair = [0u8; 2];
    if reader.read_exact(&mut pair).is_err() || pair != [0xff, 0xd8] {
        return Ok(None);
    }
    loop {
        if reader.read_exact(&mut pair).is_err() || pair[0] != 0xff {
            return Ok(None);
        }
        // JPEG permits repeated 0xff fill bytes preceding a marker.
        while pair[1] == 0xff {
            if reader.read_exact(&mut pair[1..]).is_err() {
                return Ok(None);
            }
        }
        match pair[1] {
            0xda | 0xd9 => return Ok(None), // SOS / EOI
            0x01 | 0xd0..=0xd7 => continue, // standalone markers
            0x00 | 0xd8 => return Ok(None), // invalid outside entropy data
            _ => {}
        }
        let marker = pair[1];
        if reader.read_exact(&mut pair).is_err() {
            return Ok(None);
        }
        let length = u16::from_be_bytes(pair) as usize;
        if length < 2 {
            return Ok(None);
        }
        let payload_len = length - 2;
        if payload_len as u64 > reader.limit() {
            return Ok(None);
        }
        if marker == 0xe1 {
            let mut payload = vec![0; payload_len];
            if reader.read_exact(&mut payload).is_err() {
                return Ok(None);
            }
            if payload.starts_with(XMP_HEADER) {
                return Ok(Some(
                    String::from_utf8_lossy(&payload[XMP_HEADER.len()..]).into_owned(),
                ));
            }
        } else {
            let copied = std::io::copy(
                &mut reader.by_ref().take(payload_len as u64),
                &mut std::io::sink(),
            )?;
            if copied != payload_len as u64 {
                return Ok(None);
            }
        }
    }
}

// nom-exif 2.x reads mvhd as version 0 only. Read the versioned fields
// directly, never loading a moov or mdat payload into memory.
struct MovieHeader {
    created: u64,
    scale: u32,
    duration: u64,
}

fn movie_header(file: &mut File, moov: std::ops::Range<u64>) -> Option<MovieHeader> {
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
            created: u64::from_be_bytes(data[4..12].try_into().ok()?),
            scale: u32::from_be_bytes(data[20..24].try_into().ok()?),
            duration: u64::from_be_bytes(data[24..32].try_into().ok()?),
        }),
        _ => None,
    }
}

pub(super) fn quicktime_time(path: &Path) -> Option<chrono::DateTime<chrono::Local>> {
    use chrono::DateTime;
    let mut file = File::open(path).ok()?;
    let end = file.metadata().ok()?.len();
    let moov = find_atom(&mut file, 0..end, b"moov")?;
    if let Some(value) =
        quicktime_text(&mut file, moov.clone(), b"com.apple.quicktime.creationdate")
    {
        if let Ok(date) = DateTime::parse_from_rfc3339(&value)
            .or_else(|_| DateTime::parse_from_str(&value, "%Y-%m-%dT%H:%M:%S%.f%z"))
        {
            return super::metadata::archive_time(date.to_utc());
        }
    }
    let created = movie_header(&mut file, moov)?.created;
    if created == 0 {
        return None;
    }
    let unix = i64::try_from(created).ok()?.checked_sub(2_082_844_800)?;
    super::metadata::archive_time(DateTime::from_timestamp(unix, 0)?)
}

fn video_track(file: &mut File, trak: std::ops::Range<u64>) -> Option<()> {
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

pub(crate) fn valid_companion(path: &Path, exact: bool) -> bool {
    fn inspect(path: &Path, exact: bool) -> Option<()> {
        let mut file = File::open(path).ok()?;
        let end = file.metadata().ok()?.len();
        if find_atom(&mut file, 0..end, b"mdat")?.is_empty() {
            return None;
        }
        let mut moov = find_atom(&mut file, 0..end, b"moov")?;
        let header = movie_header(&mut file, moov.clone())?;
        if header.scale == 0
            || matches!(header.duration, 0 | u64::MAX)
            || (!exact && header.duration > u64::from(header.scale) * 5)
        {
            return None;
        }
        // QuickTime movies may have audio or timed metadata tracks before the video.
        for _ in 0..128 {
            let track = find_atom(&mut file, moov.clone(), b"trak")?;
            moov.start = track.end;
            if video_track(&mut file, track).is_some() {
                return Some(());
            }
        }
        None
    }
    inspect(path, exact).is_some()
}

// Only inspect bounded QuickTime metadata. Seek over mdat without reading movie bytes.
fn find_atom(
    file: &mut File,
    bounds: std::ops::Range<u64>,
    kind: &[u8; 4],
) -> Option<std::ops::Range<u64>> {
    let mut start = bounds.start;
    for _ in 0..4096 {
        if bounds.end.checked_sub(start)? < 8 {
            return None;
        }
        file.seek(SeekFrom::Start(start)).ok()?;
        let mut header = [0u8; 8];
        file.read_exact(&mut header).ok()?;
        let short = u32::from_be_bytes(header[..4].try_into().ok()?) as u64;
        let (size, prefix) = match short {
            0 => (bounds.end - start, 8),
            1 if bounds.end - start >= 16 => {
                let mut large = [0; 8];
                file.read_exact(&mut large).ok()?;
                (u64::from_be_bytes(large), 16)
            }
            n => (n, 8),
        };
        let end = start.checked_add(size)?;
        if end > bounds.end || size < prefix {
            return None;
        }
        if &header[4..] == kind {
            return Some(start + prefix..end);
        }
        start = end;
    }
    None
}

pub(super) fn quicktime_identifier(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let end = file.metadata().ok()?.len();
    let moov = find_atom(&mut file, 0..end, b"moov")?;
    quicktime_text(&mut file, moov, b"com.apple.quicktime.content.identifier")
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    struct CountingReader {
        data: Cursor<Vec<u8>>,
        bytes: usize,
    }
    impl Read for CountingReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let count = self.data.read(buf)?;
            self.bytes += count;
            Ok(count)
        }
    }
    fn segment(jpeg: &mut Vec<u8>, marker: u8, payload: &[u8]) {
        jpeg.extend_from_slice(&[0xff, marker]);
        jpeg.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
        jpeg.extend_from_slice(payload);
    }
    #[test]
    fn jpeg_xmp_stops_at_app1_without_reading_image_payload() {
        let xml = r#"<x:xmpmeta GCamera:MotionPhoto="1" GCamera:MicroVideoOffset="4096" apple-fi:Identifier="live-123"/>"#;
        let mut jpeg = vec![0xff, 0xd8];
        segment(&mut jpeg, 0xe0, b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0");
        segment(&mut jpeg, 0xe1, b"Exif\0\0");
        let mut xmp = b"http://ns.adobe.com/xap/1.0/\0".to_vec();
        xmp.extend_from_slice(xml.as_bytes());
        segment(&mut jpeg, 0xe1, &xmp);
        let header_len = jpeg.len();
        jpeg.extend_from_slice(&[0xff, 0xda]);
        jpeg.resize(jpeg.len() + 1024 * 1024, 0xab);
        let mut reader = CountingReader {
            data: Cursor::new(jpeg),
            bytes: 0,
        };
        let actual = read_jpeg_xmp_from(&mut reader).unwrap().unwrap();
        assert_eq!(actual, xml);
        assert_eq!(reader.bytes, header_len);
        let xmp = parse_xmp(&actual).unwrap();
        assert!(xmp.motion);
        assert_eq!(xmp.identifier.as_deref(), Some("live-123"));
        assert_eq!(xmp.legacy_offset, Some(4096));
    }

    fn embedded(xml: &str, trailer: &[u8]) -> File {
        use std::io::Write;
        let mut jpeg = vec![0xff, 0xd8];
        let mut packet = b"http://ns.adobe.com/xap/1.0/\0".to_vec();
        packet.extend_from_slice(xml.as_bytes());
        segment(&mut jpeg, 0xe1, &packet);
        jpeg.extend_from_slice(&[0xff, 0xd9]);
        jpeg.extend_from_slice(trailer);
        let mut f = tempfile::tempfile().unwrap();
        f.write_all(&jpeg).unwrap();
        f
    }

    #[test]
    fn validates_legacy_and_directory_motion_ranges() {
        let mp4 = b"\0\0\0\x10ftypmp42\0\0\0\0";
        let legacy = "<x GCamera:MicroVideo='1' GCamera:MicroVideoOffset = '16'/>";
        let modern = "<x Camera:MotionPhoto='1'><Container:Item Item:Length='16' Item:Mime='video/mp4' Item:Semantic='MotionPhoto'/></x>";
        for xml in [legacy, modern] {
            assert_eq!(motion_photo_offset_in(&mut embedded(xml, mp4)), Some(16));
            assert_eq!(
                motion_photo_offset_in(&mut embedded(xml, b"not-a-video-file")),
                None
            );
            assert_eq!(motion_photo_offset_in(&mut embedded(xml, &[])), None);
        }
        let invalid = "<x GCamera:MicroVideo='1' GCamera:MicroVideoOffset='18446744073709551615'/>";
        assert_eq!(motion_photo_offset_in(&mut embedded(invalid, mp4)), None);
        assert!(
            parse_xmp("<x unrelated:Identifier='backup'/>")
                .unwrap()
                .identifier
                .is_none()
        );
    }

    #[test]
    fn accepts_vendor_motion_markers_without_matching_suffixes() {
        for key in [
            "Camera:MotionPhoto",
            "GCamera:MotionPhoto",
            "GCamera:MicroVideo",
            "Camera:MicroVideo",
            "MicroVideo:MicroVideo",
        ] {
            assert!(parse_xmp(&format!("<item {key}='1'/>")).unwrap().motion);
            assert!(!parse_xmp(&format!("<item {key}='0'/>")).unwrap().motion);
            assert!(
                !parse_xmp(&format!("<item Missing{key}='1'/>"))
                    .unwrap()
                    .motion
            );
        }
    }
    #[test]
    fn jpeg_without_xmp_stops_before_entropy_data() {
        let mut reader = CountingReader {
            data: Cursor::new(vec![0xff, 0xd8, 0xff, 0xda, 0, 2, 1, 2, 3]),
            bytes: 0,
        };
        assert!(read_jpeg_xmp_from(&mut reader).unwrap().is_none());
        assert_eq!(reader.bytes, 4);
    }
    #[test]
    fn corrupt_segments_and_truncated_headers_are_safe() {
        for bytes in [
            vec![],
            vec![0xff],
            vec![0xff, 0xd8, 0xff, 0xe1, 0, 0],
            vec![0xff, 0xd8, 0xff, 0xe1, 0, 1],
            vec![0xff, 0xd8, 0xff, 0xe1, 0, 99],
            vec![0xff, 0xd8, 0xff, 0xff],
            vec![0xff, 0xd8, 0xff, 0xd9],
        ] {
            assert!(read_jpeg_xmp_from(Cursor::new(bytes)).unwrap().is_none());
        }
    }
    #[test]
    fn malformed_header_cannot_exceed_read_budget() {
        let mut jpeg = vec![0xff, 0xd8];
        for _ in 0..20 {
            segment(&mut jpeg, 0xe2, &vec![0; 60_000]);
        }
        let mut reader = CountingReader {
            data: Cursor::new(jpeg),
            bytes: 0,
        };
        assert!(read_jpeg_xmp_from(&mut reader).unwrap().is_none());
        assert!(reader.bytes <= 512 * 1024);
    }
}
