//! The creation timestamp that, with the source EID, identifies a bundle
//! (RFC 9171 §4.2.7).

use core::fmt::{self, Display, Formatter};

use hardy_cbor::{
    decode::{FromCbor, parse_array},
    encode::{Encoder, ToCbor},
};
use portable_atomic::{AtomicU64, Ordering};
use time::{Duration, OffsetDateTime};

use crate::{
    Error,
    dtn_time::DtnTime,
    error::{CaptureFieldErr as _, require_canonical},
};

static GLOBAL_COUNTER: AtomicU64 = AtomicU64::new(1);

/// The last pair [`CreationTimestamp::now`] issued, packed
/// `millis << SEQ_BITS | sequence`, so issuance is lock-free and monotonic.
#[cfg(feature = "std")]
static LAST_ISSUED: AtomicU64 = AtomicU64::new(0);

/// 2^20 sequences per millisecond leaves 44 bits of milliseconds, good until
/// 2557; a surplus rolls into the next millisecond's pairs.
#[cfg(feature = "std")]
const SEQ_BITS: u32 = 20;

/// The creation timestamp (RFC 9171 §4.2.7): the DTN time, `None` without an
/// accurate clock, and a per-source sequence number.
#[derive(Default, Debug, Clone, Hash, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct CreationTimestamp {
    /// The creation time; `None` if the source has no accurate clock.
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    creation_time: Option<DtnTime>,
    /// A sequence number that is unique for the source node.
    sequence_number: u64,
}

impl CreationTimestamp {
    /// Creates a timestamp from the system clock, with every pair strictly
    /// greater than any this process issued: after a backward clock step the
    /// pairs keep climbing from the last issued value until the clock catches
    /// up. Across restarts uniqueness rests on the clock moving forward (RFC
    /// 9171 §4.2.7). Requires the `std` feature.
    #[cfg(feature = "std")]
    pub fn now() -> Self {
        let now = OffsetDateTime::now_utc();
        let candidate = (DtnTime::saturating_from(now)
            .millisecs()
            .min(u64::MAX >> SEQ_BITS)
            << SEQ_BITS)
            | u64::from(now.nanosecond() % 1_000_000);
        let mut last = LAST_ISSUED.load(Ordering::Relaxed);
        let issued = loop {
            let next = last.saturating_add(1).max(candidate);
            match LAST_ISSUED.compare_exchange_weak(
                last,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break next,
                Err(actual) => last = actual,
            }
        };
        Self {
            creation_time: Some(DtnTime::new(issued >> SEQ_BITS)),
            sequence_number: issued & ((1 << SEQ_BITS) - 1),
        }
    }

    /// The sequence number comes from a global counter; for builds without the
    /// `std` feature.
    pub fn new_sequential() -> Self {
        Self {
            creation_time: None,
            sequence_number: GLOBAL_COUNTER.fetch_add(1, Ordering::Relaxed),
        }
    }

    pub fn from_parts(creation_time: Option<DtnTime>, sequence_number: u64) -> Self {
        Self {
            creation_time,
            sequence_number,
        }
    }

    pub fn into_parts(self) -> (Option<DtnTime>, u64) {
        let Self {
            creation_time,
            sequence_number,
        } = self;
        (creation_time, sequence_number)
    }

    pub fn creation_time(&self) -> Option<&DtnTime> {
        self.creation_time.as_ref()
    }

    pub fn sequence_number(&self) -> u64 {
        self.sequence_number
    }

    /// Returns `true` if the source had an accurate clock, so a time is
    /// present.
    pub fn is_clocked(&self) -> bool {
        self.creation_time.is_some()
    }

    /// The creation time as an [`OffsetDateTime`], nudged forward by the
    /// sequence number for ordering but clamped within the creation
    /// millisecond, as a wire sequence number is any `u64`; `None` without a
    /// time.
    pub fn as_datetime(&self) -> Option<OffsetDateTime> {
        let t: OffsetDateTime = self.creation_time?.into();
        Some(t.saturating_add(Duration::nanoseconds(
            self.sequence_number.min(999_999) as i64
        )))
    }
}

impl Display for CreationTimestamp {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        if let Some(ct) = self.creation_time {
            write!(f, "{} seq {}", ct, self.sequence_number)
        } else {
            write!(f, "(No clock) {}", self.sequence_number)
        }
    }
}

impl ToCbor for CreationTimestamp {
    type Result = ();

    fn to_cbor(&self, encoder: &mut Encoder) -> Self::Result {
        encoder.emit(&(
            &self.creation_time.unwrap_or_default(),
            &self.sequence_number,
        ));
    }
}

impl FromCbor for CreationTimestamp {
    type Error = Error;

    /// RFC 9171 §4.1: non-shortest or tagged content is `NotCanonical`; an
    /// indefinite-length array is accepted and reported as not shortest.
    fn from_cbor(data: &[u8]) -> Result<(Self, bool, usize), Self::Error> {
        parse_array(data, |a, shortest, tags| {
            if !shortest || !tags.is_empty() {
                return Err(Error::NotCanonical);
            }
            // `DtnTime` enforces canonical form itself.
            let creation_time: DtnTime =
                a.parse().map_field_err::<Error>("bundle creation time")?;
            let sequence_number = require_canonical(a, "sequence number", Error::NotCanonical)?;
            Ok((
                CreationTimestamp {
                    // A zero DTN time signals the source had no usable clock.
                    creation_time: if creation_time.millisecs() == 0 {
                        None
                    } else {
                        Some(creation_time)
                    },
                    sequence_number,
                },
                a.is_definite(),
            ))
        })
        .map(|((v, s), len)| (v, s, len))
    }
}

impl TryFrom<OffsetDateTime> for CreationTimestamp {
    type Error = <DtnTime as TryFrom<OffsetDateTime>>::Error;

    fn try_from(value: OffsetDateTime) -> Result<Self, Self::Error> {
        Ok(Self {
            creation_time: Some(value.try_into()?),
            sequence_number: (value.nanosecond() % 1_000_000) as u64,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clocked(sequence_number: u64) -> CreationTimestamp {
        CreationTimestamp {
            creation_time: Some(DtnTime::new(820_000_000_000)),
            sequence_number,
        }
    }

    #[test]
    fn as_datetime_applies_sub_millisecond_nudge() {
        let base = clocked(0).as_datetime().unwrap();
        let nudged = clocked(500).as_datetime().unwrap();
        assert_eq!(nudged - base, Duration::nanoseconds(500));
    }

    // A wire sequence number is any `u64`: neither a value past 2^63 nor a
    // large one may move the time out of the millisecond.
    #[test]
    fn as_datetime_clamps_wire_range_sequence_numbers() {
        let base = clocked(0).as_datetime().unwrap();
        for seq in [1_000_000, i64::MAX as u64, 1 << 63, u64::MAX] {
            let nudged = clocked(seq).as_datetime().unwrap();
            let delta = nudged - base;
            assert!(
                delta >= Duration::ZERO && delta < Duration::MILLISECOND,
                "sequence {seq} produced out-of-millisecond delta {delta}"
            );
        }
    }
}
