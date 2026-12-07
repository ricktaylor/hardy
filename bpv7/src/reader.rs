//! Read access to a bundle's blocks by number: the [`Reader`] trait and
//! [`PlainReader`] over an in-memory bundle.

use hardy_cbor::decode::{Error as CborError, FromCbor, parse_exact};

use crate::{
    Error, HashMap,
    block::{Block, Payload},
};

/// The outcome of asking a [`Reader`] for a block's payload.
///
/// The unavailable states are kept apart, as a caller's correct response
/// differs for each.
#[derive(Debug)]
pub enum Availability<'a> {
    Available(Payload<'a>),
    /// The block's extents lie outside the resident bytes.
    NotResident,
    /// The block is BCB-covered and no usable key is held.
    NoKey,
    /// The block is BCB-covered and its ciphertext did not authenticate, or its
    /// context is unsupported.
    ///
    /// Not by itself evidence of tampering.
    NotDecryptable,
}

impl<'a> Availability<'a> {
    /// The payload when [`Available`](Self::Available), otherwise `None`, for
    /// callers to whom every unavailable state means the same.
    pub fn available(self) -> Option<Payload<'a>> {
        match self {
            Availability::Available(payload) => Some(payload),
            _ => None,
        }
    }
}

/// Read access to a bundle's blocks — headers and payloads — by block number.
pub trait Reader<'a> {
    fn block(&'a self, block_number: u64) -> Option<(&'a Block, Availability<'a>)>;

    /// Implementations override it when the header is cheaper than the
    /// payload.
    fn block_header(&'a self, block_number: u64) -> Option<&'a Block> {
        self.block(block_number).map(|(block, _)| block)
    }
}

/// Decoding conveniences over any [`Reader`], blanket-implemented.
///
/// Separate so [`Reader`] stays object-safe.
pub trait ReaderExt<'a>: Reader<'a> {
    /// Decodes a block's whole payload into `T`, the [`Reader`] analogue of
    /// [`Block::extract`].
    ///
    /// `Ok(None)` when the block is absent or its payload unavailable in any
    /// way.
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

/// The [`Reader`] over a parsed bundle held in memory: each payload is the
/// raw wire body, with no decryption or staged rewrite.
#[derive(Clone, Copy, Debug)]
pub struct PlainReader<'a> {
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
