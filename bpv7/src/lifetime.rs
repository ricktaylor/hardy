//! The bundle lifetime field of the primary block (RFC 9171 §4.2.1).

use core::time::Duration;

use hardy_cbor::{
    decode::FromCbor,
    encode::{Encoder, ToCbor},
};

use crate::{Error, error::parse_canonical};

/// The bundle lifetime in milliseconds (RFC 9171 §4.2.1).
///
/// `From<Duration>` saturates at `u64::MAX`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Lifetime(u64);

impl From<u64> for Lifetime {
    fn from(millis: u64) -> Self {
        Self(millis)
    }
}

impl From<Lifetime> for u64 {
    fn from(lifetime: Lifetime) -> Self {
        lifetime.0
    }
}

impl From<Lifetime> for Duration {
    fn from(lifetime: Lifetime) -> Self {
        Duration::from_millis(lifetime.0)
    }
}

impl From<Duration> for Lifetime {
    fn from(d: Duration) -> Self {
        Self(u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
    }
}

impl ToCbor for Lifetime {
    type Result = ();

    fn to_cbor(&self, encoder: &mut Encoder) -> Self::Result {
        encoder.emit(&self.0)
    }
}

impl FromCbor for Lifetime {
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
        let (v, s, len) = Lifetime::from_cbor(&body).unwrap();
        assert_eq!(v, Lifetime(0));
        assert!(s);
        assert_eq!(len, 1);
    }

    #[test]
    fn accepts_one_day() {
        let body = hex!("1A 05265C00"); // uint 86_400_000
        let (v, s, len) = Lifetime::from_cbor(&body).unwrap();
        assert_eq!(v, Lifetime(86_400_000));
        assert!(s);
        assert_eq!(len, 5);
    }

    #[test]
    fn rejects_non_shortest_zero() {
        let body = hex!("18 00"); // uint 0, 1-byte argument
        assert!(matches!(
            Lifetime::from_cbor(&body),
            Err(Error::NotCanonical)
        ));
    }

    #[test]
    fn rejects_non_shortest_uint() {
        let body = hex!("1A 000003E8");
        assert!(matches!(
            Lifetime::from_cbor(&body),
            Err(Error::NotCanonical)
        ));
    }

    // RFC 9171 §4.1: no unexpected tags.
    #[test]
    fn rejects_tagged() {
        let body = hex!("C0 00"); // tag(0) on a uint
        assert!(matches!(
            Lifetime::from_cbor(&body),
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
            let encoded = hardy_cbor::encode::emit(&Lifetime(millis)).0;
            let (decoded, s, len) = Lifetime::from_cbor(&encoded).unwrap();
            assert_eq!(decoded, Lifetime(millis));
            assert!(s);
            assert_eq!(len, encoded.len());
        }
    }

    #[test]
    fn duration_saturates() {
        let huge = Duration::from_secs(u64::MAX);
        assert_eq!(Lifetime::from(huge), Lifetime(u64::MAX));
    }
}
