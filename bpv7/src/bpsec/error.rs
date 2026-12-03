use alloc::{boxed::Box, string::String};

use thiserror::Error;

use crate::bpsec::{Context, key};
#[derive(Error, Debug)]
pub enum Error {
    #[error("block is not the target of a BCB")]
    NotEncrypted,

    #[error("block is not the target of a BIB")]
    NotSigned,

    #[error("block {0} may be protected by an encrypted BIB that couldn't be decrypted")]
    MaybeHasBib(u64),

    #[error("cannot remove BCB {0} without also removing all of its targets")]
    StrandsCiphertext(u64),

    #[error("mismatched targets and results arrays")]
    MismatchedTargetResult,

    #[error("the security target block is not in the bundle")]
    MissingSecurityTarget,

    #[error("invalid Null or LocalNode security source")]
    InvalidSecuritySource,

    #[error("a BIB must not target a BIB or a BCB")]
    InvalidBIBTarget,

    #[error("unrecognised BPSec context")]
    UnrecognisedContext(u64),

    #[error("the target block has a CRC")]
    CrcPresent,

    #[error("a BCB must not target another BCB or the primary block")]
    InvalidBCBTarget,

    #[error("a BCB targeting a BIB must share at least one target with it")]
    BCBMustShareTarget,

    #[error(
        "processing failed on an extension block that has 'Delete block on failure' flag set, but is the target of a BCB"
    )]
    InvalidTargetFlags,

    #[error("invalid security context parameter id {0}")]
    InvalidContextParameter(u64),

    #[error("invalid AES-GCM IV length {0}, must be 8-16 bytes (RFC 9173 Section 4.3.1)")]
    InvalidIvLength(usize),

    #[error("missing security context parameter id {0}")]
    MissingContextParameter(u64),

    #[error("invalid security context result id {0}")]
    InvalidContextResult(u64),

    #[error("missing security context result id {0}")]
    MissingContextResult(u64),

    #[error(
        "a BCB must have the 'Block must be replicated in every fragment' flag set if one of its targets is the payload block"
    )]
    BCBMustReplicate,

    #[error(
        "a BCB must not have the 'Block must be removed from bundle if it can't be processed' flag set"
    )]
    BCBDeleteFlag,

    #[error("a BIB that targets a BCB target must also be encrypted")]
    BIBMustBeEncrypted,

    #[error(
        "the same security service must not be applied to a security target more than once in a bundle"
    )]
    DuplicateOpTarget,

    #[error("no targets in BPSec extension block")]
    NoTargets,

    #[error("invalid context {0:?}")]
    InvalidContext(Context),

    #[error("decryption failed")]
    DecryptionFailed,

    #[error("no key was provided for the operation")]
    NoKey,

    #[error("integrity check failed")]
    IntegrityCheckFailed,

    /// This type is deliberately opaque as to avoid potential side-channel
    /// leakage (e.g. padding oracle).
    #[error("encryption failed")]
    EncryptionFailed,

    #[error("invalid key material {1:?} for operation {0:?}")]
    InvalidKey(key::Operation, key::Key),

    #[error("failed to parse {field}: {source}")]
    InvalidField {
        field: &'static str,
        source: Box<Error>,
    },

    #[error(transparent)]
    InvalidEid(#[from] crate::eid::Error),

    #[error("the BPSec block violates RFC 9172 canonical CBOR encoding requirements")]
    NotCanonical,

    #[error("unsupported operation")]
    UnsupportedOperation,

    #[error(
        "the BPSec parameter/result range {start}..{end} does not fit in source data of {source_len} bytes"
    )]
    SourceOutOfRange {
        start: usize,
        end: usize,
        source_len: usize,
    },

    #[error(transparent)]
    InvalidCBOR(hardy_cbor::decode::Error),

    #[error("underlying cryptographic operation failed: {0}")]
    Algorithm(String),
}

/// Manual rather than `#[from]`: an `UnexpectedTag` from an `Untagged`
/// decode is an RFC 9172 §4 canonical-encoding violation in this domain,
/// so it surfaces as `NotCanonical` (see `crate::error` for the
/// rationale).
impl From<hardy_cbor::decode::Error> for Error {
    fn from(e: hardy_cbor::decode::Error) -> Self {
        match e {
            hardy_cbor::decode::Error::UnexpectedTag => Self::NotCanonical,
            e => Self::InvalidCBOR(e),
        }
    }
}

impl crate::error::HasInvalidField for Error {
    fn invalid_field(field: &'static str, source: Self) -> Self {
        Error::InvalidField {
            field,
            source: Box::new(source),
        }
    }
}
