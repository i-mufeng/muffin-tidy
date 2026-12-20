//! Time observations are independent of the parser and the machine's time zone.

use crate::TimeSource;
use chrono::{FixedOffset, NaiveDateTime};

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_time_does_not_invent_a_date_or_location() {
        let value = TimeEvidence::unknown();
        assert_eq!(value.source, TimeSource::Unknown);
        assert!(value.raw.is_none() && value.wall.is_none() && value.offset.is_none());
        assert_eq!(value.precision, Precision::Unknown);
    }
}
