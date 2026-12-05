use alloc::boxed::Box;

use hardy_cbor::{
    decode::{FromCbor, parse},
    encode::{Array, Encoder, ToCbor},
};
use smallvec::SmallVec;

#[cfg(feature = "rfc9173")]
use crate::bpsec::rfc9173;
use crate::{
    HashMap, block,
    bpsec::{Context, Error, key, parse},
    crc, eid,
    reader::Reader,
};
/// A parsed BCB (Block Confidentiality Block) security operation.
#[allow(clippy::upper_case_acronyms)]
#[allow(non_camel_case_types)]
#[derive(Debug)]
pub enum Operation {
    /// AES-GCM encryption operation (RFC 9173).
    #[cfg(feature = "rfc9173")]
    AES_GCM(rfc9173::bcb_aes_gcm::Operation),
    /// An unrecognised security context (context ID, raw parameters/results).
    Unrecognised(u64, parse::UnknownOperation),
}

/// Arguments passed to a BCB decryption operation.
pub struct OperationArgs<'a> {
    pub bpsec_source: &'a eid::Eid,
    /// The block number of the block being decrypted.
    pub target: u64,
    /// The block number of the BCB itself.
    pub source: u64,
    /// The bundle's blocks, for the AAD lookups.
    pub blocks: &'a dyn Reader<'a>,
}

impl Operation {
    pub fn is_unsupported(&self) -> bool {
        self.unsupported_error().is_some()
    }

    /// The reason this operation is unsupported, or `None` when it is.
    pub fn unsupported_error(&self) -> Option<Error> {
        match self {
            #[cfg(feature = "rfc9173")]
            Self::AES_GCM(operation) => operation
                .is_unsupported()
                .then_some(Error::UnsupportedOperation),
            Self::Unrecognised(id, ..) => Some(Error::UnrecognisedContext(*id)),
        }
    }

    /// Returns `true` if a change to the primary block's bytes invalidates this
    /// operation, as under RFC 9173's default scope.
    ///
    /// An unrecognised context counts as including it.
    pub fn scope_includes_primary(&self) -> bool {
        match self {
            #[cfg(feature = "rfc9173")]
            Self::AES_GCM(operation) => operation.scope_includes_primary(),
            Self::Unrecognised(..) => true,
        }
    }

    /// Returns `true` if several targets can share this operation's context
    /// parameters, and so one BCB.
    ///
    /// False for BCB-AES-GCM, whose IV lives in the parameters.
    pub fn can_share(&self) -> bool {
        match self {
            #[cfg(feature = "rfc9173")]
            Self::AES_GCM(_) => false,
            Self::Unrecognised(..) => false,
        }
    }

    #[allow(unused_variables)]
    pub fn decrypt<K>(
        &self,
        key_source: &K,
        args: OperationArgs,
    ) -> Result<zeroize::Zeroizing<Box<[u8]>>, Error>
    where
        K: key::KeySource + ?Sized,
    {
        // RFC 9172 §3.9 removes the CRC from every BCB target, and a BCB
        // cannot target the primary.
        if let Some((target_block, _)) = args.blocks.block(args.target)
            && !matches!(target_block.crc_type, crc::CrcType::None)
        {
            return Err(Error::CrcPresent);
        }

        match self {
            #[cfg(feature = "rfc9173")]
            Self::AES_GCM(op) => op.decrypt(key_source, args),
            Self::Unrecognised(id, ..) => Err(Error::UnrecognisedContext(*id)),
        }
    }

    /// The returned operation carries fresh per-context state, such as a new
    /// IV, beside the ciphertext.
    ///
    /// The key is looked up by the source EID.
    #[allow(unused_variables)]
    pub fn encrypt<K>(
        &self,
        key_source: &K,
        args: OperationArgs,
    ) -> Result<(Self, Box<[u8]>), Error>
    where
        K: key::KeySource + ?Sized,
    {
        // RFC 9172 §3.9 removes the CRC from every BCB target.
        if let Some((target_block, _)) = args.blocks.block(args.target)
            && !matches!(target_block.crc_type, crc::CrcType::None)
        {
            return Err(Error::CrcPresent);
        }

        match self {
            #[cfg(feature = "rfc9173")]
            Self::AES_GCM(op) => {
                let key = key_source
                    .key(args.bpsec_source, &[key::Operation::Encrypt])
                    .ok_or(Error::NoKey)?;
                let (new_op, ciphertext) = rfc9173::bcb_aes_gcm::Operation::encrypt(
                    key,
                    op.parameters.flags.clone(),
                    args,
                )?;
                Ok((Self::AES_GCM(new_op), ciphertext))
            }
            Self::Unrecognised(id, ..) => Err(Error::UnrecognisedContext(*id)),
        }
    }

    fn emit_context(&self, encoder: &mut Encoder, source: &eid::Eid) {
        match self {
            #[cfg(feature = "rfc9173")]
            Self::AES_GCM(o) => o.emit_context(encoder, source),
            Self::Unrecognised(id, o) => o.emit_context(encoder, source, *id),
        }
    }

    fn emit_result(&self, array: &mut Array) {
        match self {
            #[cfg(feature = "rfc9173")]
            Self::AES_GCM(o) => o.emit_result(array),
            Self::Unrecognised(_, o) => o.emit_result(array),
        }
    }
}

/// The BCB operations sharing a security source.
///
/// Never empty, which `to_cbor` relies on, so only the parser and `Encryptor`
/// build one.
#[derive(Debug)]
pub struct OperationSet {
    pub(crate) source: eid::Eid,
    pub(crate) operations: HashMap<u64, Operation>,
}

impl OperationSet {
    #[inline]
    pub fn source(&self) -> &eid::Eid {
        &self.source
    }

    /// The operations in this set, keyed by target block number.
    #[inline]
    pub fn operations(&self) -> &HashMap<u64, Operation> {
        &self.operations
    }

    pub fn is_unsupported(&self) -> bool {
        self.operations.values().any(|op| op.is_unsupported())
    }

    /// The first unsupported operation's [`Operation::unsupported_error`], or
    /// `None`.
    pub fn unsupported_error(&self) -> Option<Error> {
        self.operations
            .values()
            .find_map(|op| op.unsupported_error())
    }

    /// Returns `true` if this BCB's context lets targets share its parameters.
    pub fn can_share(&self) -> bool {
        // Every operation in a set shares the context, so any one answers.
        self.operations
            .values()
            .next()
            .is_some_and(|op| op.can_share())
    }

    /// Checks this BCB against the bundle's blocks (RFC 9172 §3.6, §3.7): no
    /// delete-block-on-failure flag, every target exists, none is the primary
    /// or a security block, a payload target has must-replicate, and none is
    /// under another BCB.
    ///
    /// Inspection only: the caller stamps coverage on success.
    ///
    /// # Panics
    ///
    /// Panics if `bcb_block_number` is not in `blocks`.
    pub fn check<'a, B>(&self, bcb_block_number: u64, blocks: &'a B) -> Result<(), Error>
    where
        B: Reader<'a> + ?Sized,
    {
        let bcb_block = blocks
            .block_header(bcb_block_number)
            .expect("OperationSet::check called with a bcb_block_number not in the block set");
        if bcb_block.flags.delete_block_on_failure {
            return Err(Error::BCBDeleteFlag);
        }
        let must_replicate = bcb_block.flags.must_replicate;

        for &target_number in self.operations.keys() {
            let target_block = blocks
                .block_header(target_number)
                .ok_or(Error::MissingSecurityTarget)?;
            match target_block.block_type {
                block::Type::Primary | block::Type::BlockSecurity => {
                    return Err(Error::InvalidBCBTarget);
                }
                block::Type::Payload if !must_replicate => {
                    return Err(Error::BCBMustReplicate);
                }
                _ => {}
            }
            if matches!(target_block.bcb, Some(n) if n != bcb_block_number) {
                return Err(Error::DuplicateOpTarget);
            }
        }
        Ok(())
    }
}

impl ToCbor for OperationSet {
    type Result = ();

    fn to_cbor(&self, encoder: &mut Encoder) -> Self::Result {
        // Unzipped in one pass, so the targets and the results keep one order.
        let (targets, operations): (SmallVec<[&u64; 4]>, SmallVec<[&Operation; 4]>) =
            self.operations.iter().unzip();

        encoder.emit(targets.as_slice());

        operations
            .first()
            .expect("OperationSet must contain at least one operation")
            .emit_context(encoder, &self.source);

        encoder.emit_array(Some(operations.len()), |a| {
            for op in operations {
                op.emit_result(a);
            }
        });
    }
}

impl FromCbor for OperationSet {
    type Error = Error;

    fn from_cbor(data: &[u8]) -> Result<(Self, bool, usize), Self::Error> {
        // The ASB and context parsers are strict-canonical, so the value is
        // canonical by construction.
        let (asb, len) = parse::<(parse::AbstractSyntaxBlock, usize)>(data)?;

        #[allow(unreachable_patterns)]
        match asb.context {
            #[cfg(feature = "rfc9173")]
            Context::BCB_AES_GCM => rfc9173::bcb_aes_gcm::parse(asb, data)
                .map(|(source, operations)| (OperationSet { source, operations }, true, len)),
            Context::Unrecognised(id) => {
                parse::UnknownOperation::parse(asb, data).map(|(source, operations)| {
                    (
                        OperationSet {
                            source,
                            operations: operations
                                .into_iter()
                                .map(|(t, o)| (t, Operation::Unrecognised(id, o)))
                                .collect(),
                        },
                        true,
                        len,
                    )
                })
            }
            c => Err(Error::InvalidContext(c)),
        }
    }
}
