//! Time observations are independent of the parser and the machine's time zone.

use crate::{Policy, TimeSource};
use chrono::{DateTime, Datelike, FixedOffset, Local, NaiveDateTime, TimeZone, Utc};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Precision {
    Seconds,
    /// Number of supplied decimal places, including trailing zeroes.
    Fractional(u8),
    /// A parser or filesystem did not expose the original precision.
    Unknown,
}

/// Preserve the source calendar reading separately from any export naming policy.
/// An absent offset denotes a wall clock with no known location.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TimeEvidence {
    pub source: TimeSource,
    pub raw: Option<String>,
    pub wall: Option<NaiveDateTime>,
    pub offset: Option<FixedOffset>,
    pub precision: Precision,
}

impl TimeEvidence {
    pub const fn unknown() -> Self {
        Self {
            source: TimeSource::Unknown,
            raw: None,
            wall: None,
            offset: None,
            precision: Precision::Unknown,
        }
    }
}

const QUICKTIME_EPOCH: i64 = 2_082_844_800;
const LAST_SECOND: i64 = 253_402_300_799;

fn valid_wall(value: NaiveDateTime) -> Option<NaiveDateTime> {
    (1..=9999).contains(&value.year()).then_some(value)
}

/// Parser-provided instants near chrono's limits may overflow in naive_local().
pub fn checked_wall(value: DateTime<FixedOffset>) -> Option<NaiveDateTime> {
    value.naive_utc().checked_add_offset(*value.offset())
}

// Validate UTC *before* applying an offset. A UTC stamp just outside the
// four-digit range can still fall inside that range on the local calendar.
fn convert<Tz: TimeZone>(utc: DateTime<Utc>, zone: &Tz) -> Option<DateTime<Tz>> {
    if !(0..=10000).contains(&utc.naive_utc().year()) {
        return None;
    }
    let local = utc.with_timezone(zone);
    valid_wall(local.naive_local())?;
    Some(local)
}

impl TimeEvidence {
    /// A binary parser has already split EXIF into components. An explicit
    /// offset is useful evidence even though legacy exports use wall time.
    pub fn exif(wall: NaiveDateTime, offset: Option<FixedOffset>) -> Self {
        Self {
            source: TimeSource::ExifDateTime,
            raw: None,
            wall: Some(wall),
            offset,
            precision: Precision::Unknown,
        }
    }

    pub fn exif_text(value: &str) -> Option<Self> {
        let wall = NaiveDateTime::parse_from_str(value.trim(), "%Y:%m:%d %H:%M:%S").ok()?;
        Some(Self {
            raw: Some(value.to_owned()),
            precision: Precision::Seconds,
            ..Self::exif(wall, None)
        })
    }

    pub fn quicktime_text(value: &str) -> Option<Self> {
        let dt = DateTime::parse_from_rfc3339(value)
            .or_else(|_| DateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S%.f%z"))
            .ok()?;
        let digits = value.split_once('.').map_or(0, |(_, fraction)| {
            fraction.bytes().take_while(u8::is_ascii_digit).count()
        });
        Some(Self {
            source: TimeSource::QuickTime,
            raw: Some(value.to_owned()),
            wall: Some(checked_wall(dt)?),
            offset: Some(*dt.offset()),
            precision: match digits {
                0 => Precision::Seconds,
                n => Precision::Fractional(u8::try_from(n).ok()?),
            },
        })
    }

    /// `mvhd` uses unsigned seconds since 1904. A v0 all-ones field used to
    /// be read as a 2040 date by the CLI, while the workspace treats it as absent.
    pub fn movie_header(policy: Policy, version: u8, created: u64) -> Option<Self> {
        match version {
            0 if created < u64::from(u32::MAX)
                || (policy == Policy::Cli017 && created == u64::from(u32::MAX)) => {}
            1 if created != u64::MAX => {}
            _ => return None,
        }
        if created == 0 {
            return None;
        }
        let unix = i64::try_from(created).ok()?.checked_sub(QUICKTIME_EPOCH)?;
        if policy != Policy::Cli017 && unix > LAST_SECOND {
            return None;
        }
        let dt = DateTime::from_timestamp(unix, 0)?;
        Some(Self {
            source: TimeSource::QuickTime,
            raw: Some(created.to_string()),
            wall: Some(dt.naive_utc()),
            offset: FixedOffset::east_opt(0),
            precision: Precision::Seconds,
        })
    }

    pub fn video_track(wall: NaiveDateTime, offset: Option<FixedOffset>) -> Option<Self> {
        let value = Self {
            source: TimeSource::VideoTrack,
            ..Self::exif(wall, offset)
        };
        let instant = match offset {
            Some(_) => value.instant()?,
            None => wall.and_utc(),
        };
        (instant.timestamp() != -QUICKTIME_EPOCH).then_some(value)
    }

    /// Convert without DateTime::from(SystemTime), which can panic for dates
    /// outside chrono's range. Use Euclidean division before the Unix epoch.
    pub fn filesystem(stamp: SystemTime, source: TimeSource) -> Option<Self> {
        if !matches!(source, TimeSource::FileModified | TimeSource::FileCreated) {
            return None;
        }
        let nanos = match stamp.duration_since(UNIX_EPOCH) {
            Ok(delta) => delta.as_nanos() as i128,
            Err(error) => -(error.duration().as_nanos() as i128),
        };
        let seconds = i64::try_from(nanos.div_euclid(1_000_000_000)).ok()?;
        let fraction = nanos.rem_euclid(1_000_000_000) as u32;
        let dt = DateTime::from_timestamp(seconds, fraction)?;
        Some(Self {
            source,
            raw: None,
            wall: Some(dt.naive_utc()),
            offset: FixedOffset::east_opt(0),
            precision: Precision::Unknown,
        })
    }

    /// Only the CLI and catalog may use creation time if modification time
    /// is unavailable. An invalid mtime is never silently replaced.
    pub fn fallback(policy: Policy, metadata: &std::fs::Metadata) -> std::io::Result<Self> {
        let (stamp, source) = match metadata.modified() {
            Ok(t) => (t, TimeSource::FileModified),
            Err(error) if policy == Policy::Workspace023 => return Err(error),
            Err(_) => (metadata.created()?, TimeSource::FileCreated),
        };
        Ok(Self::filesystem(stamp, source).unwrap_or_else(Self::unknown))
    }

    /// No invented UTC instant for an unzoned camera or track timestamp.
    pub fn instant(&self) -> Option<DateTime<Utc>> {
        self.wall?
            .and_local_timezone(self.offset?)
            .single()
            .map(|dt| dt.to_utc())
    }

    fn legacy_in<Tz: TimeZone>(&self, zone: &Tz) -> Option<DateTime<Tz>> {
        let wall = self.wall?;
        match self.source {
            TimeSource::Unknown => None,
            TimeSource::ExifDateTime => zone.from_local_datetime(&valid_wall(wall)?).earliest(),
            TimeSource::VideoTrack if self.offset.is_none() => convert(wall.and_utc(), zone),
            _ => convert(self.instant()?, zone),
        }
    }

    /// CLI and workspace exports need an actual local instant for naming.
    pub fn legacy_local(&self) -> Option<DateTime<Local>> {
        self.legacy_in(&Local)
    }

    fn calendar_in<Tz: TimeZone>(&self, policy: Policy, zone: &Tz) -> Option<NaiveDateTime> {
        match (policy, self.source) {
            (_, TimeSource::Unknown) => None,
            // The workspace displays wall-clock EXIF before resolving an
            // instant at export. A DST gap can therefore still be displayed.
            (Policy::Catalog1, _) | (Policy::Workspace023, TimeSource::ExifDateTime) => {
                valid_wall(self.wall?)
            }
            (Policy::Workspace023, TimeSource::QuickTime) => {
                // v0.2.3 stored only whole Unix seconds in QuickTimeDetails.
                let seconds = DateTime::from_timestamp(self.instant()?.timestamp(), 0)?;
                Some(convert(seconds, zone)?.naive_local())
            }
            _ => Some(self.legacy_in(zone)?.naive_local()),
        }
    }

    /// A calendar date for browsing and grouping, separate from export I/O.
    pub fn calendar(&self, policy: Policy) -> Option<NaiveDateTime> {
        self.calendar_in(policy, &Local)
    }
}

/// A scan can contain repeated tags or a digitized date before the original.
/// Keep the legacy parser-specific tie-breaks explicit.
#[derive(Default)]
pub struct ExifDates {
    original: Option<TimeEvidence>,
    digitized: Option<TimeEvidence>,
}

impl ExifDates {
    pub fn observe(&mut self, policy: Policy, original: bool, value: Option<TimeEvidence>) {
        if policy != Policy::Cli017
            && (self.original.is_some()
                || value
                    .as_ref()
                    .and_then(|v| v.wall)
                    .and_then(valid_wall)
                    .is_none())
        {
            return;
        }
        if original {
            self.original = value;
        } else {
            self.digitized = value;
        }
    }

    pub fn best(self) -> Option<TimeEvidence> {
        self.original.or(self.digitized)
    }
}

pub fn workspace_export_time(value: &str) -> Option<DateTime<Local>> {
    let wall = NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S").ok()?;
    TimeEvidence::exif(wall, None).legacy_local()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_time_does_not_invent_a_date_or_location() {
        let value = TimeEvidence::unknown();
        assert_eq!(value.source, TimeSource::Unknown);
        assert!(value.raw.is_none() && value.wall.is_none() && value.offset.is_none());
        assert_eq!(value.precision, Precision::Unknown);
        assert!(value.instant().is_none());
        assert!(value.calendar(Policy::Catalog1).is_none());
    }

    #[test]
    fn rejects_out_of_range_timestamps_before_timezone_conversion() {
        assert!(convert(DateTime::<Utc>::MAX_UTC, &Local).is_none());
        assert!(convert(DateTime::<Utc>::MIN_UTC, &Local).is_none());
        for year in [0, 1, 9999, 10000] {
            let stamp = Utc.with_ymd_and_hms(year, 6, 1, 12, 0, 0).unwrap();
            assert_eq!(convert(stamp, &Local).is_some(), (1..=9999).contains(&year));
        }
        let east = FixedOffset::east_opt(3600).unwrap();
        let west = FixedOffset::west_opt(3600).unwrap();
        assert!(checked_wall(DateTime::<Utc>::MAX_UTC.with_timezone(&east)).is_none());
        assert!(checked_wall(DateTime::<Utc>::MIN_UTC.with_timezone(&west)).is_none());
        let year_zero = Utc.with_ymd_and_hms(0, 12, 31, 23, 30, 0).unwrap();
        let year_10000 = Utc.with_ymd_and_hms(10000, 1, 1, 0, 30, 0).unwrap();
        assert_eq!(convert(year_zero, &east).unwrap().year(), 1);
        assert_eq!(convert(year_10000, &west).unwrap().year(), 9999);
        assert!(convert(year_zero, &west).is_none());
        assert!(convert(year_10000, &east).is_none());

        let file_time =
            |stamp| TimeEvidence::filesystem(stamp, TimeSource::FileModified)?.legacy_local();
        let invalid = UNIX_EPOCH + std::time::Duration::from_secs(253_433_923_200);
        assert!(file_time(invalid).is_none());
        let before = UNIX_EPOCH - std::time::Duration::from_millis(750);
        assert_eq!(file_time(before).unwrap().timestamp_millis(), -750);
        assert!(workspace_export_time("0000-05-01 10:11:12").is_none());
        assert!(workspace_export_time("Unknown").is_none());
    }

    #[test]
    fn explicit_quicktime_zone_keeps_original_wall_clock_and_fraction() {
        let new_year = TimeEvidence::quicktime_text("2024-01-01T01:00:00+08:00").unwrap();
        assert_eq!(new_year.instant().unwrap().year(), 2023);
        assert_eq!(new_year.calendar(Policy::Catalog1).unwrap().year(), 2024);
        let raw = "2024-02-01T00:00:00.1200+0800";
        let value = TimeEvidence::quicktime_text(raw).unwrap();
        assert_eq!(value.raw.as_deref(), Some(raw));
        assert_eq!(value.precision, Precision::Fractional(4));
        assert_eq!(value.offset, FixedOffset::east_opt(28800));
        assert_eq!(
            value.instant().unwrap().timestamp_millis(),
            1_706_716_800_120
        );
        assert_eq!(
            value.calendar_in(Policy::Catalog1, &Utc).unwrap().month(),
            2
        );
        let workspace = value.calendar_in(Policy::Workspace023, &Utc).unwrap();
        assert_eq!(workspace.month(), 1);
        assert_eq!(workspace.and_utc().timestamp_subsec_nanos(), 0);
        assert_eq!(
            value
                .calendar_in(Policy::Cli017, &Utc)
                .unwrap()
                .and_utc()
                .timestamp_subsec_millis(),
            120
        );
        assert!(TimeEvidence::quicktime_text("2024-02-01T00:00:00").is_none());
        assert!(TimeEvidence::quicktime_text("2024-02-01T00:00:00Z").is_some());
    }

    #[test]
    fn absent_or_invalid_movie_stamps_and_the_legacy_v0_sentinel() {
        let all_bits = u64::from(u32::MAX);
        let header = TimeEvidence::movie_header;
        for policy in [Policy::Cli017, Policy::Workspace023, Policy::Catalog1] {
            assert!(header(policy, 0, 0).is_none());
            assert!(header(policy, 1, u64::MAX).is_none());
            assert!(header(policy, 2, 12).is_none());
            assert!(header(policy, 0, all_bits + 1).is_none());
            assert_eq!(
                header(policy, 0, all_bits).is_some(),
                policy == Policy::Cli017
            );
            let valid = header(policy, 1, all_bits).unwrap();
            assert_eq!(valid.wall.unwrap().year(), 2040);
        }
        let epoch = Utc
            .with_ymd_and_hms(1904, 1, 1, 0, 0, 0)
            .unwrap()
            .naive_utc();
        assert!(TimeEvidence::video_track(epoch, None).is_none());
        let beyond = (LAST_SECOND + QUICKTIME_EPOCH + 1) as u64;
        assert!(header(Policy::Workspace023, 1, beyond).is_none());
    }

    #[test]
    fn exif_tags_and_unzoned_tracks_preserve_versioned_choices() {
        let first = TimeEvidence::exif_text("2024:03:06 12:34:56").unwrap();
        assert!(first.instant().is_none());
        let second = TimeEvidence::exif_text("2023:01:01 01:01:01").unwrap();
        for policy in [Policy::Cli017, Policy::Workspace023] {
            let mut dates = ExifDates::default();
            dates.observe(policy, false, Some(second.clone()));
            dates.observe(policy, true, Some(first.clone()));
            dates.observe(policy, true, Some(second.clone()));
            let chosen = dates.best().unwrap();
            let expected = if policy == Policy::Cli017 {
                &second
            } else {
                &first
            };
            assert_eq!(&chosen, expected);
        }
        let west = FixedOffset::west_opt(28800).unwrap();
        let track = TimeEvidence::video_track(second.wall.unwrap(), None).unwrap();
        assert!(track.instant().is_none());
        assert_eq!(track.calendar_in(Policy::Catalog1, &west), second.wall);
        assert_eq!(
            track
                .calendar_in(Policy::Workspace023, &west)
                .unwrap()
                .year(),
            2022
        );
        let exif = TimeEvidence::exif(first.wall.unwrap(), Some(west));
        assert_eq!(exif.calendar_in(Policy::Cli017, &Utc), first.wall);
        assert_ne!(exif.instant().unwrap().naive_utc(), first.wall.unwrap());
    }
}
