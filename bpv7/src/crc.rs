/*!
This module provides functionality for handling Cyclic Redundancy Checks (CRCs)
for bundles, as specified in RFC 9171. It supports different CRC types and
provides functions for parsing and validating CRCs from incoming bundles, as
well as appending CRCs to outgoing bundles.

CRC-32C runs over every byte of every block that carries one. With the `std`
feature on x86-64 and aarch64, it uses the `crc32c` crate, which detects the
CPU's CRC instructions at runtime and falls back to software without them.
SSE4.2 on x86-64 is measured; the ARMv8 CRC extension on aarch64 is supported
but not measured. Every other build uses the crc crate's slice-by-16 table.
*/

use alloc::vec::Vec;

// The crc crate's `Digest` is aliased because this module defines its own.
use crc::{CRC_16_IBM_SDLC, Crc, Digest as CrcDigest};
use hardy_cbor::{
    decode::FromCbor,
    encode::{Encoder, ToCbor},
};
use thiserror::Error;

#[cfg(all(feature = "std", any(target_arch = "x86_64", target_arch = "aarch64")))]
use self::hw::Crc32c;
#[cfg(not(all(feature = "std", any(target_arch = "x86_64", target_arch = "aarch64"))))]
use self::table::Crc32c;

static X25: Crc<u16> = Crc::<u16>::new(&CRC_16_IBM_SDLC);

#[cfg(all(feature = "std", any(target_arch = "x86_64", target_arch = "aarch64")))]
mod hw {
    //! CRC-32C through the `crc32c` crate: the CPU's CRC instructions where it
    //! has them, detected at runtime, and the crate's software fallback where
    //! it does not.

    use crc32c::crc32c_append;

    /// The CRC-32C of the bytes so far: `crc32c_append` takes and returns a
    /// finished CRC.
    pub struct Crc32c(u32);

    impl Crc32c {
        pub fn new() -> Self {
            Self(0)
        }

        pub fn update(&mut self, data: &[u8]) {
            self.0 = crc32c_append(self.0, data);
        }

        pub fn finalize(self) -> u32 {
            self.0
        }
    }
}

#[cfg(any(
    test,
    not(all(feature = "std", any(target_arch = "x86_64", target_arch = "aarch64")))
))]
mod table {
    //! CRC-32C through the crc crate's slice-by-16 table.

    use crc::{CRC_32_ISCSI, Crc, Digest, Table};

    static CRC32C: Crc<u32, Table<16>> = Crc::<u32, Table<16>>::new(&CRC_32_ISCSI);

    pub struct Crc32c(Digest<'static, u32, Table<16>>);

    impl Crc32c {
        pub fn new() -> Self {
            Self(CRC32C.digest())
        }

        pub fn update(&mut self, data: &[u8]) {
            self.0.update(data);
        }

        pub fn finalize(self) -> u32 {
            self.0.finalize()
        }
    }
}

/// Errors that can occur during CRC processing.
#[derive(Error, Debug)]
pub enum Error {
    /// Indicates that an invalid or unsupported CRC type was specified.
    #[error("Invalid CRC Type {0}")]
    InvalidType(u64),

    /// Indicates that a block has a CRC value but no CRC type was specified.
    #[error("Block has a CRC value with no CRC type specified")]
    UnexpectedCrcValue,

    /// Indicates that the calculated CRC value does not match the one in the block.
    #[error("Incorrect CRC value")]
    IncorrectCrc,

    /// Indicates that a CRC value was expected but not found.
    #[error("Missing CRC value")]
    MissingCrc,

    /// An error occurred during CBOR decoding.
    #[error(transparent)]
    InvalidCBOR(#[from] hardy_cbor::decode::Error),
}

/// Represents the type of CRC used in a bundle block.
#[allow(non_camel_case_types)]
#[derive(Default, Debug, Copy, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum CrcType {
    /// No CRC is used.
    #[default]
    None,
    /// CRC-16/X-25.
    CRC16_X25,
    /// CRC-32/Castagnoli.
    CRC32_CASTAGNOLI,
    /// An unrecognized CRC type.
    Unrecognised(u64),
}

impl From<u64> for CrcType {
    fn from(value: u64) -> Self {
        match value {
            0 => Self::None,
            1 => Self::CRC16_X25,
            2 => Self::CRC32_CASTAGNOLI,
            v => Self::Unrecognised(v),
        }
    }
}

impl From<CrcType> for u64 {
    fn from(value: CrcType) -> Self {
        match value {
            CrcType::None => 0,
            CrcType::CRC16_X25 => 1,
            CrcType::CRC32_CASTAGNOLI => 2,
            CrcType::Unrecognised(v) => v,
        }
    }
}

impl ToCbor for CrcType {
    type Result = ();

    fn to_cbor(&self, encoder: &mut Encoder) -> Self::Result {
        encoder.emit(&u64::from(*self))
    }
}

impl FromCbor for CrcType {
    type Error = crate::Error;

    fn from_cbor(data: &[u8]) -> Result<(Self, bool, usize), Self::Error> {
        let (value, len) =
            crate::error::parse_canonical::<u64, _>(data, crate::Error::NotCanonical)?;
        Ok((value.into(), true, len))
    }
}

/// Appends a CRC value to a block's data.
///
/// This function is intended for internal use when creating a bundle.
/// It calculates the CRC of the provided data and appends the CRC value
/// in the correct format.
///
/// # Arguments
/// * `crc_type` - The type of CRC to append.
/// * `data` - The data to which the CRC will be appended.
///
/// # Returns
/// A `Result` containing the data with the appended CRC, or an `Error` if the CRC type is invalid.
pub(super) fn append_crc_value(crc_type: CrcType, mut data: Vec<u8>) -> Result<Vec<u8>, Error> {
    if matches!(crc_type, CrcType::None) {
        return Ok(data);
    }
    let mut digest = Digest::new(crc_type)?;
    data.push(digest.cbor_head());
    digest.push(&data);
    digest.push_zeros();
    data.extend_from_slice(&digest.finalize());
    Ok(data)
}

/// Incremental CRC builder/verifier.
///
/// Owns the per-CRC-type facts ({algorithm, value length, big-endian
/// finalisation}) so the rest of the crate doesn't duplicate them.
/// Construct with [`Digest::new`] (errors for [`CrcType::None`] and
/// unrecognised types), then push the block bytes through
/// [`push`](Self::push) — substituting [`push_zeros`](Self::push_zeros)
/// where the CRC value's own bytes live in the wire form. The parse path
/// checks the result against the wire-form value with
/// [`verify`](Self::verify) (no allocation); the emit path retrieves the
/// computed bytes with [`finalize`](Self::finalize) and appends them.
/// Both consume the digest, so each instance is used exactly once.
pub struct Digest {
    state: DigestState,
}

enum DigestState {
    Crc16(CrcDigest<'static, u16>),
    Crc32(Crc32c),
}

impl Digest {
    /// Constructs a new digest for the given CRC type. Errors for
    /// [`CrcType::None`] (no CRC is expected — don't create a digest)
    /// and [`CrcType::Unrecognised`] (unknown wire-form code).
    pub fn new(crc_type: CrcType) -> Result<Self, Error> {
        let state = match crc_type {
            CrcType::CRC16_X25 => DigestState::Crc16(X25.digest()),
            CrcType::CRC32_CASTAGNOLI => DigestState::Crc32(Crc32c::new()),
            CrcType::None => return Err(Error::UnexpectedCrcValue),
            CrcType::Unrecognised(t) => return Err(Error::InvalidType(t)),
        };
        Ok(Self { state })
    }

    /// CBOR byte-string head byte for the wire-form CRC value
    /// (`0x42` for CRC-16, `0x44` for CRC-32). Per RFC 9171 §4.2.2 the
    /// CRC is always encoded as a definite-length byte string of the
    /// type-specific width.
    pub fn cbor_head(&self) -> u8 {
        match self.state {
            DigestState::Crc16(_) => 0x42,
            DigestState::Crc32(_) => 0x44,
        }
    }

    /// Pushes bytes into the running digest.
    pub fn push(&mut self, data: &[u8]) {
        match &mut self.state {
            DigestState::Crc16(d) => d.update(data),
            DigestState::Crc32(d) => d.update(data),
        }
    }

    /// Pushes the CRC value's width in zero bytes (2 for CRC-16, 4 for
    /// CRC-32) into the running digest. Used at the position where the
    /// wire-form CRC value lives — the parse path then compares its
    /// actual bytes via [`verify`](Self::verify); the emit path retrieves
    /// the computed bytes via [`finalize`](Self::finalize). Returns the
    /// number of zero bytes pushed for offset arithmetic.
    pub fn push_zeros(&mut self) -> usize {
        match self.state {
            DigestState::Crc16(_) => {
                self.push(&[0; 2]);
                2
            }
            DigestState::Crc32(_) => {
                self.push(&[0; 4]);
                4
            }
        }
    }

    /// Finalises the digest and checks the computed CRC value against an
    /// `expected` wire-form value bytestring, returning `true` on a match.
    /// This is the parse path: the comparison is made against the
    /// big-endian bytes on the stack, so — unlike [`finalize`](Self::finalize)
    /// — nothing is allocated. A length mismatch compares as unequal.
    pub fn verify(self, expected: &[u8]) -> bool {
        match self.state {
            DigestState::Crc16(d) => expected == d.finalize().to_be_bytes(),
            DigestState::Crc32(d) => expected == d.finalize().to_be_bytes(),
        }
    }

    /// Finalises the digest and returns the computed CRC value as
    /// big-endian bytes (2 for CRC-16, 4 for CRC-32). This is the emit
    /// path; the parse path checks against the wire-form value with
    /// [`verify`](Self::verify) instead, which avoids the allocation.
    pub fn finalize(self) -> Vec<u8> {
        match self.state {
            DigestState::Crc16(d) => d.finalize().to_be_bytes().to_vec(),
            DigestState::Crc32(d) => d.finalize().to_be_bytes().to_vec(),
        }
    }
}

#[cfg(test)]
mod tests {
    use crc::{CRC_32_ISCSI, NoTable};

    use super::*;

    // The bit-at-a-time reference: the crc crate's catalogue definition,
    // computed with no lookup table.
    const REFERENCE: Crc<u32, NoTable> = Crc::<u32, NoTable>::new(&CRC_32_ISCSI);

    // Deterministic test data (xorshift32, not cryptographic).
    fn test_bytes(len: usize) -> Vec<u8> {
        let mut state = 0x9E37_79B9_u32;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            })
            .collect()
    }

    fn table_crc32c(pieces: &[&[u8]]) -> u32 {
        let mut crc = table::Crc32c::new();
        for piece in pieces {
            crc.update(piece);
        }
        crc.finalize()
    }

    #[test]
    fn table_crc32c_check_value() {
        assert_eq!(table_crc32c(&[b"123456789"]), 0xE306_9283);
    }

    // Every length up to 600 bytes at every alignment within 16 bytes covers
    // each tail the table's 16-byte loop leaves.
    #[test]
    fn table_crc32c_matches_reference() {
        let data = test_bytes(600);
        for offset in 0..16 {
            for len in 0..=data.len() - offset {
                let input = &data[offset..offset + len];
                assert_eq!(
                    table_crc32c(&[input]),
                    REFERENCE.checksum(input),
                    "offset {offset}, length {len}"
                );
            }
        }
    }

    #[test]
    fn table_crc32c_piecewise_matches_one_shot() {
        let data = test_bytes(100);
        let expected = REFERENCE.checksum(&data);
        for split in 0..=data.len() {
            let (head, tail) = data.split_at(split);
            assert_eq!(table_crc32c(&[head, tail]), expected, "split at {split}");
        }
    }
}
