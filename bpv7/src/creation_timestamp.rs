/*!
This module defines the `CreationTimestamp`, a critical component of a bundle's unique identification.
As per RFC 9171, it combines a timestamp with a sequence number to ensure that each bundle from a
given source node can be uniquely identified, even if created at the same time.
*/

use portable_atomic::{AtomicU64, Ordering};
#[cfg(feature = "serde")]
use serde::{Deserialize as _, Deserializer};
use time::OffsetDateTime;

use super::*;
use crate::{
    dtn_time::DtnTime,
    error::{CaptureFieldErr, require_canonical},
};

static GLOBAL_COUNTER: AtomicU64 = AtomicU64::new(1);

// The last `(time, sequence)` pair issued by [`CreationTimestamp::now`],
// packed as `dtn_millisecs << SEQ_BITS | sequence` in one atomic so issuance
// is lock-free and strictly monotonic per process: bundles created in the
// same millisecond take ascending sequence numbers, and a wall clock that
// steps backwards never re-issues an earlier pair.
#[cfg(feature = "std")]
static LAST_ISSUED: AtomicU64 = AtomicU64::new(0);

// 2^20 sequence numbers per millisecond leaves 44 bits of DTN milliseconds —
// good until the year 2557 (a clock reading past that clamps rather than
// wraps). A fresh millisecond's first sequence number is seeded from the
// sub-millisecond nanoseconds (< 2^20), leaving at least ~48K in-millisecond
// pairs; issuing more rolls the excess into the next millisecond's pairs,
// which stays unique and self-corrects as the clock catches up.
#[cfg(feature = "std")]
const SEQ_BITS: u32 = 20;

/// Represents the BPv7 Creation Timestamp, a tuple of creation time and a sequence number.
///
/// As defined in RFC 9171, the creation timestamp is a tuple `[time, sequence]`.
/// The `time` is a DTN Time, which is the number of non-leap milliseconds since the
/// DTN epoch (2000-01-01 00:00:00 UTC). If a node does not have an accurate clock,
/// this value is set to 0.
/// The `sequence` number is a sequence number that is larger than the sequence number
/// of any previously transmitted bundle from the same node.
#[derive(Default, Debug, Clone, Hash, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct CreationTimestamp {
    /// The time the bundle was created. `None` if the source node does not have an accurate clock.
    #[cfg_attr(
        feature = "serde",
        serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_creation_time"
        )
    )]
    creation_time: Option<DtnTime>,
    /// A sequence number that is unique for the source node.
    sequence_number: u64,
}

impl CreationTimestamp {
    /// Creates a new `CreationTimestamp` based on the current system time.
    ///
    /// With a well-behaved system clock the creation time is truly the
    /// current UTC time (as DTN milliseconds), and every call returns a
    /// `(time, sequence)` pair strictly greater than any pair this process
    /// has issued before, so a caller never needs to check the result for a
    /// collision with its own earlier bundles. When the two conflict,
    /// monotonicity wins over the clock: after a backward clock step (or a
    /// burst past the sequence range) pairs keep climbing from the last
    /// issued value while the wall clock catches up. A transient *forward*
    /// clock spike consequently pins issuance high until the clock catches
    /// up or the process restarts — deliberate, since stepping back down
    /// could re-issue a pair minted during the spike.
    ///
    /// Uniqueness across process restarts rests on the wall clock moving
    /// forward (RFC 9171 §4.2.7); each fresh millisecond's sequence numbers
    /// start from the sub-millisecond nanoseconds, so even a restart across
    /// a backward clock step is overwhelmingly unlikely to re-issue a
    /// pre-restart pair.
    ///
    /// A clock that reads within the first millisecond of the DTN epoch, or
    /// before it, gives no creation time (RFC 9171 §4.2.6: "The DTN time
    /// value zero indicates that the time is unknown"): the timestamp is
    /// clockless, as [`new_sequential`](Self::new_sequential) issues it.
    ///
    /// This function is only available when the `std` feature is enabled.
    #[cfg(feature = "std")]
    pub fn now() -> Self {
        Self::issue_at(OffsetDateTime::now_utc())
    }

    #[cfg(feature = "std")]
    fn issue_at(now: OffsetDateTime) -> Self {
        let millisecs = DtnTime::saturating_from(now).millisecs();
        if millisecs == 0 {
            // Every clockless pair takes its sequence number from
            // `GLOBAL_COUNTER`, so no two of them repeat.
            return Self::new_sequential();
        }
        let candidate = (millisecs.min(u64::MAX >> SEQ_BITS) << SEQ_BITS)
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

    /// Creates a new `CreationTimestamp` without a time value.
    ///
    /// The creation time is set to `None`, indicating the absence of an accurate clock.
    /// The sequence number is generated from a globally unique atomic counter.
    pub fn new_sequential() -> Self {
        Self {
            creation_time: None,
            sequence_number: GLOBAL_COUNTER.fetch_add(1, Ordering::Relaxed),
        }
    }

    /// Creates a `CreationTimestamp` from a creation time and a sequence
    /// number. A creation time of zero is an unknown time (RFC 9171 §4.2.6),
    /// so the timestamp is clockless.
    pub fn from_parts(creation_time: Option<DtnTime>, sequence_number: u64) -> Self {
        Self {
            creation_time: creation_time.and_then(known_time),
            sequence_number,
        }
    }

    /// Disassembles the `CreationTimestamp` into its parts, the time value
    /// and the sequence number.
    pub fn into_parts(self) -> (Option<DtnTime>, u64) {
        let Self {
            creation_time,
            sequence_number,
        } = self;
        (creation_time, sequence_number)
    }

    /// Access the creation_time value of this timestamp.
    pub fn creation_time(&self) -> Option<&DtnTime> {
        self.creation_time.as_ref()
    }

    /// Access the sequence number of this timestamp.
    pub fn sequence_number(&self) -> u64 {
        self.sequence_number
    }

    /// Returns `true` if the `CreationTimestamp` was created by a source with an accurate clock.
    ///
    /// This is determined by the presence of a `creation_time` value.
    pub fn is_clocked(&self) -> bool {
        self.creation_time.is_some()
    }

    /// Converts the `CreationTimestamp` to a `time::OffsetDateTime`, if possible.
    ///
    /// Returns `Some(OffsetDateTime)` if the `creation_time` is present, nudged
    /// forward by the sequence number for sub-millisecond ordering. Returns
    /// `None` if the `creation_time` is not set.
    ///
    /// The sequence number is an unrestricted `u64` on the wire and need not
    /// be nanoseconds, so the nudge is clamped below the millisecond
    /// resolution of [`DtnTime`]: a sender-chosen sequence number cannot
    /// shift the result outside the creation millisecond.
    #[cfg_attr(
        feature = "std",
        doc = "",
        doc = "[`Self::now`] issues the sequence number as a per-millisecond counter."
    )]
    pub fn as_datetime(&self) -> Option<OffsetDateTime> {
        let t: OffsetDateTime = self.creation_time?.into();
        Some(t.saturating_add(time::Duration::nanoseconds(
            self.sequence_number.min(999_999) as i64,
        )))
    }
}

// RFC 9171 §4.2.6: "The DTN time value zero indicates that the time is
// unknown." A creation time of zero is no creation time.
fn known_time(creation_time: DtnTime) -> Option<DtnTime> {
    (creation_time.millisecs() != 0).then_some(creation_time)
}

#[cfg(feature = "serde")]
fn deserialize_creation_time<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<DtnTime>, D::Error> {
    Ok(Option::deserialize(deserializer)?.and_then(known_time))
}

impl core::fmt::Display for CreationTimestamp {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if let Some(ct) = self.creation_time {
            write!(f, "{} seq {}", ct, self.sequence_number)
        } else {
            write!(f, "(No clock) {}", self.sequence_number)
        }
    }
}

impl hardy_cbor::encode::ToCbor for CreationTimestamp {
    type Result = ();

    fn to_cbor(&self, encoder: &mut hardy_cbor::encode::Encoder) -> Self::Result {
        encoder.emit(&(
            &self.creation_time.unwrap_or_default(),
            &self.sequence_number,
        ));
    }
}

impl hardy_cbor::decode::FromCbor for CreationTimestamp {
    type Error = Error;

    /// Strict-canonical decode per RFC 9171 §4.1: non-shortest array
    /// head, non-shortest sub-field encoding, and unexpected tags are
    /// rejected with `NotCanonical` (a tag on a sub-field is refused
    /// from its first byte, without reading the run). Indefinite-length
    /// array encoding is accepted (§4.1 carveout) and reflected in the
    /// returned `shortest` flag as `false`.
    fn from_cbor(data: &[u8]) -> Result<(Self, bool, usize), Self::Error> {
        hardy_cbor::decode::parse_array(data, |a, shortest, tags| {
            if !shortest || !tags.is_empty() {
                return Err(Error::NotCanonical);
            }
            // `DtnTime` self-enforces canonical form, so delegate to it
            // rather than re-checking via `require_canonical`.
            let creation_time: DtnTime =
                a.parse().map_field_err::<Error>("bundle creation time")?;
            let sequence_number = require_canonical(a, "sequence number", Error::NotCanonical)?;
            Ok((
                CreationTimestamp {
                    creation_time: known_time(creation_time),
                    sequence_number,
                },
                a.is_definite(),
            ))
        })
        .map(|((v, s), len)| (v, s, len))
    }
}

/// Fails for a time before the DTN epoch. A time within the epoch's first
/// millisecond is an unknown time (RFC 9171 §4.2.6), so the timestamp is
/// clockless.
impl TryFrom<OffsetDateTime> for CreationTimestamp {
    type Error = <DtnTime as TryFrom<OffsetDateTime>>::Error;

    fn try_from(value: OffsetDateTime) -> Result<Self, Self::Error> {
        Ok(Self {
            creation_time: known_time(value.try_into()?),
            sequence_number: (value.nanosecond() % 1_000_000) as u64,
        })
    }
}

#[cfg(test)]
mod tests {
    use hardy_cbor::decode::FromCbor as _;
    use time::macros::datetime;

    use super::*;

    const DTN_EPOCH: OffsetDateTime = datetime!(2000-01-01 00:00:00 UTC);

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
        assert_eq!(nudged - base, time::Duration::nanoseconds(500));
    }

    // Wire sequence numbers are unrestricted u64: values at or above 2^63
    // must not wrap to a negative nanosecond offset, and large positive
    // values must not shift the time by centuries. Both clamp to less than
    // one millisecond.
    #[test]
    fn as_datetime_clamps_wire_range_sequence_numbers() {
        let base = clocked(0).as_datetime().unwrap();
        for seq in [1_000_000, i64::MAX as u64, 1 << 63, u64::MAX] {
            let nudged = clocked(seq).as_datetime().unwrap();
            let delta = nudged - base;
            assert!(
                delta >= time::Duration::ZERO && delta < time::Duration::MILLISECOND,
                "sequence {seq} produced out-of-millisecond delta {delta}"
            );
        }
    }

    // RFC 9171 §4.2.6: a DTN time of zero is an unknown time. A later clock
    // reading is clocked whatever pairs this process issued before.
    #[cfg(feature = "std")]
    #[test]
    fn a_clock_at_or_before_the_epoch_issues_a_clockless_timestamp() {
        for reading in [
            datetime!(1970-01-01 00:00:00 UTC),
            DTN_EPOCH,
            DTN_EPOCH + time::Duration::microseconds(999),
        ] {
            assert_eq!(
                CreationTimestamp::issue_at(reading).creation_time(),
                None,
                "{reading}"
            );
        }
        assert!(
            CreationTimestamp::issue_at(DTN_EPOCH + time::Duration::milliseconds(1)).is_clocked()
        );
    }

    #[test]
    fn a_creation_time_of_zero_is_clockless() {
        assert_eq!(
            CreationTimestamp::from_parts(Some(DtnTime::new(0)), 7),
            CreationTimestamp::from_parts(None, 7)
        );
        assert!(CreationTimestamp::from_parts(Some(DtnTime::new(1)), 7).is_clocked());
        assert_eq!(
            CreationTimestamp::from_cbor(&[0x82, 0x00, 0x07]).unwrap().0,
            CreationTimestamp::from_parts(None, 7)
        );
        assert_eq!(
            CreationTimestamp::try_from(DTN_EPOCH)
                .unwrap()
                .creation_time(),
            None
        );
        assert_eq!(
            CreationTimestamp::try_from(DTN_EPOCH + time::Duration::milliseconds(1))
                .unwrap()
                .creation_time(),
            Some(&DtnTime::new(1))
        );
    }

    #[cfg(feature = "serde")]
    #[test]
    fn a_stored_creation_time_of_zero_is_clockless() {
        let stored: CreationTimestamp =
            serde_json::from_str(r#"{"creation_time":0,"sequence_number":7}"#).unwrap();
        assert_eq!(stored, CreationTimestamp::from_parts(None, 7));
    }
}
