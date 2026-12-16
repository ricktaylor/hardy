/*!
This module provides a representation of DTN time, which is defined as the
number of milliseconds since the DTN epoch (2000-01-01 00:00:00 UTC).
*/

use core::fmt;

use hardy_cbor::{
    decode::FromCbor,
    encode::{Encoder, ToCbor},
};
use time::{Duration, OffsetDateTime, error::ConversionRange};

use crate::Error;

pub(crate) const DTN_EPOCH: OffsetDateTime = time::macros::datetime!(2000-01-01 00:00:00 UTC);

/// Represents a DTN timestamp.
///
/// DTN time is the number of milliseconds since the DTN epoch (2000-01-01 00:00:00 UTC).
#[derive(Debug, Default, Copy, Clone, Hash, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct DtnTime(u64);

impl DtnTime {
    /// Creates a new `DtnTime` instance representing the current time.
    #[cfg(feature = "std")]
    pub fn now() -> Self {
        Self::saturating_from(OffsetDateTime::now_utc())
    }

    /// Creates a new `DtnTime` instance from the given number of milliseconds since the DTN epoch.
    #[inline]
    pub fn new(millisecs: u64) -> Self {
        Self(millisecs)
    }

    /// Returns the number of milliseconds since the DTN epoch.
    #[inline]
    pub fn millisecs(&self) -> u64 {
        self.0
    }

    /// Returns `true` for the DTN time zero, which RFC 9171 §4.2.6 makes the
    /// unknown time.
    #[inline]
    pub fn is_unknown(&self) -> bool {
        self.0 == 0
    }

    pub fn saturating_from(t: OffsetDateTime) -> Self {
        let millisecs = (t - DTN_EPOCH).whole_milliseconds();
        let millisecs = if millisecs < 0 {
            0
        } else if millisecs > u64::MAX as i128 {
            u64::MAX
        } else {
            millisecs as u64
        };
        Self(millisecs)
    }
}

impl ToCbor for DtnTime {
    type Result = ();

    fn to_cbor(&self, encoder: &mut Encoder) -> Self::Result {
        encoder.emit(&self.0)
    }
}

impl FromCbor for DtnTime {
    type Error = Error;

    /// Strict-canonical decode per RFC 9171 §4.1: DTN time is a bare unsigned
    /// integer (milliseconds since the DTN epoch). Bare uints have no
    /// indefinite-length form, so the §4.1 carveout does not apply — any
    /// non-shortest encoding is rejected with `NotCanonical`, as are unexpected
    /// tags. Returns `shortest = true` on success.
    fn from_cbor(data: &[u8]) -> Result<(Self, bool, usize), Self::Error> {
        let (millisecs, len) = crate::error::parse_canonical::<u64, _>(data, Error::NotCanonical)?;
        Ok((Self(millisecs), true, len))
    }
}

/// Converts an `OffsetDateTime` to a `DtnTime`.
///
/// This conversion can fail if the given `OffsetDateTime` is before the DTN epoch
/// or if the number of milliseconds is too large to fit in a `u64`.
impl TryFrom<OffsetDateTime> for DtnTime {
    type Error = ConversionRange;

    fn try_from(instant: OffsetDateTime) -> Result<Self, Self::Error> {
        let since_epoch = core::time::Duration::try_from(instant - DTN_EPOCH)?;
        u64::try_from(since_epoch.as_millis())
            .map(Self)
            .map_err(|_| ConversionRange)
    }
}

/// Converts a `DtnTime` to an `OffsetDateTime`.
impl From<DtnTime> for OffsetDateTime {
    fn from(dtn_time: DtnTime) -> Self {
        DTN_EPOCH.saturating_add(Duration::new(
            (dtn_time.0 / 1000) as i64,
            (dtn_time.0 % 1000 * 1_000_000) as i32,
        ))
    }
}

impl fmt::Display for DtnTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", OffsetDateTime::from(*self))
    }
}
