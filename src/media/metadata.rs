use super::TimeSource;
use anyhow::Result;
use chrono::{DateTime, Datelike, Local, NaiveDateTime, TimeZone, Utc};
use nom_exif::{EntryValue, ExifTag, MediaParser, MediaSource, TrackInfoTag};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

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

fn parse_exif_dt(value: &EntryValue) -> Option<NaiveDateTime> {
    value.as_time_components().map(|(dt, _)| dt).or_else(|| {
        NaiveDateTime::parse_from_str(value.to_string().trim(), "%Y:%m:%d %H:%M:%S").ok()
    })
}

// Avoid local-time conversion at chrono's extremes. UTC years 0 and 10000
// can still cross the local boundary into a valid four-digit year.
pub(super) fn archive_time(utc: DateTime<Utc>) -> Option<DateTime<Local>> {
    if !(0..=10000).contains(&utc.naive_utc().year()) {
        return None;
    }
    let local = utc.with_timezone(&Local);
    (1..=9999).contains(&local.year()).then_some(local)
}

fn filesystem_time(time: SystemTime) -> Option<DateTime<Local>> {
    // DateTime::from(SystemTime) can panic on out-of-range filesystem values.
    let nanos = match time.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(e) => -(e.duration().as_nanos() as i128),
    };
    let seconds = i64::try_from(nanos.div_euclid(1_000_000_000)).ok()?;
    let fraction = nanos.rem_euclid(1_000_000_000) as u32;
    archive_time(DateTime::from_timestamp(seconds, fraction)?)
}

pub fn extract_time(path: &Path) -> Result<(DateTime<Local>, TimeSource)> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase())
        .unwrap_or_default();

    let is_video = matches!(
        ext.as_str(),
        "mp4"
            | "m4v"
            | "mov"
            | "3gp"
            | "3g2"
            | "avi"
            | "mkv"
            | "mpeg"
            | "mpg"
            | "mpe"
            | "webm"
            | "wmv"
            | "flv"
            | "mts"
            | "m2ts"
    );

    if matches!(ext.as_str(), "mov" | "mp4" | "m4v" | "3gp" | "3g2") {
        if let Some(dt) = super::livephoto::quicktime_time(path) {
            return Ok((dt, TimeSource::ExifDateTime));
        }
    } else if is_video {
        if let Ok(r) = try_video_time(path) {
            return Ok(r);
        }
    } else if let Ok(r) = try_image_exif(path) {
        return Ok(r);
    }

    // Fallback: filesystem time
    let meta = std::fs::metadata(path)?;
    let (stamp, source) = match meta.modified() {
        Ok(t) => (t, TimeSource::FileModified),
        Err(_) => (meta.created()?, TimeSource::FileCreated),
    };
    let dt = filesystem_time(stamp)
        .ok_or_else(|| anyhow::anyhow!("文件时间超出归档年份范围 0001–9999: {}", path.display()))?;
    Ok((dt, source))
}

fn try_image_exif(path: &Path) -> Result<(DateTime<Local>, TimeSource)> {
    let iter = read_exif(path)?;

    let mut dt_original: Option<NaiveDateTime> = None;
    let mut dt_digitized: Option<NaiveDateTime> = None;

    for entry in iter {
        match entry.tag() {
            Some(ExifTag::DateTimeOriginal) => {
                if let Some(v) = entry.get_value() {
                    dt_original = parse_exif_dt(v);
                }
            }
            Some(ExifTag::CreateDate) => {
                if let Some(v) = entry.get_value() {
                    dt_digitized = parse_exif_dt(v);
                }
            }
            _ => {}
        }
    }

    if let Some(dt) = dt_original.or(dt_digitized) {
        anyhow::ensure!((1..=9999).contains(&dt.year()), "EXIF 年份超出范围");
        let local = Local
            .from_local_datetime(&dt)
            .earliest()
            .ok_or_else(|| anyhow::anyhow!("EXIF 本地时间无效"))?;
        return Ok((local, TimeSource::ExifDateTime));
    }

    anyhow::bail!("no EXIF datetime found")
}

fn try_video_time(path: &Path) -> Result<(DateTime<Local>, TimeSource)> {
    let ms = MediaSource::seekable(MetadataReader::open(path)?)?;
    anyhow::ensure!(ms.has_track(), "无视频轨道");
    let mut parser = MediaParser::new();
    let info: nom_exif::TrackInfo = parser.parse(ms)?;

    if let Some(v) = info.get(TrackInfoTag::CreateDate) {
        let dt = match v {
            EntryValue::Time(dt) => dt.to_utc(),
            EntryValue::NaiveDateTime(ndt) => ndt.and_utc(),
            _ => DateTime::parse_from_rfc3339(&v.to_string())?.to_utc(),
        };
        // A zero mvhd timestamp is the QuickTime epoch, not the capture date.
        if dt.timestamp() != -2_082_844_800 {
            if let Some(local) = archive_time(dt) {
                return Ok((local, TimeSource::ExifDateTime));
            }
        }
    }
    anyhow::bail!("no video creation_time found")
}

/// Apple MakerNote uses a big-endian IFD with offsets relative to the note itself.
fn apple_identifier(note: &[u8]) -> Option<&str> {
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
    fn rejects_out_of_range_timestamps_before_timezone_conversion() {
        assert!(archive_time(DateTime::<Utc>::MAX_UTC).is_none());
        assert!(archive_time(DateTime::<Utc>::MIN_UTC).is_none());
        for year in [0, 1, 9999, 10000] {
            let stamp = Utc.with_ymd_and_hms(year, 6, 1, 12, 0, 0).unwrap();
            assert_eq!(archive_time(stamp).is_some(), (1..=9999).contains(&year));
        }
        let invalid = UNIX_EPOCH + std::time::Duration::from_secs(253_433_923_200);
        assert!(filesystem_time(invalid).is_none());
        let before = UNIX_EPOCH - std::time::Duration::from_millis(750);
        assert_eq!(filesystem_time(before).unwrap().timestamp_millis(), -750);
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
