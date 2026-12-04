//! DTN time: milliseconds since 2000-01-01 00:00:00 UTC (RFC 9171 §4.2.6).

use crate::Error;
use core::fmt;
use hardy_cbor::{
    decode::FromCbor,
    encode::{Encoder, ToCbor},
};
const DTN_EPOCH: time::OffsetDateTime = time::macros::datetime!(2000-01-01 00:00:00 UTC);

/// A DTN time: milliseconds since the DTN epoch, 2000-01-01 00:00:00 UTC.
#[derive(Debug, Default, Copy, Clone, Hash, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct DtnTime(u64);

impl DtnTime {
    #[cfg(feature = "std")]
    pub fn now() -> Self {
        Self::saturating_from(time::OffsetDateTime::now_utc())
    }

    #[inline]
    pub fn new(millisecs: u64) -> Self {
        Self(millisecs)
    }

    #[inline]
    pub fn millisecs(&self) -> u64 {
        self.0
    }

    pub fn saturating_from(t: time::OffsetDateTime) -> Self {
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

    /// A bare uint has no indefinite-length form, so any non-shortest encoding
    /// or tag is `NotCanonical`.
    ///
    /// The flag is always `true`.
    fn from_cbor(data: &[u8]) -> Result<(Self, bool, usize), Self::Error> {
        let (millisecs, len) = crate::error::parse_canonical::<u64, _>(data, Error::NotCanonical)?;
        Ok((Self(millisecs), true, len))
    }
}

/// Fails before the DTN epoch or past `u64::MAX` milliseconds.
impl TryFrom<time::OffsetDateTime> for DtnTime {
    type Error = time::error::ConversionRange;

    fn try_from(instant: time::OffsetDateTime) -> Result<Self, Self::Error> {
        let millisecs = (instant - DTN_EPOCH).whole_milliseconds();
        if millisecs < 0 || millisecs > u64::MAX as i128 {
            Err(time::error::ConversionRange)
        } else {
            Ok(Self(millisecs as u64))
        }
    }
}

impl From<DtnTime> for time::OffsetDateTime {
    fn from(dtn_time: DtnTime) -> Self {
        DTN_EPOCH.saturating_add(time::Duration::new(
            (dtn_time.0 / 1000) as i64,
            (dtn_time.0 % 1000 * 1_000_000) as i32,
        ))
    }
}

impl fmt::Display for DtnTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", time::OffsetDateTime::from(*self))
    }
}
