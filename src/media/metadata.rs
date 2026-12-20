use super::TimeSource;
use anyhow::Result;
use chrono::{DateTime, Local};
use nom_exif::{EntryValue, ExifTag, MediaParser, MediaSource, TrackInfoTag};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use tidy_core::{
    Policy, TimeEvidence,
    motion::apple_identifier,
    time::{ExifDates, checked_wall},
};

// Preserve seeking for HEIF/RAW and limit the bytes requested from any one file.
// A malformed header should fall back to the filesystem timestamp.
const MAX_METADATA_READ: usize = 8 * 1024 * 1024;
struct MetadataReader {
    file: File,
    remaining: usize,
}
impl MetadataReader {
    fn open(path: &Path) -> io::Result<Self> {
        Ok(Self {
            file: File::open(path)?,
            remaining: MAX_METADATA_READ,
        })
    }
}
impl Read for MetadataReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let cap = buf.len().min(self.remaining);
        if cap == 0 {
            return Ok(0);
        }
        let n = self.file.read(&mut buf[..cap])?;
        self.remaining -= n;
        Ok(n)
    }
}
impl Seek for MetadataReader {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.file.seek(pos)
    }
}

fn read_exif(path: &Path) -> Result<nom_exif::ExifIter> {
    let ms = MediaSource::seekable(MetadataReader::open(path)?)?;
    anyhow::ensure!(ms.has_exif(), "无图片元数据");
    Ok(MediaParser::new().parse(ms)?)
}

fn parse_exif_dt(value: &EntryValue) -> Option<TimeEvidence> {
    match value {
        EntryValue::Time(dt) => Some(TimeEvidence::exif(checked_wall(*dt)?, Some(*dt.offset()))),
        EntryValue::NaiveDateTime(dt) => Some(TimeEvidence::exif(*dt, None)),
        _ => TimeEvidence::exif_text(&value.to_string()),
    }
}

pub fn extract_time(path: &Path) -> Result<(DateTime<Local>, TimeSource)> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase())
        .unwrap_or_default();

    let is_video = matches!(
        tidy_core::format::classify_extension(&ext),
        Some(tidy_core::MediaType::Vdo)
    );

    let observed = if matches!(ext.as_str(), "mov" | "mp4" | "m4v" | "3gp" | "3g2") {
        super::livephoto::quicktime_time(path)
    } else if is_video {
        try_video_time(path).ok()
    } else {
        try_image_exif(path).ok()
    };
    if let Some(date) = observed.and_then(|e| e.legacy_local()) {
        // v0.1.7 exposes a single log label for all embedded timestamps.
        return Ok((date, TimeSource::ExifDateTime));
    }

    let fallback = TimeEvidence::fallback(Policy::Cli017, &std::fs::metadata(path)?)?;
    let dt = fallback
        .legacy_local()
        .ok_or_else(|| anyhow::anyhow!("文件时间超出归档年份范围 0001–9999: {}", path.display()))?;
    Ok((dt, fallback.source))
}

fn try_image_exif(path: &Path) -> Result<TimeEvidence> {
    let mut dates = ExifDates::default();
    for entry in read_exif(path)? {
        let original = match entry.tag() {
            Some(ExifTag::DateTimeOriginal) => true,
            Some(ExifTag::CreateDate) => false,
            _ => continue,
        };
        if let Some(value) = entry.get_value() {
            dates.observe(Policy::Cli017, original, parse_exif_dt(value));
        }
    }
    dates
        .best()
        .ok_or_else(|| anyhow::anyhow!("no EXIF datetime found"))
}

fn try_video_time(path: &Path) -> Result<TimeEvidence> {
    let ms = MediaSource::seekable(MetadataReader::open(path)?)?;
    anyhow::ensure!(ms.has_track(), "无视频轨道");
    let info: nom_exif::TrackInfo = MediaParser::new().parse(ms)?;
    let value = info
        .get(TrackInfoTag::CreateDate)
        .ok_or_else(|| anyhow::anyhow!("no video creation_time found"))?;
    parse_video_dt(value).ok_or_else(|| anyhow::anyhow!("no video creation_time found"))
}

fn parse_video_dt(value: &EntryValue) -> Option<TimeEvidence> {
    let dt = match value {
        EntryValue::Time(dt) => *dt,
        EntryValue::NaiveDateTime(dt) => return TimeEvidence::video_track(*dt, None),
        _ => DateTime::parse_from_rfc3339(&value.to_string()).ok()?,
    };
    TimeEvidence::video_track(checked_wall(dt)?, Some(*dt.offset()))
}

/// Match the image's Apple asset ID to com.apple.quicktime.content.identifier in its MOV.
pub fn read_content_identifier(path: &Path) -> Option<String> {
    // TrackInfoTag in nom-exif 2.x omits custom QuickTime keys.
    if path.extension()?.to_str()?.eq_ignore_ascii_case("mov") {
        return super::livephoto::quicktime_identifier(path);
    }
    if super::format::detect_media_type(path) != Some(super::MediaType::Img) {
        return None;
    }
    let iter = read_exif(path).ok()?;

    for entry in iter {
        let id = match (entry.tag_code(), entry.get_value()) {
            (0x927c, Some(EntryValue::Undefined(note))) => apple_identifier(note),
            (0x9999, Some(v)) => v.as_str().map(str::trim),
            _ => None,
        };
        if let Some(id) = id.filter(|id| !id.is_empty() && id.len() <= 256) {
            return Some(id.to_owned());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn out_of_range_offset_falls_back_without_panicking() {
        let east = chrono::FixedOffset::east_opt(3600).unwrap();
        let extreme = EntryValue::Time(DateTime::<chrono::Utc>::MAX_UTC.with_timezone(&east));
        assert!(parse_exif_dt(&extreme).is_none());
        assert!(parse_video_dt(&extreme).is_none());
    }

    #[test]
    fn renamed_jpeg_and_seeks_cannot_exhaust_metadata_budget() {
        use std::io::Write;
        let mut sample = tempfile::Builder::new().suffix(".mov").tempfile().unwrap();
        sample.write_all(b"\xff\xd8\xff\xe1\0\0").unwrap();
        sample
            .as_file()
            .set_len((MAX_METADATA_READ * 2) as u64)
            .unwrap();
        assert!(matches!(
            extract_time(sample.path()).unwrap().1,
            TimeSource::FileModified
        ));
        assert!(read_content_identifier(sample.path()).is_none());
        let mut reader = MetadataReader::open(sample.path()).unwrap();
        let mut first = [0u8; 128];
        reader.read_exact(&mut first).unwrap();
        reader.rewind().unwrap();
        assert_eq!(
            io::copy(&mut reader, &mut io::sink()).unwrap(),
            (MAX_METADATA_READ - first.len()) as u64
        );
        reader.rewind().unwrap();
        assert_eq!(reader.read(&mut first).unwrap(), 0);
    }

    #[test]
    fn apple_note_rejects_corrupt_bounds() {
        let mut note =
            b"Apple iOS\0\0\x01MM\0\x01\0\x11\0\x02\0\0\0\x06\0\0\0\x20\0\0\0\0abcde\0".to_vec();
        assert_eq!(apple_identifier(&note), Some("abcde"));
        for len in 0..note.len() {
            assert_eq!(apple_identifier(&note[..len]), None);
        }
        note[24..28].fill(0xff);
        assert_eq!(apple_identifier(&note), None);
    }
}
