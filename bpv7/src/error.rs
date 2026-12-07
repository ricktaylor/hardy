//! The crate's primary error type.

use alloc::boxed::Box;

// The crate's own `Error` keeps the bare name, so the CBOR one is aliased.
use hardy_cbor::decode::{Error as CborError, Untagged};
use thiserror::Error;

use crate::{block::Type, bpsec, crc, eid, status_report};

/// The primary error type for the `bpv7` crate.
#[derive(Error, Debug)]
pub enum Error {
    /// Data follows the end of the bundle's CBOR array.
    #[error("bundle has additional data after end of CBOR array")]
    AdditionalData,

    /// The bundle protocol version is not 7.
    #[error("unsupported bundle protocol version {0}")]
    InvalidVersion(u64),

    /// The data opens with CBOR unsigned integer 6, the first byte of an RFC
    /// 5050 primary block.
    #[error("possible BPv6 bundle")]
    PossibleBpv6,

    /// The first byte cannot start a BPv7 bundle, whose outer item is an
    /// indefinite-length array (RFC 9171 §4.1).
    #[error("not a BPv7 bundle (first byte {0:#04x})")]
    NotABundle(u8),

    /// The bundle has no payload block.
    #[error("bundle has no payload block")]
    MissingPayload,

    /// Two blocks share a block number.
    #[error("bundle has more than one block with block number {0}")]
    DuplicateBlockNumber(u64),

    /// A block's number is invalid for its type.
    #[error("{1:?} block cannot be block number {0}")]
    InvalidBlockNumber(u64, Type),

    /// The fragment information is inconsistent, as an offset past the total
    /// length.
    #[error("invalid fragment information: offset {0}, total length {1}")]
    InvalidFragmentInfo(u64, u64),

    /// A Hop Count block's hop limit is outside 1 through 255 (RFC 9171
    /// §4.4.3).
    #[error("hop count block has invalid hop limit {0} (must be in range 1..=255)")]
    InvalidHopLimit(u64),

    /// Two blocks share a type that may appear once.
    #[error("bundle has multiple {0:?} blocks")]
    DuplicateBlocks(Type),

    /// The region before the payload data ends past the 256 MiB
    /// implementation bound, which everything but the payload body must fit
    /// in to be resident for verification.
    #[error(
        "the region before the payload data ends at byte {0}, beyond the 256 MiB implementation bound"
    )]
    PrePayloadTooLarge(u64),

    /// A block has an unsupported type or content sub-type.
    #[error("block {0} has an unsupported block type or block content sub-type")]
    Unsupported(u64),

    /// A bundle or block has an invalid combination of flags.
    #[error("invalid bundle or block flag combination")]
    InvalidFlags,

    /// The bundle has been altered since it was parsed.
    #[error("bundle has been altered since parsing")]
    Altered,

    /// The bytes break RFC 9171's canonical CBOR rules (§4.1, §4.2.2,
    /// §4.3.2), a tag where none is permitted included.
    #[error("bundle violates RFC 9171 canonical CBOR encoding requirements")]
    NotCanonical,

    /// The bundle has no block with this number.
    #[error("bundle does not contain block {0}")]
    MissingBlock(u64),

    /// An error related to BPSec processing.
    #[error(transparent)]
    InvalidBPSec(#[from] bpsec::Error),

    /// An error related to CRC processing.
    #[error(transparent)]
    InvalidCrc(#[from] crc::Error),

    /// An error related to Endpoint ID processing.
    #[error(transparent)]
    InvalidEid(#[from] eid::Error),

    /// An error related to status report processing.
    #[error(transparent)]
    InvalidStatusReport(#[from] status_report::Error),

    /// An error related to CBOR decoding.
    #[error(transparent)]
    InvalidCBOR(hardy_cbor::decode::Error),

    /// A field failed to parse.
    #[error("failed to parse {field}: {source}")]
    InvalidField {
        /// The name of the field that failed to parse.
        field: &'static str,
        /// The underlying error that caused the failure.
        source: Box<Error>,
    },
}

// Manual rather than `#[from]`: an `UnexpectedTag` from an `Untagged` decode
// is an RFC 9171 §4.1 canonical violation, so it surfaces as `NotCanonical`.
impl From<CborError> for Error {
    fn from(e: CborError) -> Self {
        match e {
            CborError::UnexpectedTag => Self::NotCanonical,
            e => Self::InvalidCBOR(e),
        }
    }
}

/// An error type with an `InvalidField` variant, for [`CaptureFieldErr`].
pub trait HasInvalidField: Sized {
    /// Wraps an already-domain-typed source error with a field label.
    fn invalid_field(field: &'static str, source: Self) -> Self;
}

impl HasInvalidField for Error {
    fn invalid_field(field: &'static str, source: Self) -> Self {
        Error::InvalidField {
            field,
            source: Box::new(source),
        }
    }
}

/// Labels a `Result`'s error with the field being parsed, converting it into
/// the target domain `E` at wrap time.
pub trait CaptureFieldErr<T, Err> {
    /// Maps the error to an `InvalidField` error with the given field name.
    fn map_field_err<E: HasInvalidField + From<Err>>(self, field: &'static str) -> Result<T, E>;
}

impl<T, Err> CaptureFieldErr<T, Err> for Result<T, Err> {
    fn map_field_err<E: HasInvalidField + From<Err>>(self, field: &'static str) -> Result<T, E> {
        self.map_err(|e| E::invalid_field(field, e.into()))
    }
}

/// Decodes the next element of a CBOR series as `T`, rejecting a non-shortest
/// encoding or a leading tag with the caller's `not_canonical`.
///
/// The element counterpart of [`parse_canonical`].
pub(crate) fn require_canonical<T, E, const D: usize>(
    seq: &mut hardy_cbor::decode::Series<D>,
    field: &'static str,
    not_canonical: E,
) -> Result<T, E>
where
    T: hardy_cbor::decode::FromCbor,
    T::Error: From<CborError> + Into<E>,
    E: HasInvalidField,
{
    match seq.parse::<(Untagged<T>, bool)>() {
        // The domain's `From<CborError>` translates the `Untagged` rejection
        // into its canonical error.
        Err(e) => Err(E::invalid_field(field, e.into())),
        Ok((_, false)) => Err(E::invalid_field(field, not_canonical)),
        Ok((Untagged(t), true)) => Ok(t),
    }
}

/// Decodes a `T` from the start of `data` in shortest form, returning the value
/// and the bytes consumed.
///
/// A non-shortest encoding or a leading tag is `not_canonical`. The whole-slice
/// counterpart of [`require_canonical`].
pub(crate) fn parse_canonical<T, E>(data: &[u8], not_canonical: E) -> Result<(T, usize), E>
where
    T: hardy_cbor::decode::FromCbor,
    T::Error: From<CborError>,
    E: From<T::Error>,
{
    let (Untagged(value), shortest, len) =
        hardy_cbor::decode::parse::<(Untagged<T>, bool, usize)>(data)?;
    if shortest {
        Ok((value, len))
    } else {
        Err(not_canonical)
    }
}
