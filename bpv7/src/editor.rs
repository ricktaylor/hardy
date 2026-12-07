use alloc::{borrow::Cow, boxed::Box, vec::Vec};
use core::{cmp::Reverse, ops::Range, time::Duration};

use bytes::Bytes;
use hardy_cbor::{decode::parse_exact, encode::emit};
use thiserror::Error;

// Both flag sets are in play here: the bundle's in the primary block, the
// block's in each extension block.
use crate::{
    HashMap, HashSet,
    block::{BibCoverage, Block, Flags as BlockFlags, Payload, Type},
    bpsec::{self, bcb, bib},
    builder,
    bundle::{Bundle, Flags as BundleFlags, FragmentInfo},
    crc::CrcType,
    creation_timestamp::CreationTimestamp,
    eid::Eid,
    primary_block::PrimaryBlock,
    reader::{Availability, Reader},
};

/// Errors that can occur when editing a bundle.
#[derive(Debug, Error)]
pub enum Error {
    /// The bundle already holds a block of this type, which may appear once.
    #[error("attempt to add duplicate block of type {0:?}")]
    IllegalDuplicate(Type),

    /// Every block number is in use, so no further block can be added.
    #[error("no more available block numbers")]
    OutOfBlockNumbers,

    /// The primary block is not edited as a block, as its fields have setters.
    #[error("cannot edit the primary block")]
    PrimaryBlock,

    /// The payload block cannot be removed: every bundle has one.
    #[error("cannot remove the payload block")]
    PayloadBlock,

    /// The bundle has no block with this number.
    #[error("no such block number {0}")]
    NoSuchBlock(u64),

    /// The block's BIB is itself encrypted, so an edit would break it unseen.
    #[error("block {0} is protected by an encrypted BIB; use remove_integrity() first")]
    BibIsEncrypted(u64),

    /// A BIB covers the primary block, which an edit would break.
    #[error("primary block is protected by a BIB; use remove_integrity(0) first")]
    PrimaryBlockHasBib,

    /// A security block's operation scope includes the primary block, as
    /// RFC 9173's default scope does.
    #[error("security block {0} has an operation whose scope includes the primary block")]
    PrimaryInSecurityScope(u64),

    /// The BIB named here targets the block being decrypted and cannot
    /// itself be decrypted, so leaving it would break RFC 9172 §3.8.
    #[error(
        "cannot decrypt BIB {0} that targets the decrypted block; this would violate RFC 9172 §3.8"
    )]
    CannotDecryptRelatedBib(u64),

    /// Security blocks are added and removed by the BPSec `Signer` and
    /// `Encryptor`, not by the editor.
    #[error("security blocks (BIB/BCB) must be managed via Signer/Encryptor, not the Editor")]
    SecurityBlock,

    /// A block carries `report_on_failure` on a bundle whose primary forbids
    /// it (RFC 9171 §4.2.3-4/-5).
    #[error("block {0} requests report_on_failure, which the bundle forbids")]
    ReportOnFailureForbidden(u64),

    /// Re-encoding the edited bundle failed.
    #[error(transparent)]
    Builder(#[from] builder::Error),
}

impl From<bpsec::Error> for Error {
    fn from(e: bpsec::Error) -> Self {
        Error::Builder(builder::Error::InternalError(e.into()))
    }
}

impl From<crate::Error> for Error {
    fn from(e: crate::Error) -> Self {
        Error::Builder(builder::Error::InternalError(e))
    }
}

#[derive(Debug)]
pub enum Chunk {
    Unchanged(Range<usize>),
    New(Box<[u8]>),
}

impl Chunk {
    fn len(&self) -> usize {
        match self {
            Chunk::Unchanged(range) => range.len(),
            Chunk::New(data) => data.len(),
        }
    }

    /// Flattens chunks into one buffer wrapped in a CBOR indefinite-length
    /// array.
    ///
    /// # Panics
    ///
    /// Panics if an `Unchanged` extent lies outside `source`.
    pub fn flatten(chunks: Vec<Self>, source: &[u8]) -> Box<[u8]> {
        let total_len = 2 + chunks.iter().map(|c| c.len()).sum::<usize>();
        let mut result = Vec::with_capacity(total_len);
        result.push(0x9F);
        for c in chunks {
            match c {
                Chunk::Unchanged(extent) => {
                    result.extend_from_slice(
                        source
                            .get(extent)
                            .expect("Chunk::Unchanged extent out of bounds of the source buffer"),
                    );
                }
                Chunk::New(items) => {
                    result.extend(items);
                }
            }
        }
        result.push(0xFF);
        debug_assert_eq!(result.len(), total_len);
        result.into()
    }

    /// Flattens into `source`'s own buffer when it is uniquely owned, else
    /// into a fresh one.
    pub fn flatten_bytes(chunks: Vec<Self>, source: Bytes) -> Bytes {
        match source.try_into_mut() {
            Ok(bm) => {
                // Both conversions are zero-copy: `try_into_mut` guarantees
                // `bm` owns its allocation.
                let mut vec: Vec<u8> = bm.into();
                Self::flatten_inplace(chunks, &mut vec);
                Bytes::from(vec)
            }
            Err(shared) => Bytes::from(Self::flatten(chunks, &shared)),
        }
    }

    /// Flattens into `source` itself, leaving in-place `Unchanged` ranges
    /// untouched.
    ///
    /// # Panics
    ///
    /// Panics if an `Unchanged` extent lies outside `source`.
    pub fn flatten_inplace(chunks: Vec<Self>, source: &mut Vec<u8>) {
        // A range shifting right needs a backward pass; one shifting left, a
        // forward pass.
        let mut content_len: usize = 0;
        let mut write_pos: usize = 1; // after 0x9F
        let mut shifts_right = false;
        let mut shifts_left = false;
        for chunk in &chunks {
            let len = chunk.len();
            if let Chunk::Unchanged(range) = chunk {
                debug_assert!(range.end <= source.len());
                if write_pos > range.start {
                    shifts_right = true;
                } else if write_pos < range.start {
                    shifts_left = true;
                }
            }
            content_len += len;
            write_pos += len;
        }

        // Ranges shifting both ways would overwrite bytes a single pass has
        // not yet copied.
        if shifts_right && shifts_left {
            *source = Self::flatten(chunks, source).into_vec();
            return;
        }
        let needs_backward = shifts_right;

        let total_len = 1 + content_len + 1;

        if total_len > source.len() {
            source.resize(total_len, 0);
        }

        source[0] = 0x9F;

        if needs_backward {
            let mut write_end = 1 + content_len;
            for chunk in chunks.iter().rev() {
                match chunk {
                    Chunk::Unchanged(range) => {
                        write_end -= range.len();
                        if range.start != write_end {
                            source.copy_within(range.clone(), write_end);
                        }
                    }
                    Chunk::New(data) => {
                        write_end -= data.len();
                        source[write_end..write_end + data.len()].copy_from_slice(data);
                    }
                }
            }
            debug_assert_eq!(write_end, 1);
        } else {
            let mut write_pos: usize = 1;
            for chunk in chunks {
                match chunk {
                    Chunk::Unchanged(range) => {
                        let len = range.len();
                        if range.start != write_pos {
                            source.copy_within(range, write_pos);
                        }
                        write_pos += len;
                    }
                    Chunk::New(data) => {
                        source[write_pos..write_pos + data.len()].copy_from_slice(&data);
                        write_pos += data.len();
                    }
                }
            }
            debug_assert_eq!(write_pos, 1 + content_len);
        }

        source[total_len - 1] = 0xFF;
        source.truncate(total_len);
    }

    fn assemble(
        primary: (u64, Chunk),
        extensions: Vec<(u64, Chunk)>,
        payload: (u64, Chunk),
        bundle: Option<&mut Bundle>,
    ) -> Vec<Chunk> {
        let mut unchanged: Vec<(u64, Range<usize>)> = Vec::with_capacity(extensions.len());
        let mut new_chunks: Vec<(u64, Box<[u8]>)> = Vec::with_capacity(extensions.len());

        for (block_number, chunk) in extensions {
            match chunk {
                Chunk::Unchanged(range) => unchanged.push((block_number, range)),
                Chunk::New(data) => new_chunks.push((block_number, data)),
            }
        }

        unchanged.sort_by_key(|(_, range)| range.start);

        // Largest first for best-fit gap filling; the block number breaks ties
        // deterministically.
        new_chunks.sort_by_key(|(bn, b)| (Reverse(b.len()), *bn));

        let mut ordered: Vec<(u64, Chunk)> = Vec::with_capacity(unchanged.len() + new_chunks.len());
        let mut prev_end: Option<usize> = None;

        for (block_number, range) in unchanged {
            if let Some(end) = prev_end {
                let gap_size = range.start.saturating_sub(end);
                if gap_size > 0
                    && let Some(idx) = new_chunks
                        .iter()
                        .position(|(_, data)| data.len() == gap_size)
                {
                    let (new_bn, new_data) = new_chunks.swap_remove(idx);
                    ordered.push((new_bn, Chunk::New(new_data)));
                }
            }
            prev_end = Some(range.end);
            ordered.push((block_number, Chunk::Unchanged(range)));
        }

        for (block_number, data) in new_chunks {
            ordered.push((block_number, Chunk::New(data)));
        }

        let mut assembled: Vec<(u64, Chunk)> = Vec::with_capacity(1 + ordered.len() + 1);
        assembled.push(primary);
        assembled.extend(ordered);
        assembled.push(payload);

        if let Some(bundle) = bundle {
            let mut offset: usize = 1; // 0x9F prefix
            for (block_number, chunk) in &assembled {
                let len = chunk.len();
                if let Some(block) = bundle.blocks.get_mut(block_number) {
                    block.extent = offset as u64..(offset + len) as u64;
                }
                offset += len;
            }
        }

        let mut result: Vec<Chunk> = Vec::with_capacity(assembled.len());
        for (_, chunk) in assembled {
            match (&mut result.last_mut(), &chunk) {
                (Some(Chunk::Unchanged(prev)), Chunk::Unchanged(next))
                    if prev.end == next.start =>
                {
                    prev.end = next.end;
                }
                _ => result.push(chunk),
            }
        }

        result
    }
}

/// An editor that rebuilds a bundle from the unmodified parts of its original
/// bytes plus the staged changes.
///
/// The primary-block setters refuse while a BIB targets the primary block or
/// a remaining operation's scope includes it, as RFC 9173's default scope
/// does; [`remove_integrity`](bpsec::edit::BPSecEditor::remove_integrity)
/// releases it. Stripping BPSec protection lives in [`bpsec::edit`].
pub struct Editor<'a> {
    original: &'a Bundle,
    source_data: &'a [u8],
    primary: Option<PrimaryBlock>,
    blocks: HashMap<u64, BlockTemplate<'a>>,
    bib_overrides: HashMap<u64, BibCoverage>,
    bcb_overrides: HashMap<u64, Option<u64>>,
}

enum BlockTemplate<'a> {
    Keep(Type),
    Update(builder::BlockTemplate<'a>),
    Insert(builder::BlockTemplate<'a>),
}

/// A builder for a new or replacement block in an [`Editor`].
pub struct BlockBuilder<'a> {
    editor: Editor<'a>,
    block_number: u64,
    is_new: bool,
    template: builder::BlockTemplate<'a>,
}

impl<'a> Editor<'a> {
    pub fn new(original: &'a Bundle, source_data: &'a [u8]) -> Self {
        Self {
            blocks: original
                .blocks
                .iter()
                .map(|(block_number, block)| (*block_number, BlockTemplate::Keep(block.block_type)))
                .collect(),
            source_data,
            original,
            primary: None,
            bib_overrides: HashMap::new(),
            bcb_overrides: HashMap::new(),
        }
    }

    fn primary_block(&mut self) -> Result<&mut PrimaryBlock, Error> {
        // Judged by current coverage, not the BIB's template: stripping
        // another target rewrites the BIB but leaves the primary under it.
        if self.primary_bib().is_some() {
            return Err(Error::PrimaryBlockHasBib);
        }
        if let Some(security_block) = self.primary_scoped_operation(&HashSet::new()) {
            return Err(Error::PrimaryInSecurityScope(security_block));
        }
        Ok(self.primary_block_unchecked())
    }

    fn primary_block_unchecked(&mut self) -> &mut PrimaryBlock {
        self.primary
            .get_or_insert_with(|| self.original.primary.clone())
    }

    /// An earlier strip leaves the block's own stamps stale, so the overrides
    /// win.
    fn current_coverage(&self, block_number: u64) -> Option<(BibCoverage, Option<u64>)> {
        let (block, _) = self.block(block_number)?;
        Some((
            self.bib_overrides
                .get(&block_number)
                .cloned()
                .unwrap_or_else(|| block.bib.clone()),
            self.bcb_overrides
                .get(&block_number)
                .copied()
                .unwrap_or(block.bcb),
        ))
    }

    pub(crate) fn primary_bib(&self) -> Option<u64> {
        let coverage = match self.bib_overrides.get(&0) {
            Some(coverage) => coverage,
            None => &self.original.blocks.get(&0)?.bib,
        };
        match coverage {
            BibCoverage::Some(bib_num) if self.blocks.contains_key(bib_num) => Some(*bib_num),
            _ => None,
        }
    }

    /// The lowest security block outside `removed` whose operation scope
    /// includes the primary block.
    ///
    /// An undecodable body counts, as an encrypted BIB's does.
    pub(crate) fn primary_scoped_operation(&self, removed: &HashSet<u64>) -> Option<u64> {
        let live = |target: &u64| *target != 0 && !removed.contains(target);
        self.blocks
            .keys()
            .copied()
            .filter(|n| !removed.contains(n))
            .filter(|&n| {
                let Some((block, payload)) = self.block(n) else {
                    return false;
                };
                match block.block_type {
                    Type::BlockIntegrity => payload
                        .and_then(|p| parse_exact::<bib::OperationSet>(p).ok())
                        .is_none_or(|opset| {
                            opset.operations.iter().any(|(target, operation)| {
                                live(target) && operation.scope_includes_primary()
                            })
                        }),
                    Type::BlockSecurity => payload
                        .and_then(|p| parse_exact::<bcb::OperationSet>(p).ok())
                        .is_none_or(|opset| {
                            opset.operations.iter().any(|(target, operation)| {
                                live(target) && operation.scope_includes_primary()
                            })
                        }),
                    _ => false,
                }
            })
            .min()
    }

    /// Canonicalized so an alias bit counts as the flag it encodes.
    ///
    /// Refuses while the primary block is under a BIB or an operation's scope
    /// (see [`Editor`]).
    #[allow(clippy::result_large_err)]
    pub fn with_bundle_flags(mut self, flags: BundleFlags) -> Result<Self, (Self, Error)> {
        match self.primary_block() {
            Ok(pb) => {
                pb.flags = flags.canonicalize();
                Ok(self)
            }
            Err(e) => Err((self, e)),
        }
    }

    /// Refuses while the primary block is under a BIB or an operation's scope
    /// (see [`Editor`]).
    #[allow(clippy::result_large_err)]
    pub fn with_bundle_crc_type(mut self, crc_type: CrcType) -> Result<Self, (Self, Error)> {
        match self.primary_block() {
            Ok(pb) => {
                pb.crc_type = crc_type;
                Ok(self)
            }
            Err(e) => Err((self, e)),
        }
    }

    /// Refuses while the primary block is under a BIB or an operation's scope
    /// (see [`Editor`]).
    #[allow(clippy::result_large_err)]
    pub fn with_timestamp(mut self, timestamp: CreationTimestamp) -> Result<Self, (Self, Error)> {
        match self.primary_block() {
            Ok(pb) => {
                pb.id.timestamp = timestamp;
                Ok(self)
            }
            Err(e) => Err((self, e)),
        }
    }

    /// Refuses while the primary block is under a BIB or an operation's scope
    /// (see [`Editor`]).
    #[allow(clippy::result_large_err)]
    pub fn with_source(mut self, source: Eid) -> Result<Self, (Self, Error)> {
        match self.primary_block() {
            Ok(pb) => {
                pb.id.source = source;
                Ok(self)
            }
            Err(e) => Err((self, e)),
        }
    }

    /// Refuses while the primary block is under a BIB or an operation's scope
    /// (see [`Editor`]).
    #[allow(clippy::result_large_err)]
    pub fn with_destination(mut self, destination: Eid) -> Result<Self, (Self, Error)> {
        match self.primary_block() {
            Ok(pb) => {
                pb.destination = destination;
                Ok(self)
            }
            Err(e) => Err((self, e)),
        }
    }

    /// Refuses while the primary block is under a BIB or an operation's scope
    /// (see [`Editor`]).
    #[allow(clippy::result_large_err)]
    pub fn with_report_to(mut self, report_to: Eid) -> Result<Self, (Self, Error)> {
        match self.primary_block() {
            Ok(pb) => {
                pb.report_to = report_to;
                Ok(self)
            }
            Err(e) => Err((self, e)),
        }
    }

    /// Refuses while the primary block is under a BIB or an operation's scope
    /// (see [`Editor`]).
    #[allow(clippy::result_large_err)]
    pub fn with_lifetime(mut self, lifetime: Duration) -> Result<Self, (Self, Error)> {
        match self.primary_block() {
            Ok(pb) => {
                pb.lifetime = lifetime.min(Duration::from_millis(u64::MAX));
                Ok(self)
            }
            Err(e) => Err((self, e)),
        }
    }

    /// Exempt from the security refusals, as no BIB or BCB is added to a
    /// fragment (RFC 9172 §5.2) and the fields belong to fragmentation (RFC
    /// 9171 §5.8).
    #[allow(clippy::result_large_err)]
    pub fn with_fragment_info(
        mut self,
        fragment_info: Option<FragmentInfo>,
    ) -> Result<Self, (Self, Error)> {
        self.primary_block_unchecked().id.fragment_info = fragment_info;
        Ok(self)
    }

    /// The block takes the next free block number.
    #[allow(clippy::result_large_err)]
    pub fn push_block(self, block_type: Type) -> Result<BlockBuilder<'a>, (Self, Error)> {
        // Canonicalized so an `Unrecognised` alias of a reserved code cannot
        // bypass the variant-matched refusals and singleton rules below.
        let block_type = block_type.canonicalize();
        match block_type {
            Type::Primary => {
                return Err((self, Error::PrimaryBlock));
            }
            Type::BlockIntegrity | Type::BlockSecurity => {
                return Err((self, Error::SecurityBlock));
            }
            Type::Payload | Type::BundleAge | Type::HopCount | Type::PreviousNode => {
                for template in self.blocks.values() {
                    match template {
                        BlockTemplate::Keep(t) if t == &block_type => {
                            return Err((self, Error::IllegalDuplicate(block_type)));
                        }
                        BlockTemplate::Insert(template) | BlockTemplate::Update(template)
                            if template.block.block_type == block_type =>
                        {
                            return Err((self, Error::IllegalDuplicate(block_type)));
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }

        self.alloc_block(block_type)
    }

    /// Allocates the next block number with no policy checks.
    #[allow(clippy::result_large_err)]
    pub(crate) fn alloc_block(self, block_type: Type) -> Result<BlockBuilder<'a>, (Self, Error)> {
        let mut block_number = 2u64;
        while self.blocks.contains_key(&block_number) {
            block_number = match block_number.checked_add(1) {
                Some(n) => n,
                None => return Err((self, Error::OutOfBlockNumbers)),
            };
        }
        Ok(BlockBuilder::new(self, block_number, block_type))
    }

    /// Replaces any block of the same type.
    ///
    /// Replacing a security target behaves like
    /// [`update_block`](Self::update_block): the block leaves its BIB and BCB
    /// target lists, and a BCB-covered one comes back with no data.
    #[allow(clippy::result_large_err)]
    pub fn insert_block(self, block_type: Type) -> Result<BlockBuilder<'a>, (Self, Error)> {
        let block_type = block_type.canonicalize();
        match block_type {
            Type::Primary => return Err((self, Error::PrimaryBlock)),
            Type::BlockIntegrity | Type::BlockSecurity => {
                return Err((self, Error::SecurityBlock));
            }
            _ => {}
        }

        if let Some((block_number, staged)) =
            self.blocks
                .iter()
                .find_map(|(block_number, template)| match template {
                    // Staged templates carry no live coverage; a kept wire
                    // block may.
                    BlockTemplate::Keep(t) if &block_type == t => Some((*block_number, None)),
                    BlockTemplate::Insert(template) if template.block.block_type == block_type => {
                        Some((*block_number, Some((true, template.clone()))))
                    }
                    BlockTemplate::Update(template) if template.block.block_type == block_type => {
                        Some((*block_number, Some((false, template.clone()))))
                    }
                    _ => None,
                })
        {
            return match staged {
                // Replace-by-type on a live wire block is an update: the
                // same coverage stripping and refusals apply.
                None => self.update_block(block_number),
                Some((is_new, template)) => Ok(BlockBuilder::reuse_template(
                    self,
                    block_number,
                    is_new,
                    template,
                )),
            };
        }

        self.alloc_block(block_type)
    }

    /// Strips the block from any BIB or BCB target list.
    ///
    /// A BCB-covered block comes back with no data, so the caller supplies it
    /// with [`with_data`](BlockBuilder::with_data).
    #[allow(clippy::result_large_err)]
    pub fn update_block(mut self, block_number: u64) -> Result<BlockBuilder<'a>, (Self, Error)> {
        let Some(block_type) = self.block(block_number).map(|(block, _)| block.block_type) else {
            return Err((self, Error::NoSuchBlock(block_number)));
        };
        match block_type {
            Type::Primary => {
                return Err((self, Error::PrimaryBlock));
            }
            Type::BlockIntegrity | Type::BlockSecurity => {
                return Err((self, Error::SecurityBlock));
            }
            _ => {}
        }
        let Some((bib, bcb)) = self.current_coverage(block_number) else {
            return Err((self, Error::NoSuchBlock(block_number)));
        };

        match bib {
            BibCoverage::Maybe => {
                return Err((self, bpsec::Error::MaybeHasBib(block_number).into()));
            }
            BibCoverage::Some(bib_num) => {
                if self
                    .current_coverage(bib_num)
                    .is_some_and(|(_, bcb)| bcb.is_some())
                {
                    return Err((self, Error::BibIsEncrypted(block_number)));
                }
                self = self.remove_from_bib_targets(block_number, bib_num)?;
            }
            BibCoverage::None => {}
        }

        if let Some(bcb_num) = bcb {
            self = self.remove_from_bcb_targets(block_number, bcb_num)?;
        }

        self.update_block_inner(block_number)
    }

    /// Records that `bib_block` covers `target_block`, so the rebuilt
    /// [`Bundle`] needs no reparse.
    pub(crate) fn set_bib_target(&mut self, target_block: u64, bib_block: u64) {
        self.bib_overrides
            .insert(target_block, BibCoverage::Some(bib_block));
    }

    #[cfg(feature = "bpsec")]
    pub(crate) fn set_bcb_target(&mut self, target_block: u64, bcb_block: u64) {
        self.bcb_overrides.insert(target_block, Some(bcb_block));
    }

    /// Replaces the primary with the CRC-stripped form RFC 9173 §3.8.1 signs
    /// over, served by `block(0)` too.
    ///
    /// Bypasses the BIB check, as the caller is adding that BIB.
    #[cfg(feature = "bpsec")]
    pub(crate) fn set_canonical_primary(&mut self, primary: PrimaryBlock, data: Cow<'a, [u8]>) {
        self.blocks.insert(
            0,
            BlockTemplate::Update(builder::BlockTemplate::new(
                Type::Primary,
                BlockFlags::default(),
                CrcType::None,
                Some(data),
            )),
        );
        self.primary = Some(primary);
    }

    /// Updates a block without stripping it from its security targets.
    #[allow(clippy::result_large_err)]
    pub(crate) fn update_block_inner(
        self,
        block_number: u64,
    ) -> Result<BlockBuilder<'a>, (Self, Error)> {
        let (is_new, template) = match self.blocks.get(&block_number) {
            None => return Err((self, Error::NoSuchBlock(block_number))),
            Some(BlockTemplate::Keep(t)) => {
                if let &Type::Primary = t {
                    return Err((self, Error::PrimaryBlock));
                }
                let block = match self.original.blocks.get(&block_number) {
                    Some(b) => b,
                    None => return Err((self, Error::NoSuchBlock(block_number))),
                };

                let mut tmpl = builder::BlockTemplate::new(
                    *t,
                    block.flags.clone(),
                    block.crc_type,
                    if block.bcb.is_some() {
                        None
                    } else {
                        block.payload(self.source_data).map(Cow::Borrowed)
                    },
                );
                // The body change leaves the block's protection in place, so
                // the stamps are kept: without them `remove_block_inner` would
                // orphan a BCB over a BIB staged here.
                let (bib, bcb) = self
                    .current_coverage(block_number)
                    .unwrap_or_else(|| (block.bib.clone(), block.bcb));
                tmpl.block.bib = bib;
                tmpl.block.bcb = bcb;
                (false, tmpl)
            }
            Some(BlockTemplate::Insert(template)) => (true, template.clone()),
            Some(BlockTemplate::Update(template)) => (false, template.clone()),
        };

        Ok(BlockBuilder::reuse_template(
            self,
            block_number,
            is_new,
            template,
        ))
    }

    /// The primary and payload blocks cannot be removed.
    #[allow(clippy::result_large_err)]
    pub fn remove_block(self, block_number: u64) -> Result<Self, (Self, Error)> {
        if block_number == 0 {
            return Err((self, Error::PrimaryBlock));
        }
        if block_number == 1 {
            return Err((self, Error::PayloadBlock));
        }

        if let Some((block, _)) = self.block(block_number) {
            // A BCB removed here would leave ciphertext targets uncovered, and
            // a BIB removed here would strip integrity silently.
            if matches!(block.block_type, Type::BlockIntegrity | Type::BlockSecurity) {
                return Err((self, Error::SecurityBlock));
            }
        }
        if let Some((bib, _)) = self.current_coverage(block_number) {
            match bib {
                BibCoverage::Maybe => {
                    return Err((self, bpsec::Error::MaybeHasBib(block_number).into()));
                }
                BibCoverage::Some(bib) => {
                    if self
                        .current_coverage(bib)
                        .is_some_and(|(_, bcb)| bcb.is_some())
                    {
                        return Err((self, Error::BibIsEncrypted(block_number)));
                    }
                }
                BibCoverage::None => {}
            }
        }
        // The BCB case needs no key: dropping a target from a BCB's target
        // list decrypts nothing, so that list is updated silently.

        self.remove_block_inner(block_number)
    }

    #[allow(clippy::result_large_err)]
    pub(crate) fn remove_block_inner(mut self, block_number: u64) -> Result<Self, (Self, Error)> {
        let (bib, bcb) = self
            .current_coverage(block_number)
            .unwrap_or((BibCoverage::None, None));

        // A target still stamped with this BIB is cleared, `Maybe` kept as
        // another encrypted BIB may cover it; no CRC is restored, as a BIB
        // removed wholesale was never a checkable statement (RFC 9172
        // §5.1.1).
        let mut bib_targets: Vec<u64> = Vec::new();
        if let Some((block, Some(payload))) = self.block(block_number)
            && matches!(block.block_type, Type::BlockIntegrity)
            && let Ok(opset) = parse_exact::<bib::OperationSet>(payload)
        {
            bib_targets.extend(opset.operations.keys().copied());
        }
        for target in bib_targets {
            let covered_by_this = match self.bib_overrides.get(&target) {
                Some(cov) => matches!(cov, BibCoverage::Some(n) if *n == block_number),
                None => self.block(target).is_some_and(
                    |(b, _)| matches!(b.bib, BibCoverage::Some(n) if n == block_number),
                ),
            };
            if covered_by_this {
                self.bib_overrides.insert(target, BibCoverage::None);
            }
        }

        // The strip runs first, so a failed strip returns an editor that
        // still holds the block.
        if self.blocks.contains_key(&block_number) {
            if let BibCoverage::Some(bib) = bib {
                self = self.remove_from_bib_targets(block_number, bib)?;
            }

            if let Some(bcb) = bcb {
                self = self.remove_from_bcb_targets(block_number, bcb)?;
            }
            self.blocks.remove(&block_number);
        }
        Ok(self)
    }

    /// Removes the BIB when it empties.
    ///
    /// The BIB body must already be plaintext.
    #[allow(clippy::result_large_err)]
    pub(crate) fn remove_from_bib_targets(
        mut self,
        target_block: u64,
        bib_block: u64,
    ) -> Result<Self, (Self, Error)> {
        if let Some((_, Some(bib_payload))) = self.block(bib_block) {
            let mut opset = match parse_exact::<bib::OperationSet>(bib_payload) {
                Ok(opset) => opset,
                Err(e) => {
                    return Err((
                        self,
                        crate::Error::InvalidField {
                            field: "BIB Abstract Syntax Block",
                            source: Box::new(e.into()),
                        }
                        .into(),
                    ));
                }
            };

            if opset.operations.remove(&target_block).is_some() {
                if opset.operations.is_empty() {
                    self = self.remove_block_inner(bib_block)?;
                } else {
                    self = self
                        .update_block_inner(bib_block)?
                        .with_data(emit(&opset).0.into())
                        .rebuild();
                }

                // Cleared so `rebuild_bundle` does not report a BIB that is
                // gone.
                self.bib_overrides.insert(target_block, BibCoverage::None);
            }
        }
        Ok(self)
    }

    /// Removes the BCB when it empties.
    #[allow(clippy::result_large_err)]
    pub(crate) fn remove_from_bcb_targets(
        mut self,
        target_block: u64,
        bcb_block: u64,
    ) -> Result<Self, (Self, Error)> {
        if let Some((_, Some(bcb_payload))) = self.block(bcb_block) {
            let mut opset = match parse_exact::<bcb::OperationSet>(bcb_payload) {
                Ok(opset) => opset,
                Err(e) => {
                    return Err((
                        self,
                        crate::Error::InvalidField {
                            field: "BCB Abstract Syntax Block",
                            source: Box::new(e.into()),
                        }
                        .into(),
                    ));
                }
            };

            if opset.operations.remove(&target_block).is_some() {
                if opset.operations.is_empty() {
                    self = self.remove_block_inner(bcb_block)?;
                } else {
                    self = self
                        .update_block_inner(bcb_block)?
                        .with_data(emit(&opset).0.into())
                        .rebuild();
                }

                self.bcb_overrides.insert(target_block, None);
            }
        }
        Ok(self)
    }

    /// The block's current header and payload view, through any staged
    /// template.
    pub(crate) fn block(&'a self, block_number: u64) -> Option<(&'a Block, Option<&'a [u8]>)> {
        match self.blocks.get(&block_number)? {
            BlockTemplate::Keep(_) => {
                let block = self.original.blocks.get(&block_number)?;
                Some((block, block.payload(self.source_data)))
            }
            BlockTemplate::Update(template) | BlockTemplate::Insert(template) => {
                Some((&template.block, template.data.as_deref()))
            }
        }
    }

    pub(crate) fn block_numbers(&self) -> impl Iterator<Item = u64> + '_ {
        self.blocks.keys().copied()
    }

    /// # Errors
    ///
    /// [`ReportOnFailureForbidden`](Error::ReportOnFailureForbidden) when the
    /// final primary forbids `report_on_failure` and a block carries it.
    pub fn rebuild_bundle(mut self) -> Result<(Bundle, Vec<Chunk>), Error> {
        self.check_report_on_failure()?;
        let mut blocks_out: HashMap<u64, Block> = HashMap::new();

        let primary_block = self.blocks.remove(&0).expect("No primary block!");

        let (primary_out, primary_chunk) = if let Some(mut primary) = self.primary.take() {
            primary.flags.is_fragment = primary.id.fragment_info.is_some();
            let primary_bytes = primary.emit()?;
            let len = primary_bytes.len();
            // `assemble` rewrites `extent` once every chunk is placed.
            blocks_out.insert(0, PrimaryBlock::as_block(primary.crc_type, 0..len));
            (primary, (0u64, Chunk::New(primary_bytes.into())))
        } else if let BlockTemplate::Update(template) = primary_block {
            let primary_bytes = template
                .data
                .ok_or(Error::Builder(builder::Error::NoBlockData))?;
            let len = primary_bytes.len();
            blocks_out.insert(
                0,
                PrimaryBlock::as_block(self.original.primary.crc_type, 0..len),
            );
            (
                self.original.primary.clone(),
                (0u64, Chunk::New(primary_bytes.into_owned().into())),
            )
        } else {
            let block = self
                .original
                .blocks
                .get(&0)
                .ok_or(Error::from(crate::Error::Altered))?;
            blocks_out.insert(0, block.clone());
            let extent = usize::try_from(block.extent.start)
                .and_then(|s| usize::try_from(block.extent.end).map(|e| s..e))
                .map_err(|_| Error::from(crate::Error::Altered))?;
            (
                self.original.primary.clone(),
                (0u64, Chunk::Unchanged(extent)),
            )
        };

        let payload_block = self.blocks.remove(&1).expect("No payload block!");

        let mut ext_chunks = Vec::with_capacity(self.blocks.len());
        for (block_number, block_template) in core::mem::take(&mut self.blocks) {
            let (block, chunk) = self.build_chunk(block_number, block_template)?;
            blocks_out.insert(block_number, block);
            ext_chunks.push((block_number, chunk));
        }

        let (block, payload_chunk) = self.build_chunk(1, payload_block)?;
        blocks_out.insert(1, block);

        for (block_number, bib) in &self.bib_overrides {
            if let Some(block) = blocks_out.get_mut(block_number) {
                block.bib = bib.clone();
            }
        }
        for (block_number, bcb) in &self.bcb_overrides {
            if let Some(block) = blocks_out.get_mut(block_number) {
                block.bcb = *bcb;
            }
        }

        let mut bundle_out = Bundle {
            primary: primary_out,
            blocks: blocks_out,
        };

        let chunks = Chunk::assemble(
            primary_chunk,
            ext_chunks,
            (1, payload_chunk),
            Some(&mut bundle_out),
        );

        Ok((bundle_out, chunks))
    }

    /// Rebuilds the bundle as chunks: `Unchanged` ranges of `source_data` and
    /// `New` bytes, for [`Chunk::flatten`].
    ///
    /// # Errors
    ///
    /// As [`rebuild_bundle`](Self::rebuild_bundle).
    pub fn rebuild(mut self) -> Result<Vec<Chunk>, Error> {
        self.check_report_on_failure()?;
        let primary_block = self.blocks.remove(&0).expect("No primary block!");

        let primary_chunk = if let Some(mut primary) = self.primary.take() {
            primary.flags.is_fragment = primary.id.fragment_info.is_some();
            (0u64, Chunk::New(primary.emit()?.into()))
        } else if let BlockTemplate::Update(template) = primary_block {
            let data = template
                .data
                .ok_or(Error::Builder(builder::Error::NoBlockData))?;
            (0u64, Chunk::New(data.into_owned().into()))
        } else {
            let block = self
                .original
                .blocks
                .get(&0)
                .ok_or(Error::from(crate::Error::Altered))?;
            let extent = usize::try_from(block.extent.start)
                .and_then(|s| usize::try_from(block.extent.end).map(|e| s..e))
                .map_err(|_| Error::from(crate::Error::Altered))?;
            (0u64, Chunk::Unchanged(extent))
        };

        let payload_block = self.blocks.remove(&1).expect("No payload block!");

        let mut ext_chunks = Vec::with_capacity(self.blocks.len());
        for (block_number, block_template) in core::mem::take(&mut self.blocks) {
            let (_, chunk) = self.build_chunk(block_number, block_template)?;
            ext_chunks.push((block_number, chunk));
        }

        let (_, payload_chunk) = self.build_chunk(1, payload_block)?;

        Ok(Chunk::assemble(
            primary_chunk,
            ext_chunks,
            (1, payload_chunk),
            None,
        ))
    }

    /// Checked at rebuild, not at the setters, as the primary can change after
    /// a block flag is set.
    ///
    /// The lowest flagged block is named for a stable error.
    fn check_report_on_failure(&self) -> Result<(), Error> {
        let primary = self.primary.as_ref().unwrap_or(&self.original.primary);
        if !primary.forbids_report_on_failure() {
            return Ok(());
        }
        let flagged = self
            .blocks
            .iter()
            .filter(|&(&block_number, template)| {
                block_number != 0
                    && match template {
                        BlockTemplate::Update(template) | BlockTemplate::Insert(template) => {
                            template.block.flags.report_on_failure
                        }
                        BlockTemplate::Keep(_) => self
                            .original
                            .blocks
                            .get(&block_number)
                            .is_some_and(|block| block.flags.report_on_failure),
                    }
            })
            .map(|(&block_number, _)| block_number)
            .min();
        match flagged {
            Some(block_number) => Err(Error::ReportOnFailureForbidden(block_number)),
            None => Ok(()),
        }
    }

    fn build_chunk(
        &self,
        block_number: u64,
        template: BlockTemplate,
    ) -> Result<(Block, Chunk), Error> {
        if let BlockTemplate::Update(template) | BlockTemplate::Insert(template) = template {
            let (block, bytes) = template.build_to_vec(block_number).map_err(Error::from)?;
            Ok((block, Chunk::New(bytes.into())))
        } else {
            let block = self
                .original
                .blocks
                .get(&block_number)
                .ok_or(Error::from(crate::Error::Altered))?
                .clone();
            let extent = usize::try_from(block.extent.start)
                .and_then(|s| usize::try_from(block.extent.end).map(|e| s..e))
                .map_err(|_| Error::from(crate::Error::Altered))?;
            Ok((block, Chunk::Unchanged(extent)))
        }
    }
}

impl<'a> BlockBuilder<'a> {
    fn new(editor: Editor<'a>, block_number: u64, block_type: Type) -> Self {
        Self {
            template: builder::BlockTemplate::new(
                block_type,
                BlockFlags::default(),
                editor.original.primary.crc_type,
                None,
            ),
            is_new: true,
            block_number,
            editor,
        }
    }

    fn reuse_template(
        editor: Editor<'a>,
        block_number: u64,
        is_new: bool,
        template: builder::BlockTemplate<'a>,
    ) -> Self {
        Self {
            template,
            block_number,
            is_new,
            editor,
        }
    }

    /// Set the `Flags` for this block, canonicalized so an alias bit in
    /// `unrecognised` counts as the flag it encodes.
    pub fn with_flags(mut self, flags: BlockFlags) -> Self {
        self.template.block.flags = flags.canonicalize();
        self
    }

    pub fn with_crc_type(mut self, crc_type: CrcType) -> Self {
        self.template.block.crc_type = crc_type;
        self
    }

    pub fn with_data(mut self, data: Cow<'a, [u8]>) -> Self {
        self.template.data = Some(data);
        self
    }

    pub fn block_number(&self) -> u64 {
        self.block_number
    }

    pub fn rebuild(mut self) -> Editor<'a> {
        self.editor.blocks.insert(
            self.block_number,
            if self.is_new {
                BlockTemplate::Insert(self.template)
            } else {
                BlockTemplate::Update(self.template)
            },
        );

        self.editor
    }
}

pub(crate) struct EditorReader<'a> {
    pub editor: Editor<'a>,
}

impl<'a> Reader<'a> for EditorReader<'a> {
    fn block(&'a self, block_number: u64) -> Option<(&'a Block, Availability<'a>)> {
        let (block, payload) = self.editor.block(block_number)?;
        Some((
            block,
            payload
                .map(Payload::Borrowed)
                .map_or(Availability::NotResident, Availability::Available),
        ))
    }
}
