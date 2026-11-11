use alloc::{boxed::Box, string::String};

use thiserror::Error;

use crate::bpsec::{Context, key};

#[derive(Error, Debug)]
pub enum Error {
    /// A block named for decryption is not the target of a BCB.
    #[cfg_attr(
        feature = "bpsec",
        doc = "Returned by [`remove_encryption`](crate::bpsec::edit::remove_encryption)."
    )]
    #[error("Block is not the target of a BCB")]
    NotEncrypted,

    /// A block named for removal of its integrity is not the target of a BIB.
    #[cfg_attr(
        feature = "bpsec",
        doc = "Returned by \
               [`remove_integrity`](crate::bpsec::edit::BPSecEditor::remove_integrity)."
    )]
    #[error("Block is not the target of a BIB")]
    NotSigned,

    /// The block may be a target of an encrypted BIB that was not decrypted.
    #[error("Block {0} may be protected by an encrypted BIB that couldn't be decrypted")]
    MaybeHasBib(u64),

    /// The blocks named for removal include this BCB but not all of its targets.
    #[cfg_attr(
        feature = "bpsec",
        doc = "Returned by [`remove_blocks`](crate::bpsec::edit::BPSecEditor::remove_blocks)."
    )]
    #[error("Cannot remove BCB {0} without also removing all of its targets")]
    StrandsCiphertext(u64),

    /// A BPSec block's security results do not match its security targets one
    /// for one.
    #[error("Mismatch Target and Results arrays")]
    MismatchedTargetResult,

    /// A security target is not in the bundle, or its data is not available.
    #[error("The security target block is not in the bundle")]
    MissingSecurityTarget,

    /// A BPSec block's security source is the null endpoint or a `LocalNode`
    /// EID.
    #[error("Invalid Null or LocalNode security source")]
    InvalidSecuritySource,

    /// A BIB targets a BIB or a BCB.
    #[error("BIBs must not target BIBs or BCBs")]
    InvalidBIBTarget,

    /// The operation's security context id is not one this implementation
    /// recognises.
    #[error("Unrecognised BPSec context")]
    UnrecognisedContext(u64),

    /// A BCB targets the primary block or a BCB.
    #[error("BCBs must not target other BCBs or the primary block")]
    InvalidBCBTarget,

    /// A BCB targets a BIB with which it shares no security target, under a
    /// security context that lets one BCB cover several targets.
    #[error("A BCB targeting a BIB must share at least one target with it")]
    BCBMustShareTarget,

    /// The security context defines no security context parameter with this id.
    #[error("Invalid security context parameter id {0}")]
    InvalidContextParameter(u64),

    /// An AES-GCM IV is not 8 to 16 bytes long.
    #[error("Invalid AES-GCM IV length {0}, must be 8-16 bytes (RFC 9173 Section 4.3.1)")]
    InvalidIvLength(usize),

    /// A wrapped key parameter whose length no AES key wrap produces.
    #[error(
        "invalid wrapped key length {0}, must be a multiple of 8 bytes and at least 24 (RFC 3394 Section 2)"
    )]
    InvalidWrappedKeyLength(usize),

    /// The security context requires the security context parameter with this
    /// id, and it is absent.
    #[error("Missing security context parameter id {0}")]
    MissingContextParameter(u64),

    /// The security context defines no security result with this id, or
    /// requires it and it is absent.
    #[error("Invalid security context result id {0}")]
    InvalidContextResult(u64),

    /// A BCB targets the payload block without its 'Block must be replicated in
    /// every fragment' flag set.
    #[error(
        "BCBs must have the 'Block must be replicated in every fragment' flag set if one of the targets is the payload block"
    )]
    BCBMustReplicate,

    /// A BCB has its 'Block must be removed from bundle if it can't be
    /// processed' flag set.
    #[error(
        "BCBs must not have the 'Block must be removed from bundle if it can't be processed' flag set."
    )]
    BCBDeleteFlag,

    /// A BIB targets a block that a BCB encrypts, and no BCB encrypts the BIB.
    #[error("BIBs that target blocks that are targets of BCBs must also be encrypted")]
    BIBMustBeEncrypted,

    /// An encrypted BIB carries an integrity operation on Previous Node or
    /// Bundle Age block `n`, which no valid bundle does.
    #[cfg_attr(
        feature = "bpsec",
        doc = "See [`Checked::Conflicting`](crate::bpsec::checks::Checked::Conflicting)."
    )]
    #[error("an encrypted BIB covers per-hop block {0}")]
    EncryptedBibCoversPerHopBlock(u64),

    /// A security target is listed twice in one block, or by two blocks of the
    /// same security service.
    #[error(
        "The same security service must not be applied to a security target more than once in a bundle"
    )]
    DuplicateOpTarget,

    /// A BPSec block lists no security targets.
    #[error("No targets in BPSec extension block")]
    NoTargets,

    /// A BIB names a BCB security context, or a BCB names a BIB security
    /// context.
    #[error("Invalid context {0:?}")]
    InvalidContext(Context),

    /// Decryption of the target fails, or the key held for the operation cannot
    /// decrypt it.
    #[error("Decryption failed")]
    DecryptionFailed,

    /// The key source holds no key for the security source that fits the
    /// operation.
    #[error("no key held for the security source fits the operation")]
    NoKey,

    /// The security result does not match the target, or the key held for the
    /// operation cannot check it.
    #[error("Integrity check failed")]
    IntegrityCheckFailed,

    /// Encryption of the target fails, with no detail that could leak through a
    /// side channel.
    #[error("Encryption failed")]
    EncryptionFailed,

    /// The key cannot perform this operation in the security context.
    #[error("Invalid key material {1:?} for operation {0:?}")]
    InvalidKey(key::Operation, key::Key),

    /// The named field of a BPSec block fails to parse with the source error.
    #[error("Failed to parse {field}: {source}")]
    InvalidField {
        field: &'static str,
        source: Box<Error>,
    },

    /// An EID in a BPSec block does not parse.
    #[error(transparent)]
    InvalidEid(#[from] crate::eid::Error),

    /// A BPSec block is not in the canonical CBOR encoding RFC 9172 requires.
    #[error("BPSec block violates RFC 9172 canonical CBOR encoding requirements")]
    NotCanonical,

    /// The operation's security context is recognised but its variant is not,
    /// or no security context feature is enabled.
    #[error("Unsupported operation")]
    UnsupportedOperation,

    /// A security context parameter or result range falls outside the source
    /// data, as when a caller passes a partial or mismatched buffer.
    #[error(
        "BPSec parameter/result range {start}..{end} does not fit in source data of {source_len} bytes"
    )]
    SourceOutOfRange {
        start: usize,
        end: usize,
        source_len: usize,
    },

    /// A BPSec block's CBOR does not decode.
    #[error(transparent)]
    InvalidCBOR(hardy_cbor::decode::Error),

    /// A cryptographic primitive or the OS random number generator fails with
    /// this message.
    #[error("Underlying cryptographic operation failed: {0}")]
    Algorithm(String),
}

// Manual rather than `#[from]`: an `UnexpectedTag` from an `Untagged`
// decode is an RFC 9172 §4 canonical-encoding violation in this domain,
// so it surfaces as `NotCanonical` (see `crate::error` for the
// rationale).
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
