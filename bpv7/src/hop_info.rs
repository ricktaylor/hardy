//! The Hop Count extension block (RFC 9171 §4.4.3).

use core::num::NonZeroU8;

use hardy_cbor::{
    decode::{FromCbor, parse_array},
    encode::{Encoder, ToCbor},
};

use crate::{Error, error::require_canonical};
/// The hop limit and hop count of a bundle (RFC 9171 §4.4.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct HopInfo {
    /// The hop limit, `1..=255` by type (RFC 9171 §4.4.3).
    pub limit: NonZeroU8,
    pub count: u64,
}

impl ToCbor for HopInfo {
    type Result = ();

    fn to_cbor(&self, encoder: &mut Encoder) -> Self::Result {
        encoder.emit(&(&u64::from(self.limit.get()), &self.count))
    }
}

impl FromCbor for HopInfo {
    type Error = Error;

    /// RFC 9171 §4.1: a non-shortest head or scalar and any tag are
    /// `NotCanonical`, an indefinite-length array is accepted and reported as
    /// not shortest.
    ///
    /// A `limit` outside `1..=255` is `InvalidHopLimit` (§4.4.3).
    fn from_cbor(data: &[u8]) -> Result<(Self, bool, usize), Self::Error> {
        parse_array(data, |a, shortest, tags| {
            if !shortest || !tags.is_empty() {
                return Err(Error::NotCanonical);
            }
            let raw: u64 = require_canonical(a, "hop limit", Error::NotCanonical)?;
            let limit = u8::try_from(raw)
                .ok()
                .and_then(NonZeroU8::new)
                .ok_or(Error::InvalidHopLimit(raw))?;
            let count = require_canonical(a, "hop count", Error::NotCanonical)?;
            Ok::<_, Error>((HopInfo { limit, count }, a.is_definite()))
        })
        .map(|((v, s), len)| (v, s, len))
    }
}
