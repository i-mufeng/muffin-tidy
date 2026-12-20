//! Inspect only the verified managed copy. Unsupported tags never block intake.
use chrono::{DateTime, Datelike};
use nom_exif::{EntryValue, ExifTag, MediaParser, MediaSource};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    path::Path,
};
use tidy_core::{
    Policy, TimeEvidence,
    motion::{apple_identifier, read_xmp_data},
    quicktime::{observed_time, quicktime_identifier, valid_companion, video_duration},
    time::{ExifDates, checked_wall},
};

const POLICY: Policy = Policy::Catalog1;

#[derive(Default, Debug, Clone, Serialize, Deserialize)]
pub(super) struct Metadata {
    pub content_id: Option<String>,
    pub embedded: bool,
    pub duration: Option<f64>,
    pub valid_movie: bool,
    pub capture_time: String,
    pub offset: Option<i32>,
    pub raw_time: Option<String>,
    pub source: String,
    pub precision: String,
    pub mtime_ms: Option<i64>,
}

// Seeking past the video or RAW data should not reset the read budget.
struct Bounded(File, usize);
impl Read for Bounded {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let cap = buf.len().min(self.1);
        let n = self.0.read(&mut buf[..cap])?;
        self.1 -= n;
        Ok(n)
    }
}
impl Seek for Bounded {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.0.seek(pos)
    }
}

pub(crate) fn image_identifier(file: &File) -> Option<String> {
    let mut meta = Metadata::default();
    image(file.try_clone().ok()?, &mut meta, true);
    meta.content_id
}

fn image(mut file: File, meta: &mut Metadata, unique: bool) -> Option<TimeEvidence> {
    (meta.embedded, meta.content_id) = read_xmp_data(&mut file, POLICY).unwrap_or_default();
    file.rewind().ok()?;
    let input = MediaSource::seekable(Bounded(file, 8 * 1024 * 1024)).ok()?;
    if !input.has_exif() {
        return None;
    }
    let entries: nom_exif::ExifIter = MediaParser::new().parse(input).ok()?;
    let mut dates = ExifDates::default();
    for tag in entries {
        let Some(value) = tag.get_value() else {
            continue;
        };
        if unique || meta.content_id.is_none() {
            let id = match (tag.tag_code(), value) {
                (0x927c, EntryValue::Undefined(note)) => apple_identifier(note),
                (0x9999, v) => v.as_str().map(str::trim),
                _ => None,
            };
            if let Some(id) = id.filter(|id| !id.is_empty() && id.len() <= 256) {
                if unique && meta.content_id.is_some() {
                    // Keep historical import policy, but never rewrite a file
                    // with multiple independent sources of pairing metadata.
                    meta.content_id = None;
                    return None;
                }
                meta.content_id = Some(id.to_owned());
            }
        }
        let original = match tag.tag() {
            Some(ExifTag::DateTimeOriginal) => true,
            Some(ExifTag::CreateDate) => false,
            _ => continue,
        };
        let time = match value {
            EntryValue::Time(dt) => {
                checked_wall(*dt).map(|wall| TimeEvidence::exif(wall, Some(*dt.offset())))
            }
            EntryValue::NaiveDateTime(dt) => Some(TimeEvidence::exif(*dt, None)),
            _ => TimeEvidence::exif_text(&value.to_string()),
        };
        dates.observe(POLICY, original, time);
    }
    dates.best()
}

pub(super) fn read(path: &Path, kind: &str) -> Metadata {
    let mut meta = Metadata::default();
    let date = match kind {
        "photo" | "raw" => File::open(path)
            .ok()
            .and_then(|file| image(file, &mut meta, false)),
        "video" => {
            meta.content_id = quicktime_identifier(path);
            meta.duration = video_duration(path);
            meta.valid_movie = valid_companion(path, true);
            observed_time(path, POLICY)
        }
        _ => None,
    };
    if let Some(t) = date {
        meta.source = format!("{:?}", t.source);
        meta.precision = format!("{:?}", t.precision);
        meta.offset = t.offset.map(|offset| offset.local_minus_utc());
        meta.capture_time = t
            .calendar(POLICY)
            .map(|dt| dt.format("%Y-%m-%d %H:%M:%S").to_string())
            .unwrap_or_default();
        meta.raw_time = t.raw.or_else(|| t.wall.map(|dt| dt.to_string()));
    }
    meta
}

impl Metadata {
    pub fn with_mtime(mut self, mtime_ms: Option<i64>) -> Self {
        self.mtime_ms = mtime_ms;
        if self.capture_time.is_empty() {
            if let Some(dt) = mtime_ms
                .and_then(DateTime::from_timestamp_millis)
                .filter(|dt| (1..=9999).contains(&dt.year()))
            {
                self.capture_time = dt.format("%Y-%m-%d %H:%M:%S").to_string();
                self.source = "FileModified".into();
                self.offset = Some(0);
                self.precision = "Milliseconds".into();
            }
        }
        self
    }
}
