use alloc::{boxed::Box, string::String};

use thiserror::Error;

use crate::bpsec::{Context, key};
/// Errors that can occur when applying or checking BPSec security blocks.
#[derive(Error, Debug)]
pub enum Error {
    /// The block is not the target of a BCB, so there is nothing to decrypt.
    #[error("block is not the target of a BCB")]
    NotEncrypted,

    /// The block is not the target of a BIB, so there is nothing to verify.
    #[error("block is not the target of a BIB")]
    NotSigned,

    /// The block may be covered by a BIB that is itself encrypted, so its
    /// coverage cannot be settled without the key to that BIB.
    #[error("block {0} may be protected by an encrypted BIB that couldn't be decrypted")]
    MaybeHasBib(u64),

    /// Removing the BCB would leave its targets as ciphertext no one can
    /// decrypt.
    #[error("cannot remove BCB {0} without also removing all of its targets")]
    StrandsCiphertext(u64),

    /// The security block's targets and results arrays have different
    /// lengths.
    #[error("mismatched targets and results arrays")]
    MismatchedTargetResult,

    /// A security operation names a block the bundle does not contain.
    #[error("the security target block is not in the bundle")]
    MissingSecurityTarget,

    /// The security source is the null EID or a `LocalNode` EID, neither of
    /// which names a node an acceptor can resolve.
    #[error("invalid Null or LocalNode security source")]
    InvalidSecuritySource,

    /// A BIB targets a security block (RFC 9172 §3.8).
    #[error("a BIB must not target a BIB or a BCB")]
    InvalidBIBTarget,

    /// The security context id, given here, is not one this crate
    /// implements.
    #[error("unrecognised BPSec context")]
    UnrecognisedContext(u64),

    /// The BIB's target carries a CRC, which RFC 9173 §3.8.1 removes before
    /// the IPPT is computed.
    #[error("the target block has a CRC")]
    CrcPresent,

    /// A BCB targets the primary block or another security block (RFC 9172
    /// §3.7).
    #[error("a BCB must not target another BCB or the primary block")]
    InvalidBCBTarget,

    /// A BCB targets a BIB without sharing one of that BIB's targets (RFC
    /// 9172 §3.8).
    #[error("a BCB targeting a BIB must share at least one target with it")]
    BCBMustShareTarget,

    /// Processing failed on a BCB-targeted extension block that sets the
    /// 'Delete block on failure' flag.
    #[error(
        "processing failed on an extension block that has 'Delete block on failure' flag set, but is the target of a BCB"
    )]
    InvalidTargetFlags,

    /// A security context parameter has an id, given here, that the context
    /// does not define.
    #[error("invalid security context parameter id {0}")]
    InvalidContextParameter(u64),

    /// The AES-GCM IV is not 8 to 16 bytes long (RFC 9173 §4.3.1).
    #[error("invalid AES-GCM IV length {0}, must be 8-16 bytes (RFC 9173 Section 4.3.1)")]
    InvalidIvLength(usize),

    /// A security context parameter the context requires, named here by id,
    /// is absent.
    #[error("missing security context parameter id {0}")]
    MissingContextParameter(u64),

    /// A security result has an id, given here, that the context does not
    /// define.
    #[error("invalid security context result id {0}")]
    InvalidContextResult(u64),

    /// A security result the context requires, named here by id, is absent.
    #[error("missing security context result id {0}")]
    MissingContextResult(u64),

    /// A BCB over the payload block does not set 'Block must be replicated
    /// in every fragment' (RFC 9172 §3.7).
    #[error(
        "a BCB must have the 'Block must be replicated in every fragment' flag set if one of its targets is the payload block"
    )]
    BCBMustReplicate,

    /// The BCB sets 'Delete block on failure' (RFC 9172 §3.6).
    #[error(
        "a BCB must not have the 'Block must be removed from bundle if it can't be processed' flag set"
    )]
    BCBDeleteFlag,

    /// A BIB targets a BCB-encrypted block without being encrypted itself
    /// (RFC 9172 §3.9).
    #[error("a BIB that targets a BCB target must also be encrypted")]
    BIBMustBeEncrypted,

    /// One block is the target of the same security service twice, or one
    /// security block names a target twice.
    #[error(
        "the same security service must not be applied to a security target more than once in a bundle"
    )]
    DuplicateOpTarget,

    /// The security block's targets array is empty.
    #[error("no targets in BPSec extension block")]
    NoTargets,

    /// The security context, given here, is not one the operation accepts.
    #[error("invalid context {0:?}")]
    InvalidContext(Context),

    /// Decryption failed.
    ///
    /// Deliberately opaque, so that it leaks nothing a side channel such as
    /// a padding oracle could use.
    #[error("decryption failed")]
    DecryptionFailed,

    /// No key for the operation was found in the key source.
    #[error("no key was provided for the operation")]
    NoKey,

    /// The computed integrity tag does not match the one the BIB carries.
    #[error("integrity check failed")]
    IntegrityCheckFailed,

    /// Encryption failed.
    ///
    /// Deliberately opaque, so that it leaks nothing a side channel such as
    /// a padding oracle could use.
    #[error("encryption failed")]
    EncryptionFailed,

    /// The key is not usable for the operation it was selected for.
    #[error("invalid key material {1:?} for operation {0:?}")]
    InvalidKey(key::Operation, key::Key),

    /// A named field of the security block failed to parse, for the reason
    /// given by its source.
    #[error("failed to parse {field}: {source}")]
    InvalidField {
        field: &'static str,
        source: Box<Error>,
    },

    /// An EID in the security block failed to parse.
    #[error(transparent)]
    InvalidEid(#[from] crate::eid::Error),

    /// The security block breaks RFC 9172 §4's canonical CBOR encoding
    /// requirements.
    #[error("the BPSec block violates RFC 9172 canonical CBOR encoding requirements")]
    NotCanonical,

    /// The security context is recognised, but this build supports no
    /// operation under it.
    #[error("unsupported operation")]
    UnsupportedOperation,

    /// A parameter or result range runs past the end of the source data.
    #[error(
        "the BPSec parameter/result range {start}..{end} does not fit in source data of {source_len} bytes"
    )]
    SourceOutOfRange {
        start: usize,
        end: usize,
        source_len: usize,
    },

    /// The security block is not well-formed CBOR.
    #[error(transparent)]
    InvalidCBOR(hardy_cbor::decode::Error),

    /// The cryptographic primitive underneath the operation failed, for the
    /// reason given.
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
