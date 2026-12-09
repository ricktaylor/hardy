/*!
This module defines the `CreationTimestamp`, a critical component of a bundle's unique identification.
As per RFC 9171, it combines a timestamp with a sequence number to ensure that each bundle from a
given source node can be uniquely identified, even if created at the same time.
*/

use portable_atomic::{AtomicU64, Ordering};
use time::{Duration, OffsetDateTime};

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
    /// The time the bundle was created: zero, the unknown time (RFC 9171
    /// §4.2.6), if the source node does not have an accurate clock.
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "DtnTime::is_unknown")
    )]
    creation_time: DtnTime,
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
    /// clockless and numbered as [`new_sequential`](Self::new_sequential)
    /// numbers one, even after a backward step from a clocked reading. Such
    /// a pair never equals a clocked one and is unique within the process,
    /// but a restart can re-issue it.
    ///
    /// This function is only available when the `std` feature is enabled.
    #[cfg(feature = "std")]
    pub fn now() -> Self {
        Self::issue_at(OffsetDateTime::now_utc())
    }

    #[cfg(feature = "std")]
    fn issue_at(reading: OffsetDateTime) -> Self {
        let creation_time = DtnTime::saturating_from(reading);
        if creation_time.is_unknown() {
            // A clockless pair cannot come from `LAST_ISSUED`, whose sequence
            // half carries into its time half after 2^20 pairs.
            return Self::new_sequential();
        }
        let candidate = (creation_time.millisecs().min(u64::MAX >> SEQ_BITS) << SEQ_BITS)
            | u64::from(reading.nanosecond() % 1_000_000);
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
            creation_time: DtnTime::new(issued >> SEQ_BITS),
            sequence_number: issued & ((1 << SEQ_BITS) - 1),
        }
    }

    /// Creates a new `CreationTimestamp` without a time value.
    ///
    /// The creation time is unknown, as for a source without an accurate
    /// clock. The sequence number comes from a counter that starts at 1 with
    /// the process, so it is unique within the process only: a restart
    /// issues the same numbers again, where RFC 9171 §4.2.7 recommends that
    /// a node without an accurate clock never reset the counter.
    pub fn new_sequential() -> Self {
        Self {
            creation_time: DtnTime::default(),
            sequence_number: GLOBAL_COUNTER.fetch_add(1, Ordering::Relaxed),
        }
    }

    /// Creates a `CreationTimestamp` from a creation time and a sequence
    /// number. A creation time of zero is an unknown time (RFC 9171 §4.2.6),
    /// so the timestamp is clockless.
    pub fn from_parts(creation_time: Option<DtnTime>, sequence_number: u64) -> Self {
        Self {
            creation_time: creation_time.unwrap_or_default(),
            sequence_number,
        }
    }

    /// Disassembles the `CreationTimestamp` into its creation time, `None`
    /// when it has none, and its sequence number.
    pub fn into_parts(self) -> (Option<DtnTime>, u64) {
        (self.creation_time().copied(), self.sequence_number)
    }

    /// Access the creation_time value of this timestamp.
    pub fn creation_time(&self) -> Option<&DtnTime> {
        self.is_clocked().then_some(&self.creation_time)
    }

    /// Access the sequence number of this timestamp.
    pub fn sequence_number(&self) -> u64 {
        self.sequence_number
    }

    /// Returns `true` if the `CreationTimestamp` was created by a source with an accurate clock.
    ///
    /// A source without one sets the creation time to zero, the unknown time
    /// (RFC 9171 §4.2.6).
    pub fn is_clocked(&self) -> bool {
        !self.creation_time.is_unknown()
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
        let t: OffsetDateTime = (*self.creation_time()?).into();
        Some(t.saturating_add(Duration::nanoseconds(
            self.sequence_number.min(999_999) as i64
        )))
    }
}

impl core::fmt::Display for CreationTimestamp {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if let Some(ct) = self.creation_time() {
            write!(f, "{} seq {}", ct, self.sequence_number)
        } else {
            write!(f, "(No clock) {}", self.sequence_number)
        }
    }
}

impl hardy_cbor::encode::ToCbor for CreationTimestamp {
    type Result = ();

    fn to_cbor(&self, encoder: &mut hardy_cbor::encode::Encoder) -> Self::Result {
        encoder.emit(&(&self.creation_time, &self.sequence_number));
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
                    creation_time,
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
            creation_time: value.try_into()?,
            sequence_number: (value.nanosecond() % 1_000_000) as u64,
        })
    }
}

#[cfg(test)]
mod tests {
    use alloc::string::ToString;

    use hardy_cbor::decode::FromCbor as _;
    use time::macros::datetime;

    use super::*;
    use crate::dtn_time::DTN_EPOCH;

    fn clocked(sequence_number: u64) -> CreationTimestamp {
        CreationTimestamp {
            creation_time: DtnTime::new(820_000_000_000),
            sequence_number,
        }
    }

    #[test]
    fn as_datetime_applies_sub_millisecond_nudge() {
        let base = clocked(0).as_datetime().unwrap();
        let nudged = clocked(500).as_datetime().unwrap();
        assert_eq!(nudged - base, Duration::nanoseconds(500));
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
                delta >= Duration::ZERO && delta < Duration::MILLISECOND,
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
            DTN_EPOCH + Duration::microseconds(999),
        ] {
            assert_eq!(
                CreationTimestamp::issue_at(reading).creation_time(),
                None,
                "{reading}"
            );
        }
        assert!(CreationTimestamp::issue_at(DTN_EPOCH + Duration::milliseconds(1)).is_clocked());
    }

    // Clockless pairs share one counter, so each takes a sequence number
    // after the last.
    #[cfg(feature = "std")]
    #[test]
    fn clockless_readings_take_increasing_sequence_numbers() {
        let reading = datetime!(1970-01-01 00:00:00 UTC);
        let first = CreationTimestamp::issue_at(reading).sequence_number();
        let second = CreationTimestamp::issue_at(reading).sequence_number();
        assert!(second > first, "{first} then {second}");
    }

    #[test]
    fn a_creation_time_of_zero_is_clockless() {
        assert_eq!(
            CreationTimestamp::from_parts(Some(DtnTime::new(0)), 7),
            CreationTimestamp::from_parts(None, 7)
        );
        assert!(CreationTimestamp::from_parts(Some(DtnTime::new(1)), 7).is_clocked());
        let clockless = CreationTimestamp::from_parts(Some(DtnTime::new(0)), 7);
        assert_eq!(clockless.clone().into_parts(), (None, 7));
        assert_eq!(clockless.as_datetime(), None);
        assert_eq!(clockless.to_string(), "(No clock) 7");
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
            CreationTimestamp::try_from(DTN_EPOCH + Duration::milliseconds(1))
                .unwrap()
                .creation_time(),
            Some(&DtnTime::new(1))
        );
    }

    #[cfg(feature = "serde")]
    #[test]
    fn a_clockless_timestamp_is_stored_without_a_creation_time() {
        assert_eq!(
            serde_json::to_string(&CreationTimestamp::from_parts(None, 7)).unwrap(),
            r#"{"sequence_number":7}"#
        );
        assert_eq!(
            serde_json::to_string(&clocked(7)).unwrap(),
            r#"{"creation_time":820000000000,"sequence_number":7}"#
        );
        for stored in [
            r#"{"creation_time":0,"sequence_number":7}"#,
            r#"{"sequence_number":7}"#,
        ] {
            assert_eq!(
                serde_json::from_str::<CreationTimestamp>(stored).unwrap(),
                CreationTimestamp::from_parts(None, 7),
                "{stored}"
            );
        }
    }
}
