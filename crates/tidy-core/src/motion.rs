//! Bounded Apple MakerNote and JPEG/XMP readers. No image decoding or video payload reads.
use quick_xml::{Reader, events::Event};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};

/// Apple MakerNote uses a big-endian IFD with offsets relative to the note itself.
pub fn apple_identifier(note: &[u8]) -> Option<&str> {
    let body = note.strip_prefix(b"Apple iOS\0\0\x01MM")?;
    let count = usize::from(u16::from_be_bytes(body.get(..2)?.try_into().ok()?));
    let table = body.get(2..2 + count * 12)?;
    let mut found = None;
    for entry in table.chunks_exact(12) {
        if entry[..4] != [0, 17, 0, 2] {
            continue;
        } // AssetIdentifier, ASCII
        let size = u32::from_be_bytes(entry[4..8].try_into().ok()?) as usize;
        let offset = u32::from_be_bytes(entry[8..12].try_into().ok()?) as usize;
        if !(5..=257).contains(&size) || offset < 16 + count * 12 || found.is_some() {
            return None;
        }
        let data = note.get(offset..offset.checked_add(size)?)?;
        let id = std::str::from_utf8(data)
            .ok()?
            .trim_end_matches('\0')
            .trim();
        if id.is_empty() || id.len() > 256 || !id.is_ascii() || id.chars().any(char::is_control) {
            return None;
        }
        found = Some(id);
    }
    found
}

#[derive(Default)]
pub struct Xmp {
    pub motion: bool,
    pub legacy_offset: Option<u64>,
    directory_length: Option<u64>,
    pub identifier: Option<String>,
}

pub fn parse_xmp(xml: &str) -> Option<Xmp> {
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
fn verified_offset(file: &mut File, xmp: &Xmp) -> std::io::Result<Option<u64>> {
    if !xmp.motion {
        return Ok(None);
    }
    let end = file.metadata()?.len();
    let header_end = file.stream_position()?;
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
        file.seek(SeekFrom::Start(start))?;
        let mut header = [0u8; 8];
        file.read_exact(&mut header)?;
        let size = u32::from_be_bytes(header[..4].try_into().unwrap()) as u64;
        if &header[4..] == b"ftyp" && (16..=len).contains(&size) {
            return Ok(Some(len));
        }
    }
    Ok(None)
}

fn jpeg_xmp(file: &mut File) -> std::io::Result<Option<Xmp>> {
    file.rewind()?;
    Ok(read_jpeg_xmp_from(file)?.and_then(|xml| parse_xmp(&xml)))
}

pub fn read_xmp_data(
    file: &mut File,
    policy: crate::Policy,
) -> std::io::Result<(bool, Option<String>)> {
    let Some(xmp) = jpeg_xmp(file)? else {
        return Ok((false, None));
    };
    let offset = verified_offset(file, &xmp);
    motion_info(policy, xmp.identifier, offset)
}

fn motion_info(
    policy: crate::Policy,
    id: Option<String>,
    offset: std::io::Result<Option<u64>>,
) -> std::io::Result<(bool, Option<String>)> {
    // The CLI can still use an Apple ID from APP1 if probing the MP4 tail
    // fails. A workspace refresh must surface that read error to the registry.
    match offset {
        Ok(offset) => Ok((offset.is_some(), id)),
        Err(_) if policy == crate::Policy::Cli017 => Ok((false, id)),
        Err(error) => Err(error),
    }
}

#[test]
fn unreadable_motion_tail_preserves_only_the_cli_identifier() {
    use crate::Policy;
    let probe = |mode| {
        motion_info(
            mode,
            Some("apple".into()),
            Err(std::io::ErrorKind::UnexpectedEof.into()),
        )
    };
    assert_eq!(
        probe(Policy::Cli017).unwrap(),
        (false, Some("apple".into()))
    );
    assert_eq!(
        probe(Policy::Workspace023).unwrap_err().kind(),
        std::io::ErrorKind::UnexpectedEof
    );
}

pub fn motion_photo_offset_in(file: &mut File) -> Option<u64> {
    let xmp = jpeg_xmp(file).ok()??;
    verified_offset(file, &xmp).ok()?
}

// 不完整 JPEG 段按无 XMP 处理，其他 I/O 错误必须告知调用方。
fn read_complete(reader: &mut impl Read, buf: &mut [u8]) -> std::io::Result<bool> {
    match reader.read_exact(buf) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
        Err(e) => Err(e),
    }
}

/// JPEG 段有明确长度；仅读取头部，绝不进入 SOS 后的压缩图像或尾部视频。
/// 512 KiB 是畸形/超长头部的总预算，不再是每张照片固定的读取量。
pub fn read_jpeg_xmp_from(reader: impl Read) -> std::io::Result<Option<String>> {
    const XMP_HEADER: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
    let mut reader = reader.take(512 * 1024);
    let mut pair = [0u8; 2];
    if !read_complete(&mut reader, &mut pair)? || pair != [0xff, 0xd8] {
        return Ok(None);
    }
    loop {
        if !read_complete(&mut reader, &mut pair)? || pair[0] != 0xff {
            return Ok(None);
        }
        // JPEG permits repeated 0xff fill bytes preceding a marker.
        while pair[1] == 0xff {
            if !read_complete(&mut reader, &mut pair[1..])? {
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
        if !read_complete(&mut reader, &mut pair)? {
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
            if !read_complete(&mut reader, &mut payload)? {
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
