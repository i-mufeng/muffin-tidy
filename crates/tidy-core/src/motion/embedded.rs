//! Byte ranges for JPEG Motion Photos, for use on an already opened source.
//! https://developer.android.com/media/platform/motion-photo-format
use super::{invalid, jpeg_header, parse_xmp};
use crate::quicktime::{embedded_mp4, next_atom};
use std::{
    io::{self, Read, Seek, SeekFrom},
    ops::Range,
};

#[derive(Default)]
pub(super) struct Item {
    mime: Option<String>,
    semantic: Option<String>,
    length: Option<String>,
    padding: Option<String>,
    duplicate: bool,
}

impl Item {
    pub(super) fn property(&mut self, key: &[u8], value: String) {
        let field = match key {
            b"Mime" => &mut self.mime,
            b"Semantic" => &mut self.semantic,
            b"Length" => &mut self.length,
            b"Padding" => &mut self.padding,
            _ => return,
        };
        self.duplicate |= field.replace(value).is_some();
    }
}

#[derive(Default)]
pub(super) struct Layout {
    primary: bool,
    padding: u64,
    gain_map: u64,
    invalid: bool,
}

impl Layout {
    // Keep the legacy preview hint even when the directory is insufficient
    // for publication. Only a complete, unambiguous layout can yield a range.
    pub(super) fn add(&mut self, item: Item, video: &mut Option<u64>, in_directory: bool) {
        if item.semantic.is_none()
            && item.mime.is_none()
            && item.length.is_none()
            && item.padding.is_none()
        {
            return;
        }
        let length = item.length.as_deref().unwrap_or("0").parse::<u64>().ok();
        let padding = item.padding.as_deref().unwrap_or("0").parse::<u64>().ok();
        self.invalid |= !in_directory
            || item.duplicate
            || video.is_some()
            || length.is_none()
            || padding.is_none();
        match (item.semantic.as_deref(), item.mime.as_deref()) {
            (Some("Primary"), Some("image/jpeg")) => {
                self.invalid |= self.primary || length != Some(0);
                self.primary = true;
                self.padding = padding.unwrap_or(0);
            }
            (Some("GainMap"), Some("image/jpeg")) => {
                self.invalid |=
                    !self.primary || self.gain_map != 0 || padding != Some(0) || length == Some(0);
                self.gain_map = length.unwrap_or(0);
            }
            (Some("MotionPhoto"), Some("video/mp4")) => {
                self.invalid |= !self.primary || length == Some(0) || padding != Some(0);
                *video = length;
            }
            _ => self.invalid = true,
        }
    }
}

pub(super) fn motion_hint(xml: &str) -> bool {
    xml.contains("MotionPhoto") || xml.contains("MicroVideo")
}

/// A valid HEIF file containing a top-level mpvd is not an ordinary still.
/// Unsupported or malformed box layouts fail closed. Restore the cursor on exit.
pub fn has_mpvd(file: &mut (impl Read + Seek)) -> io::Result<bool> {
    let result = (|| {
        let mut bounds = 0..file.seek(SeekFrom::End(0))?;
        let (name, _) = next_atom(file, &mut bounds).ok_or_else(invalid)?;
        if &name != b"ftyp" {
            return Err(invalid());
        }
        for _ in 0..4096 {
            if bounds.is_empty() {
                return Ok(false);
            }
            let (name, _) = next_atom(file, &mut bounds).ok_or_else(invalid)?;
            if &name == b"mpvd" {
                return Ok(true);
            }
        }
        Err(invalid())
    })();
    file.rewind()?;
    result
}

/// Return the exact MP4 bytes, or None for a JPEG with no motion evidence.
/// A damaged or conflicting claim must never fall back to an ordinary photo.
/// Validates container structure, not codec decodability. Rewinds on exit.
pub fn embedded_video(file: &mut (impl Read + Seek)) -> io::Result<Option<Range<u64>>> {
    let result = inspect(file);
    file.rewind()?;
    result
}

fn inspect(file: &mut (impl Read + Seek)) -> io::Result<Option<Range<u64>>> {
    file.rewind()?;
    let jpeg = jpeg_header(&mut *file, true)?;
    let end = file.seek(SeekFrom::End(0))?;
    let Some(xml) = jpeg.xml.filter(|xml| motion_hint(xml)) else {
        // A trailer without a declared length may be a vendor-specific
        // motion photo. Do not guess the range or send it as a plain JPEG.
        if jpeg.scan {
            check_eoi(file, end)?;
        } else if end > jpeg.header_end {
            let trailer = end - jpeg.header_end;
            if trailer > 4096 {
                return Err(invalid());
            }
            file.seek(SeekFrom::Start(jpeg.header_end))?;
            let mut tail = vec![0; trailer as usize];
            file.read_exact(&mut tail)?;
            if tail.windows(4).any(|w| w == b"ftyp") {
                return Err(invalid());
            }
        }
        return Ok(None);
    };
    let xmp = parse_xmp(&xml).ok_or_else(invalid)?;
    let layout = xmp.layout;
    if !jpeg.scan
        || !xmp.motion
        || xmp.invalid
        || layout.invalid
        || layout.primary != xmp.directory_length.is_some()
    {
        return Err(invalid());
    }
    if let (Some(legacy), Some(modern)) = (xmp.legacy_offset, xmp.directory_length) {
        if legacy != modern {
            return Err(invalid());
        }
    }
    let len = xmp
        .directory_length
        .or(xmp.legacy_offset)
        .ok_or_else(invalid)?;
    let start = end.checked_sub(len).ok_or_else(invalid)?;
    let map_start = start.checked_sub(layout.gain_map).ok_or_else(invalid)?;
    let still_end = map_start.checked_sub(layout.padding).ok_or_else(invalid)?;
    file.seek(SeekFrom::Start(jpeg.header_end))?;
    let mut pair = [0; 2];
    file.read_exact(&mut pair)?;
    let scan_len = u64::from(u16::from_be_bytes(pair));
    if scan_len < 2 || still_end <= jpeg.header_end + scan_len + 2 {
        return Err(invalid());
    }
    check_eoi(file, still_end)?;
    if layout.padding > 0 {
        // Only support bounded filler bytes. Do not interpret arbitrary
        // vendor metadata or a second payload as primary-image padding.
        if layout.padding > super::HEADER_LIMIT {
            return Err(invalid());
        }
        let mut padding = vec![0; layout.padding as usize];
        file.read_exact(&mut padding)?;
        if !padding.iter().all(|&byte| matches!(byte, 0x00 | 0xff)) {
            return Err(invalid());
        }
    }
    if layout.gain_map > 0 {
        file.seek(SeekFrom::Start(map_start))?;
        file.read_exact(&mut pair)?;
        if pair != [0xff, 0xd8] || layout.gain_map < 4 {
            return Err(invalid());
        }
        check_eoi(file, start)?;
    }
    let video = start..end;
    embedded_mp4(file, video.clone()).ok_or_else(invalid)?;
    Ok(Some(video))
}

fn check_eoi(file: &mut (impl Read + Seek), end: u64) -> io::Result<()> {
    file.seek(SeekFrom::Start(end.checked_sub(2).ok_or_else(invalid)?))?;
    let mut marker = [0; 2];
    file.read_exact(&mut marker)?;
    if marker != [0xff, 0xd9] {
        return Err(invalid());
    }
    Ok(())
}
