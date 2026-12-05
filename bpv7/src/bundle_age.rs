//! The Bundle Age extension block (RFC 9171 §4.4.2).

use core::time::Duration;

use hardy_cbor::{
    decode::FromCbor,
    encode::{Encoder, ToCbor},
};

use crate::{Error, error::parse_canonical};

/// The bundle age in milliseconds (RFC 9171 §4.4.2).
///
/// `From<Duration>` saturates at `u64::MAX`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct BundleAge(u64);

impl From<u64> for BundleAge {
    fn from(millis: u64) -> Self {
        Self(millis)
    }
}

impl From<BundleAge> for u64 {
    fn from(age: BundleAge) -> Self {
        age.0
    }
}

impl From<BundleAge> for Duration {
    fn from(age: BundleAge) -> Self {
        Duration::from_millis(age.0)
    }
}

impl From<Duration> for BundleAge {
    fn from(d: Duration) -> Self {
        Self(u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
    }
}

impl ToCbor for BundleAge {
    type Result = ();

    fn to_cbor(&self, encoder: &mut Encoder) -> Self::Result {
        encoder.emit(&self.0)
    }
}

impl FromCbor for BundleAge {
    type Error = Error;

    /// A bare uint has no indefinite-length form, so RFC 9171 §4.1's carve-out
    /// does not apply and any non-shortest encoding or tag is `NotCanonical`.
    ///
    /// The flag is always `true`.
    fn from_cbor(data: &[u8]) -> Result<(Self, bool, usize), Self::Error> {
        let (v, len) = parse_canonical::<u64, _>(data, Error::NotCanonical)?;
        Ok((Self(v), true, len))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hex_literal::hex;

    #[test]
    fn accepts_zero() {
        let body = hex!("00");
        let (v, s, len) = BundleAge::from_cbor(&body).unwrap();
        assert_eq!(v, BundleAge(0));
        assert!(s);
        assert_eq!(len, 1);
    }

    #[test]
    fn accepts_typical_value() {
        let body = hex!("1A 000F4240"); // uint 1_000_000
        let (v, s, len) = BundleAge::from_cbor(&body).unwrap();
        assert_eq!(v, BundleAge(1_000_000));
        assert!(s);
        assert_eq!(len, 5);
    }

    #[test]
    fn rejects_non_shortest_zero() {
        let body = hex!("18 00"); // uint 0, 1-byte argument
        assert!(matches!(
            BundleAge::from_cbor(&body),
            Err(Error::NotCanonical)
        ));
    }

    #[test]
    fn rejects_non_shortest_uint() {
        let body = hex!("1A 000003E8");
        assert!(matches!(
            BundleAge::from_cbor(&body),
            Err(Error::NotCanonical)
        ));
    }

    // RFC 9171 §4.1: no unexpected tags.
    #[test]
    fn rejects_tagged() {
        let body = hex!("C0 00"); // tag(0) on a uint
        assert!(matches!(
            BundleAge::from_cbor(&body),
            Err(Error::NotCanonical)
        ));
    }

    #[test]
    fn round_trip() {
        for &millis in &[
            0u64,
            1,
            23,
            24,
            255,
            256,
            65535,
            65536,
            u32::MAX as u64,
            u64::MAX,
        ] {
            let encoded = hardy_cbor::encode::emit(&BundleAge(millis)).0;
            let (decoded, s, len) = BundleAge::from_cbor(&encoded).unwrap();
            assert_eq!(decoded, BundleAge(millis));
            assert!(s);
            assert_eq!(len, encoded.len());
        }
    }

    #[test]
    fn duration_round_trip_saturates() {
        let huge = Duration::from_secs(u64::MAX);
        assert_eq!(BundleAge::from(huge), BundleAge(u64::MAX));
    }
}
