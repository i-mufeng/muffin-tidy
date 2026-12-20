//! Bounded Apple MakerNote and JPEG/XMP readers. No image decoding or video payload reads.
mod embedded;
pub use embedded::{embedded_video, has_mpvd};

use quick_xml::{NsReader, events::Event, name::ResolveResult};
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
    layout: embedded::Layout,
    invalid: bool,
}

// Bind arbitrary XMP prefixes via their URI. Preserve the original, common
// unbound spellings for camera exports that omit XML namespace declarations.
fn namespace(ns: ResolveResult<'_>) -> Option<&'static str> {
    match ns {
        ResolveResult::Bound(uri) => match uri.as_ref() {
            b"http://ns.google.com/photos/1.0/camera/" => Some("camera"),
            b"http://ns.google.com/photos/1.0/container/" => Some("container"),
            b"http://ns.google.com/photos/1.0/container/item/" => Some("item"),
            _ => None,
        },
        ResolveResult::Unknown(prefix) => match prefix.as_slice() {
            b"Camera" | b"GCamera" | b"MicroVideo" => Some("camera"),
            b"Container" | b"GContainer" => Some("container"),
            b"Item" | b"GItem" | b"GContainerItem" => Some("item"),
            _ => None,
        },
        _ => None,
    }
}

pub fn parse_xmp(xml: &str) -> Option<Xmp> {
    let mut reader = NsReader::from_str(xml);
    let mut xmp = Xmp::default();
    let mut depth = 0u32;
    let mut root = false;
    let mut directory = None;
    let mut saw_directory = false;
    loop {
        let event = reader.read_event().ok()?;
        let opening = matches!(event, Event::Start(_));
        match event {
            Event::Start(tag) | Event::Empty(tag) => {
                if depth == 0 {
                    xmp.invalid |= root;
                    root = true;
                }
                depth += u32::from(opening);
                if depth > 128 {
                    return None;
                }
                let (ns, tag_name) = reader.resolve_element(tag.name());
                let container = namespace(ns) == Some("container");
                if container && tag_name.as_ref() == b"Directory" {
                    xmp.invalid |= !opening || saw_directory;
                    directory = Some(depth);
                    saw_directory = true;
                }
                let mut item = embedded::Item::default();
                for attr in tag.attributes() {
                    let attr = attr.ok()?;
                    let value = std::str::from_utf8(&attr.value).ok()?.trim();
                    if attr.key.as_ref() == b"apple-fi:Identifier"
                        && !value.is_empty()
                        && value.len() <= 256
                    {
                        xmp.identifier = Some(value.to_owned());
                    }
                    let (ns, key) = reader.resolve_attribute(attr.key);
                    match (namespace(ns), key.as_ref()) {
                        (Some("camera"), b"MotionPhoto" | b"MicroVideo") => {
                            xmp.motion |= value == "1";
                            xmp.invalid |= value != "1";
                        }
                        (Some("camera"), b"MicroVideoOffset") => {
                            xmp.invalid |= xmp.legacy_offset.is_some();
                            xmp.legacy_offset = value.parse().ok();
                            xmp.invalid |= xmp.legacy_offset.is_none();
                        }
                        (Some("camera"), b"MotionPhotoVersion" | b"MicroVideoVersion") => {
                            xmp.invalid |= value != "1";
                        }
                        (Some("item"), name) => item.property(name, value.to_owned()),
                        _ => {}
                    }
                }
                let in_directory = directory.is_some() && container && tag_name.as_ref() == b"Item";
                xmp.layout
                    .add(item, &mut xmp.directory_length, in_directory);
            }
            Event::End(_) => {
                if directory == Some(depth) {
                    directory = None;
                }
                depth = depth.checked_sub(1)?;
            }
            Event::Eof => {
                xmp.invalid |= saw_directory && xmp.directory_length.is_none();
                return (depth == 0 && root).then_some(xmp);
            }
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

const XMP_HEADER: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
const HEADER_LIMIT: u64 = 512 * 1024;

#[derive(Default)]
struct Jpeg {
    xml: Option<String>,
    header_end: u64,
    scan: bool,
}

fn invalid() -> std::io::Error {
    std::io::ErrorKind::InvalidData.into()
}

/// Preview stops at the first XMP. Publication checks all header segments so
/// a second packet cannot silently override or hide a motion claim.
fn jpeg_header(reader: impl Read, strict: bool) -> std::io::Result<Jpeg> {
    let mut jpeg = Jpeg::default();
    let mut reader = reader.take(HEADER_LIMIT);
    let mut pair = [0u8; 2];
    reader.read_exact(&mut pair)?;
    if pair != [0xff, 0xd8] {
        return Err(invalid());
    }
    loop {
        reader.read_exact(&mut pair)?;
        if pair[0] != 0xff {
            return Err(invalid());
        }
        while pair[1] == 0xff {
            reader.read_exact(&mut pair[1..])?;
        }
        match pair[1] {
            0xda | 0xd9 => {
                jpeg.header_end = HEADER_LIMIT - reader.limit();
                jpeg.scan = pair[1] == 0xda;
                return Ok(jpeg);
            }
            0x01 | 0xd0..=0xd7 => continue,
            0x00 | 0xd8 => return Err(invalid()),
            _ => {}
        }
        let marker = pair[1];
        reader.read_exact(&mut pair)?;
        let payload_len = u16::from_be_bytes(pair)
            .checked_sub(2)
            .ok_or_else(invalid)? as usize;
        if payload_len as u64 > reader.limit() {
            return Err(invalid());
        }
        if marker == 0xe1 {
            let mut payload = vec![0; payload_len];
            reader.read_exact(&mut payload)?;
            if let Some(xml) = payload.strip_prefix(XMP_HEADER) {
                if jpeg.xml.is_some() {
                    return Err(invalid());
                }
                jpeg.xml = Some(if strict {
                    std::str::from_utf8(xml).map_err(|_| invalid())?.to_owned()
                } else {
                    String::from_utf8_lossy(xml).into_owned()
                });
                if !strict {
                    return Ok(jpeg);
                }
            } else if strict
                && payload.starts_with(b"http://ns.adobe.com/xmp/extension/\0")
                && embedded::motion_hint(&String::from_utf8_lossy(&payload))
            {
                return Err(invalid());
            }
        } else {
            let copied = std::io::copy(
                &mut reader.by_ref().take(payload_len as u64),
                &mut std::io::sink(),
            )?;
            if copied != payload_len as u64 {
                return Err(invalid());
            }
        }
    }
}

/// Read at most 512 KiB and stop before entropy data. Treat malformed metadata
/// as absent during previews, while still propagating other I/O failures.
pub fn read_jpeg_xmp_from(reader: impl Read) -> std::io::Result<Option<String>> {
    match jpeg_header(reader, false) {
        Ok(jpeg) => Ok(jpeg.xml),
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::InvalidData
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}
