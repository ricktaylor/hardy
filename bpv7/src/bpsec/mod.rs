use alloc::boxed::Box;
use core::{cell::OnceCell, ops::ControlFlow};

use hardy_cbor::{
    decode::FromCbor,
    encode::{Encoder, ToCbor},
};
use zeroize::Zeroizing;
/// Block Confidentiality Block (BCB) types and operations (RFC 9172 §3.7).
pub mod bcb;
/// Block Integrity Block (BIB) types and operations (RFC 9172 §3.6).
pub mod bib;
/// Cryptographic key types and key source abstraction for BPSec operations.
pub mod key;

/// Key-aware editing over [`crate::editor::Editor`].
pub mod edit;

mod error;
pub use self::error::Error;

mod parse;

/// RFC 9173 default security contexts (BIB-HMAC-SHA2 and BCB-AES-GCM).
#[cfg(feature = "rfc9173")]
pub mod rfc9173;

/// The BCB-adding API.
///
/// Always compiled, with no usable context unless a security context feature is
/// on.
#[cfg(feature = "bpsec")]
pub mod encryptor;
/// The BIB-adding API, on the same terms as [`encryptor`].
#[cfg(feature = "bpsec")]
pub mod signer;

// This module's own `Error` takes the bare name, so the crate's is qualified.
use crate::{
    HashMap, block, bundle,
    error::CaptureFieldErr,
    reader::{Availability, PlainReader, Reader},
};

/// A key source with no keys, for bundles that need no decryption.
pub fn no_keys(_bundle: &bundle::Bundle, _data: &[u8]) -> Box<dyn key::KeySource> {
    Box::new(key::KeySet::EMPTY)
}

/// BPSec security context identifier (RFC 9172 Section 3.4).
#[derive(Debug, Clone, Copy)]
#[allow(clippy::upper_case_acronyms)]
#[allow(non_camel_case_types)]
pub enum Context {
    /// BIB-HMAC-SHA2 integrity context (RFC 9173 Section 3).
    #[cfg(feature = "rfc9173")]
    BIB_HMAC_SHA2,
    /// BCB-AES-GCM confidentiality context (RFC 9173 Section 4).
    #[cfg(feature = "rfc9173")]
    BCB_AES_GCM,
    /// A security context ID not recognized by this implementation.
    Unrecognised(u64),
}

impl ToCbor for Context {
    type Result = ();

    fn to_cbor(&self, encoder: &mut Encoder) -> Self::Result {
        encoder.emit(match self {
            #[cfg(feature = "rfc9173")]
            Self::BIB_HMAC_SHA2 => &1,
            #[cfg(feature = "rfc9173")]
            Self::BCB_AES_GCM => &2,
            Self::Unrecognised(v) => v,
        })
    }
}

impl FromCbor for Context {
    type Error = Error;

    fn from_cbor(data: &[u8]) -> Result<(Self, bool, usize), Self::Error> {
        let (value, len) = crate::error::parse_canonical::<u64, _>(data, Error::NotCanonical)?;
        Ok((
            match value {
                #[cfg(feature = "rfc9173")]
                1 => Self::BIB_HMAC_SHA2,
                #[cfg(feature = "rfc9173")]
                2 => Self::BCB_AES_GCM,
                value => Self::Unrecognised(value),
            },
            true,
            len,
        ))
    }
}

enum Decrypt {
    Plain(Zeroizing<Box<[u8]>>),
    NoKey,
    Failed,
}

/// A [`Reader`] that decrypts BCB-covered blocks on demand and memoises each
/// outcome for its lifetime, zeroizing cached plaintext on drop.
///
/// The [`Reader`] impl lends: payloads borrow from the wire or the cache.
/// [`block_data`](Self::block_data) and
/// [`into_block_data`](Self::into_block_data) give: plaintext comes back
/// owned and a failure as a typed error with its cause. The `blocks` and
/// `bcb_ops` given to [`new`](Self::new) must come from one parse of
/// `source_data`; a mismatch panics in the [`Reader`] impl and is
/// `Err(Altered)` from the give doors. Memoisation is unsynchronised, so the
/// reader is not `Sync`.
pub struct DecryptingReader<'a> {
    blocks: &'a HashMap<u64, block::Block>,
    source_data: &'a [u8],
    bcb_ops: &'a HashMap<u64, bcb::OperationSet>,
    keys: &'a dyn key::KeySource,
    cache: HashMap<u64, OnceCell<Decrypt>>,
}

impl<'a> DecryptingReader<'a> {
    /// Builds a reader over one parse's blocks, bytes and BCB operation sets,
    /// with a key source.
    pub fn new(
        blocks: &'a HashMap<u64, block::Block>,
        source_data: &'a [u8],
        bcb_ops: &'a HashMap<u64, bcb::OperationSet>,
        keys: &'a dyn key::KeySource,
    ) -> Self {
        Self {
            blocks,
            source_data,
            bcb_ops,
            keys,
            cache: blocks
                .iter()
                .filter(|(_, block)| block.bcb.is_some())
                .map(|(number, _)| (*number, OnceCell::new()))
                .collect(),
        }
    }

    /// Compared in `u64`: a block past `usize::MAX` on a 32-bit target is
    /// equally non-resident.
    fn is_resident(&self, block: &block::Block) -> bool {
        block.payload_range().end <= self.source_data.len() as u64
    }

    fn decrypt_target(
        &self,
        block_number: u64,
        bcb_num: u64,
    ) -> Result<Zeroizing<Box<[u8]>>, crate::Error> {
        let opset = self.bcb_ops.get(&bcb_num).ok_or(crate::Error::Altered)?;
        let op = opset
            .operations
            .get(&block_number)
            .ok_or(crate::Error::Altered)?;
        op.decrypt(
            self.keys,
            bcb::OperationArgs {
                bpsec_source: &opset.source,
                target: block_number,
                source: bcb_num,
                blocks: &PlainReader {
                    blocks: self.blocks,
                    source_data: self.source_data,
                },
            },
        )
        .map_err(crate::Error::InvalidBPSec)
    }

    /// `Break` carries the finished answer for a non-resident or uncovered
    /// block, `Continue` the covering BCB.
    fn wire_or_covering_bcb(
        &self,
        block_number: u64,
    ) -> Result<ControlFlow<Option<block::Payload<'a>>, u64>, crate::Error> {
        let target = self
            .blocks
            .get(&block_number)
            .ok_or(crate::Error::MissingBlock(block_number))?;
        if !self.is_resident(target) {
            return Ok(ControlFlow::Break(None));
        }
        match target.bcb {
            Some(bcb_num) => Ok(ControlFlow::Continue(bcb_num)),
            None => target
                .payload(self.source_data)
                .map(|payload| ControlFlow::Break(Some(block::Payload::Borrowed(payload))))
                .ok_or(crate::Error::Altered),
        }
    }

    /// Block `block_number`'s plaintext, owned, so it can outlive the reader's
    /// borrows.
    ///
    /// `Ok(None)` for a block whose extents lie beyond the resident bytes. A
    /// cached failure re-runs the decrypt, so the error carries the exact
    /// cause.
    ///
    /// # Errors
    ///
    /// [`MissingBlock`](crate::Error::MissingBlock) for a block not in the
    /// bundle; [`InvalidBPSec`](crate::Error::InvalidBPSec) for a covered
    /// block with no usable key or a failed decrypt;
    /// [`Altered`](crate::Error::Altered) when the coverage index and
    /// `bcb_ops` disagree.
    pub fn block_data(
        &self,
        block_number: u64,
    ) -> Result<Option<block::Payload<'a>>, crate::Error> {
        let bcb_num = match self.wire_or_covering_bcb(block_number)? {
            ControlFlow::Break(answer) => return Ok(answer),
            ControlFlow::Continue(bcb_num) => bcb_num,
        };

        let cell = self
            .cache
            .get(&block_number)
            .expect("the decrypt cache indexes every covered block");
        match cell.get() {
            Some(Decrypt::Plain(plaintext)) => {
                Ok(Some(block::Payload::Decrypted(plaintext.clone())))
            }
            Some(Decrypt::NoKey) => Err(crate::Error::InvalidBPSec(Error::NoKey)),
            // A cached failure re-runs: the repeat is deterministic and yields
            // the exact cause.
            Some(Decrypt::Failed) | None => match self.decrypt_target(block_number, bcb_num) {
                Ok(plaintext) => {
                    let payload = block::Payload::Decrypted(plaintext.clone());
                    let _ = cell.set(Decrypt::Plain(plaintext));
                    Ok(Some(payload))
                }
                Err(e) => {
                    match &e {
                        crate::Error::InvalidBPSec(Error::NoKey) => {
                            let _ = cell.set(Decrypt::NoKey);
                        }
                        // A structural mismatch is a precondition violation,
                        // never cached.
                        crate::Error::Altered => {}
                        _ => {
                            let _ = cell.set(Decrypt::Failed);
                        }
                    }
                    Err(e)
                }
            },
        }
    }

    /// The one-shot form of [`block_data`](Self::block_data): the plaintext
    /// moves out instead of being cloned.
    pub fn into_block_data(
        mut self,
        block_number: u64,
    ) -> Result<Option<block::Payload<'a>>, crate::Error> {
        let bcb_num = match self.wire_or_covering_bcb(block_number)? {
            ControlFlow::Break(answer) => return Ok(answer),
            ControlFlow::Continue(bcb_num) => bcb_num,
        };

        match self
            .cache
            .remove(&block_number)
            .and_then(OnceCell::into_inner)
        {
            Some(Decrypt::Plain(plaintext)) => Ok(Some(block::Payload::Decrypted(plaintext))),
            Some(Decrypt::NoKey) => Err(crate::Error::InvalidBPSec(Error::NoKey)),
            Some(Decrypt::Failed) | None => self
                .decrypt_target(block_number, bcb_num)
                .map(|plaintext| Some(block::Payload::Decrypted(plaintext))),
        }
    }
}

impl<'a> Reader<'a> for DecryptingReader<'a> {
    /// # Panics
    ///
    /// Panics when a block's coverage index names a BCB absent from `bcb_ops`
    /// or with no operation for the block: mismatched parse products, which
    /// this infallible door cannot report.
    fn block(&'a self, block_number: u64) -> Option<(&'a block::Block, Availability<'a>)> {
        let block = self.blocks.get(&block_number)?;
        if !self.is_resident(block) {
            return Some((block, Availability::NotResident));
        }
        let Some(bcb_num) = block.bcb else {
            return Some((
                block,
                block
                    .payload(self.source_data)
                    .map(block::Payload::Borrowed)
                    .map_or(Availability::NotResident, Availability::Available),
            ));
        };

        let outcome = self
            .cache
            .get(&block_number)
            .expect("the decrypt cache indexes every covered block")
            .get_or_init(|| match self.decrypt_target(block_number, bcb_num) {
                Ok(plaintext) => Decrypt::Plain(plaintext),
                Err(crate::Error::InvalidBPSec(Error::NoKey)) => Decrypt::NoKey,
                Err(crate::Error::Altered) => panic!(
                    "block {block_number} is marked BCB-covered but bcb_ops has no operation for it — blocks and bcb_ops are not products of the same parse"
                ),
                Err(_) => Decrypt::Failed,
            });
        Some((
            block,
            match outcome {
                Decrypt::Plain(plaintext) => {
                    Availability::Available(block::Payload::Borrowed(plaintext))
                }
                Decrypt::NoKey => Availability::NoKey,
                Decrypt::Failed => Availability::NotDecryptable,
            },
        ))
    }

    fn block_header(&'a self, block_number: u64) -> Option<&'a block::Block> {
        self.blocks.get(&block_number)
    }
}
