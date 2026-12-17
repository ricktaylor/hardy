//! Read access to a bundle's blocks by number.
//!
//! [`Reader`] is the crate's read abstraction over a bundle's blocks: block
//! headers and block payloads, looked up by block number. It is consumed by
//! the BPSec machinery (IPPT/AAD construction walks the target blocks of an
//! operation through a `Reader`) and by any caller that wants uniform block
//! access without caring how the bytes are held.
//!
//! Implementations differ in where the payload bytes come from:
//!
//! - [`PlainReader`] — the raw wire body of a parsed, wholly in-memory
//!   bundle; no decryption, no staged rewrites.
//! - [`Editor`](crate::editor::Editor) — the bundle as its staged
//!   (unmaterialised) edits leave it: a staged block's data, or a kept
//!   block's wire bytes; no decryption. Its headers keep their parsed
//!   coverage stamps;
//!   [`Editor::current_bundle`](crate::editor::Editor::current_bundle)
//!   re-stamps them.
//!
#![cfg_attr(
    feature = "bpsec",
    doc = "For BCB-covered payloads decrypted on demand, see \
           [`bpsec::DecryptingReader`](crate::bpsec::DecryptingReader), which composes a plain \
           reader — over the wire, or over an editor — with the BCB decrypt operation and memoises \
           the outcomes."
)]

use hardy_cbor::decode::{Error as CborError, FromCbor, parse_exact};

use crate::{
    Error, HashMap,
    block::{Block, Payload},
};

/// The outcome of asking a [`Reader`] for a block's payload.
///
/// A present block's payload can be unavailable for three distinct reasons,
/// and a caller's correct response differs for each — a non-resident block
/// can be read once its bytes arrive, one this node holds no key for is not
/// its to read, and one it tried and failed to decrypt has a cause worth
/// examining — so the states are never conflated into a bare `None`. This
/// is the *outcome* axis only: how available bytes are held (borrowed slice
/// vs owned decrypted buffer) remains [`Payload`]'s concern, wrapped in
/// [`Available`](Self::Available).
#[derive(Debug)]
pub enum Availability<'a> {
    /// The payload bytes are available.
    Available(Payload<'a>),
    /// The block's extents lie outside the resident bytes — the
    /// headers-only or streaming case.
    NotResident,
    /// The block is BCB-covered and no usable key is held.
    NoKey,
    /// The block is BCB-covered and this node cannot produce its plaintext
    /// despite trying: the ciphertext failed to authenticate, or the BCB's
    /// security context or parameters are ones this node does not support.
    /// Not by itself evidence of tampering.
    #[cfg_attr(
        feature = "bpsec",
        doc = "The owning accessors of [`DecryptingReader`](crate::bpsec::DecryptingReader) report \
               the cause."
    )]
    NotDecryptable,
}

impl<'a> Availability<'a> {
    /// The payload when [`Available`](Self::Available), otherwise `None`.
    ///
    /// For callers to whom every unavailable state means the same thing —
    /// IPPT construction treats them all as a missing security target.
    /// Callers that respond differently per state match the enum instead.
    pub fn available(self) -> Option<Payload<'a>> {
        match self {
            Availability::Available(payload) => Some(payload),
            _ => None,
        }
    }
}

/// Read access to a bundle's blocks — headers and payloads — by block number.
pub trait Reader<'a> {
    /// Returns the block and its payload's [`Availability`] for the given
    /// block number, or `None` if the bundle has no such block.
    fn block(&'a self, block_number: u64) -> Option<(&'a Block, Availability<'a>)>;

    /// Returns just the block header for the given block number, or `None`
    /// if absent — for callers (e.g. per-OperationSet structural
    /// validation) that need only the header fields, not the payload. The
    /// default delegates to [`block`](Reader::block); impls override it
    /// when they can resolve the header without computing the payload.
    fn block_header(&'a self, block_number: u64) -> Option<&'a Block> {
        self.block(block_number).map(|(block, _)| block)
    }
}

/// Decoding conveniences over any [`Reader`], blanket-implemented.
///
/// A separate trait because a generic method would make [`Reader`] itself
/// unusable as a trait object, and the BPSec machinery holds readers as
/// `&dyn Reader`.
pub trait ReaderExt<'a>: Reader<'a> {
    /// CBOR-decodes a block's payload into `T`, requiring the whole
    /// payload to be consumed: the [`Reader`] analogue of
    /// [`Block::extract`], reading through whichever payload source the
    /// reader provides.
    ///
    /// `Ok(None)` when the block is absent or its payload is in any
    /// unavailable [`Availability`] state — callers that respond
    /// differently per state use [`Reader::block`] directly. `Err` means
    /// the payload was available but did not decode as a `T`.
    fn extract<T>(&'a self, block_number: u64) -> Result<Option<T>, Error>
    where
        T: FromCbor,
        T::Error: From<CborError>,
        Error: From<T::Error>,
    {
        let Some((_, availability)) = self.block(block_number) else {
            return Ok(None);
        };
        match availability.available() {
            Some(payload) => Ok(Some(parse_exact::<T>(payload.as_ref())?)),
            None => Ok(None),
        }
    }
}

impl<'a, R: Reader<'a> + ?Sized> ReaderExt<'a> for R {}

/// The canonical [`Reader`] over a parsed bundle held wholly in memory:
/// a blocks map plus the contiguous bundle bytes the offsets index into.
/// Each block's payload is the raw wire body ([`Block::payload`]) —
/// no decryption, no staged rewrites. BPSec operations read their
/// targets through it for IPPT/AAD construction, and it is the Reader to
/// use for any in-memory bundle that needs no decryption.
#[derive(Clone, Copy, Debug)]
pub struct PlainReader<'a> {
    /// The bundle's blocks, keyed by block number (e.g. `Bundle::blocks`).
    pub blocks: &'a HashMap<u64, Block>,
    /// The complete, contiguous bundle byte stream the offsets index into.
    pub source_data: &'a [u8],
}

impl<'a> Reader<'a> for PlainReader<'a> {
    fn block(&'a self, block_number: u64) -> Option<(&'a Block, Availability<'a>)> {
        let block = self.blocks.get(&block_number)?;
        Some((
            block,
            block
                .payload(self.source_data)
                .map(Payload::Borrowed)
                .map_or(Availability::NotResident, Availability::Available),
        ))
    }

    fn block_header(&'a self, block_number: u64) -> Option<&'a Block> {
        self.blocks.get(&block_number)
    }
}
