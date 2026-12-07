//! Block CRCs (RFC 9171 §4.2.2).

use alloc::vec::Vec;

use hardy_cbor::{
    decode::FromCbor,
    encode::{Encoder, ToCbor},
};
use thiserror::Error;
const X25: ::crc::Crc<u16> = ::crc::Crc::<u16>::new(&::crc::CRC_16_IBM_SDLC);
const CASTAGNOLI: ::crc::Crc<u32> = ::crc::Crc::<u32>::new(&::crc::CRC_32_ISCSI);

/// Errors that can occur during CRC processing.
#[derive(Error, Debug)]
pub enum Error {
    /// The CRC type code is unrecognised.
    #[error("invalid CRC type {0}")]
    InvalidType(u64),

    /// The block carries a CRC value but declares no CRC type.
    #[error("block has a CRC value with no CRC type specified")]
    UnexpectedCrcValue,

    /// The computed CRC does not match the block's.
    #[error("incorrect CRC value")]
    IncorrectCrc,

    /// The block declares a CRC type but carries no value.
    #[error("missing CRC value")]
    MissingCrc,

    /// The CBOR does not decode.
    #[error(transparent)]
    InvalidCBOR(#[from] hardy_cbor::decode::Error),
}

/// The CRC type of a block (RFC 9171 §4.2.2).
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

/// Appends the CRC of `data` to it in wire form.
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

/// An incremental CRC over a block's bytes.
///
/// [`push_zeros`](Self::push_zeros) stands in for the CRC value's own bytes,
/// and [`verify`](Self::verify) or [`finalize`](Self::finalize) consumes it.
pub struct Digest {
    state: DigestState,
}

enum DigestState {
    Crc16(::crc::Digest<'static, u16>),
    Crc32(::crc::Digest<'static, u32>),
}

impl Digest {
    /// Errors for [`CrcType::None`] and [`CrcType::Unrecognised`].
    pub fn new(crc_type: CrcType) -> Result<Self, Error> {
        let state = match crc_type {
            CrcType::CRC16_X25 => DigestState::Crc16(X25.digest()),
            CrcType::CRC32_CASTAGNOLI => DigestState::Crc32(CASTAGNOLI.digest()),
            CrcType::None => return Err(Error::UnexpectedCrcValue),
            CrcType::Unrecognised(t) => return Err(Error::InvalidType(t)),
        };
        Ok(Self { state })
    }

    /// The byte-string head of the wire-form CRC value (RFC 9171 §4.2.2):
    /// `0x42` for CRC-16, `0x44` for CRC-32.
    pub fn cbor_head(&self) -> u8 {
        match self.state {
            DigestState::Crc16(_) => 0x42,
            DigestState::Crc32(_) => 0x44,
        }
    }

    pub fn push(&mut self, data: &[u8]) {
        match &mut self.state {
            DigestState::Crc16(d) => d.update(data),
            DigestState::Crc32(d) => d.update(data),
        }
    }

    /// Pushes the CRC value's width in zero bytes, as the value is hashed in
    /// the wire form.
    ///
    /// Returns the count.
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

    /// Returns `true` if the computed CRC equals `expected`, compared on the
    /// stack without allocating.
    pub fn verify(self, expected: &[u8]) -> bool {
        match self.state {
            DigestState::Crc16(d) => expected == d.finalize().to_be_bytes(),
            DigestState::Crc32(d) => expected == d.finalize().to_be_bytes(),
        }
    }

    /// The computed CRC as big-endian bytes.
    pub fn finalize(self) -> Vec<u8> {
        match self.state {
            DigestState::Crc16(d) => d.finalize().to_be_bytes().to_vec(),
            DigestState::Crc32(d) => d.finalize().to_be_bytes().to_vec(),
        }
    }
}
