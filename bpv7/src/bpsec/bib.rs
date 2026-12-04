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
/// A parsed BIB (Block Integrity Block) security operation.
#[allow(clippy::upper_case_acronyms)]
#[allow(non_camel_case_types)]
#[derive(Debug)]
pub enum Operation {
    /// HMAC-SHA2 integrity operation (RFC 9173).
    #[cfg(feature = "rfc9173")]
    HMAC_SHA2(rfc9173::bib_hmac_sha2::Operation),
    /// An unrecognised security context (context ID, raw parameters/results).
    Unrecognised(u64, parse::UnknownOperation),
}

/// Arguments passed to a BIB verification operation.
pub struct OperationArgs<'a> {
    pub bpsec_source: &'a eid::Eid,
    /// The block number of the block being verified.
    pub target: u64,
    /// The block number of the BIB itself.
    pub source: u64,
    /// The bundle's blocks, for the AAD lookups.
    pub blocks: &'a dyn Reader<'a>,
}

/// An incremental verifier for one BIB operation.
///
/// [`Operation::verify`] is the resident-target wrapper over it, and the
/// streaming ingress drain feeds it the payload segment by segment.
///
/// It owns its state, so it is `Send`. A context carries only the derived
/// state, never a raw key, and resolves key material inside `begin_verify`.
#[allow(clippy::upper_case_acronyms)]
#[allow(non_camel_case_types)]
#[must_use = "an unfinished verifier is an unchecked integrity statement — call finish()"]
pub enum Verifier {
    /// HMAC-SHA2 incremental verification (RFC 9173).
    #[cfg(feature = "rfc9173")]
    HMAC_SHA2(rfc9173::bib_hmac_sha2::Verifier),
}

impl Verifier {
    /// Absorbs the next run of the target's block-type-specific data.
    #[cfg_attr(not(feature = "rfc9173"), allow(unused_variables))]
    pub fn update(&mut self, bytes: &[u8]) {
        // Matched by place: with no context compiled in, the empty enum's
        // place needs no arms, where a reference still would.
        match *self {
            #[cfg(feature = "rfc9173")]
            Self::HMAC_SHA2(ref mut v) => v.update(bytes),
        }
    }

    /// Fails with [`Error::IntegrityCheckFailed`] on a tag mismatch.
    pub fn finish(self) -> Result<(), Error> {
        match self {
            #[cfg(feature = "rfc9173")]
            Self::HMAC_SHA2(v) => v.finish(),
        }
    }
}

impl Operation {
    pub fn is_unsupported(&self) -> bool {
        self.unsupported_error().is_some()
    }

    /// The reason this operation is unsupported, or `None` when it is.
    pub fn unsupported_error(&self) -> Option<Error> {
        match self {
            #[cfg(feature = "rfc9173")]
            Self::HMAC_SHA2(operation) => operation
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
            Self::HMAC_SHA2(operation) => operation.scope_includes_primary(),
            Self::Unrecognised(..) => true,
        }
    }

    /// For a target streamed through [`Verifier::update`].
    ///
    /// Crate-internal, as the streamed IPPT frames raw data, which is wrong for
    /// the primary block.
    #[cfg_attr(not(feature = "rfc9173"), allow(unused_variables))]
    pub(crate) fn begin_verify<K>(
        &self,
        key_source: &K,
        args: &OperationArgs,
    ) -> Result<Verifier, Error>
    where
        K: key::KeySource + ?Sized,
    {
        // RFC 9172 §3.8 removes the CRC from every target but the primary.
        if args.target != 0
            && let Some(target_block) = args.blocks.block_header(args.target)
            && !matches!(target_block.crc_type, crc::CrcType::None)
        {
            return Err(Error::CrcPresent);
        }

        match self {
            #[cfg(feature = "rfc9173")]
            Self::HMAC_SHA2(o) => o.begin_verify(key_source, args).map(Verifier::HMAC_SHA2),
            Self::Unrecognised(id, ..) => Err(Error::UnrecognisedContext(*id)),
        }
    }

    /// Requires a resident target.
    ///
    /// [`Error::NoKey`] is the caller's policy skip.
    #[cfg_attr(not(feature = "rfc9173"), allow(unused_variables))]
    pub fn verify<K>(&self, key_source: &K, args: OperationArgs) -> Result<(), Error>
    where
        K: key::KeySource + ?Sized,
    {
        // RFC 9172 §3.8 removes the CRC from every target but the primary.
        if args.target != 0
            && let Some(target_block) = args.blocks.block_header(args.target)
            && !matches!(target_block.crc_type, crc::CrcType::None)
        {
            return Err(Error::CrcPresent);
        }

        match self {
            #[cfg(feature = "rfc9173")]
            Self::HMAC_SHA2(o) => o.verify(key_source, &args),
            Self::Unrecognised(id, ..) => Err(Error::UnrecognisedContext(*id)),
        }
    }

    fn emit_context(&self, encoder: &mut Encoder, source: &eid::Eid) {
        match self {
            #[cfg(feature = "rfc9173")]
            Self::HMAC_SHA2(o) => o.emit_context(encoder, source),
            Self::Unrecognised(id, o) => o.emit_context(encoder, source, *id),
        }
    }

    fn emit_result(&self, array: &mut Array) {
        match self {
            #[cfg(feature = "rfc9173")]
            Self::HMAC_SHA2(o) => o.emit_result(array),
            Self::Unrecognised(_, o) => o.emit_result(array),
        }
    }
}

/// The BIB operations sharing a security source.
///
/// Never empty, which `to_cbor` relies on, so only the parser and `Signer`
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

    /// Checks this BIB against the bundle's blocks: every target exists (RFC
    /// 9172 §3.6) and is not a security block (§3.9), none is under another BIB
    /// (§2.6), and a BCB-encrypted target needs this BIB encrypted too (§3.9).
    ///
    /// Inspection only: the caller stamps coverage on success.
    ///
    /// # Panics
    ///
    /// Panics if `bib_block_number` is not in `blocks`.
    pub fn check<'a, B>(&self, bib_block_number: u64, blocks: &'a B) -> Result<(), Error>
    where
        B: Reader<'a> + ?Sized,
    {
        let bib_bcb = blocks
            .block_header(bib_block_number)
            .expect("OperationSet::check called with a bib_block_number not in the block set")
            .bcb;

        for &target_number in self.operations.keys() {
            let target_block = blocks
                .block_header(target_number)
                .ok_or(Error::MissingSecurityTarget)?;
            if matches!(
                target_block.block_type,
                block::Type::BlockSecurity | block::Type::BlockIntegrity
            ) {
                return Err(Error::InvalidBIBTarget);
            }
            if matches!(target_block.bib, block::BibCoverage::Some(n) if n != bib_block_number) {
                return Err(Error::DuplicateOpTarget);
            }
            if target_block.bcb.is_some() && bib_bcb.is_none() {
                return Err(Error::BIBMustBeEncrypted);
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
            Context::BIB_HMAC_SHA2 => rfc9173::bib_hmac_sha2::parse(asb, data)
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
