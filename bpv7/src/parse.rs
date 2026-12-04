//! The streaming wire parser for BPv7 bundles (RFC 9171): [`BundleParser`]
//! decodes incrementally and [`parse()`] is the one-shot form over it.

use alloc::boxed::Box;

use bytes::{Bytes, BytesMut};
// The crate's own `Error` keeps the bare name, so the CBOR one is aliased.
use hardy_cbor::decode::{self, Array, Error as CborError, FromCbor, Head, Marker, Untagged};
use smallvec::SmallVec;

use crate::{
    Error, HashMap, HashSet,
    block::{BibCoverage, Block, Flags, Type},
    bpsec::{self, bcb, bib},
    bundle::Bundle,
    crc::{self, CrcType, Digest},
    eid,
    error::CaptureFieldErr as _,
    primary_block::PrimaryBlock,
    reader::PlainReader,
};

struct BlockHeader {
    is_indefinite: bool,
    number: u64,
    block_type: Type,
    flags: Flags,
    crc_type: CrcType,
    /// The block payload, relative to the start of the block.
    data_start: u64,
    data_end: u64,
}

impl FromCbor for BlockHeader {
    type Error = Error;

    fn from_cbor(data: &[u8]) -> Result<(Self, bool, usize), Self::Error> {
        // RFC 9171 §4.3.2 and §4.1: the only legal block array heads are
        // 0x85, 0x86 and 0x9F.
        let (is_indefinite, mut offset) = match data.first() {
            Some(&0x85) => (false, 1),
            Some(&0x86) => (false, 1),
            Some(&0x9F) => (true, 1),
            Some(_) => return Err(slow_block_array_error(data)),
            None => return Err(Error::InvalidCBOR(CborError::NeedMoreData(1))),
        };
        let expected_count = data[0];

        let block_type: Type = parse_canonical(data, &mut offset, "block type")?;

        let block_number: u64 = parse_canonical(data, &mut offset, "block number")?;
        match (block_number, block_type) {
            (1, Type::Payload) => {}
            (0 | 1, _) | (_, Type::Primary | Type::Payload) => {
                return Err(Error::InvalidBlockNumber(block_number, block_type));
            }
            _ => {}
        }

        let flags: Flags = parse_canonical(data, &mut offset, "block flags")?;

        let crc_type: CrcType = parse_canonical(data, &mut offset, "block crc type")?;

        match (expected_count, crc_type) {
            (0x85, CrcType::None) => {}
            (0x86, t) if !matches!(t, CrcType::None) => {}
            (0x9F, _) => {}
            _ => return Err(Error::InvalidCBOR(CborError::AdditionalItems)),
        }

        // RFC 9171 §4.3.2: the block data is a single definite-length byte
        // string, so the §4.1 carve-out does not apply.
        // Appendix B allows only tag 24 here, whose one shortest form is
        // `D8 18`, so any other tag head is refused before its run is read.
        if let Some(first @ 0xC0..=0xDB) = data.get(offset)
            && (*first != 0xD8
                || matches!(data.get(offset + 1), Some(b) if *b != 0x18)
                || matches!(data.get(offset + 2), Some(0xC0..=0xDB)))
        {
            return Err(Error::NotCanonical);
        }
        let (marker, s, l): (Head, bool, usize) =
            decode::parse(&data[offset..]).map_field_err::<Error>("block data")?;
        if !s {
            return Err(Error::InvalidField {
                field: "block data",
                source: Box::new(Error::NotCanonical),
            });
        }
        offset = offset
            .checked_add(l)
            .ok_or(Error::InvalidCBOR(CborError::TooBig))?;
        if !matches!(marker.tags.as_slice(), [] | [24]) {
            return Err(Error::NotCanonical);
        }
        let data_end = match marker.marker {
            Marker::Bytes(Some(len)) => len.checked_add(offset as u64).ok_or(CborError::TooBig)?,
            Marker::Bytes(None) => return Err(Error::NotCanonical),
            _ => {
                return Err(Error::InvalidCBOR(CborError::IncorrectType(
                    "Definite-length Byte String",
                    marker.item_type(),
                )))
                .map_field_err::<Error>("block data");
            }
        };

        Ok((
            Self {
                is_indefinite,
                number: block_number,
                block_type,
                flags,
                crc_type,
                data_start: offset as u64,
                data_end,
            },
            true,
            offset,
        ))
    }
}

/// Block offsets index `data`, not the caller's copy of the input: the
/// streaming path freezes its own staging buffer.
pub struct Parsed {
    /// The authoritative byte buffer the returned block offsets index into.
    pub data: Bytes,
    pub bundle: Bundle,
    /// Decoded BCB OperationSets, keyed by BCB block number.
    pub bcbs: HashMap<u64, bcb::OperationSet>,
    /// Decoded BIB OperationSets, keyed by BIB block number.
    pub bibs: HashMap<u64, bib::OperationSet>,
}

enum State {
    Start,
    PrimaryBlock(usize),
    Blocks(usize),
    Done,
    /// Terminal like `Done`, but reported as [`ParserProgress::Partial`].
    Partial,
}

/// The outcome of a [`BundleParser::push`] call.
///
/// A push answers [`NeedMore`](Self::NeedMore) through the header region, and
/// is terminal once the payload block's header has parsed.
pub enum ParserProgress {
    /// The header region is incomplete.
    ///
    /// Carries a lower-bound hint of the bytes to feed next.
    NeedMore(usize),
    /// The bundle is complete and its payload trailer verified.
    ///
    /// Carries every byte pushed, contiguous.
    Ready(Bytes),
    /// The headers and every BPSec block are parsed, and the rest of the
    /// payload block is the tail's.
    ///
    /// Pass `consumed` to [`BundleParser::finish`] for the header-only
    /// [`Parsed`], and feed each later run of bytes to [`PayloadTail::push`].
    /// Do not `push` the parser after it.
    Partial { consumed: Bytes, tail: PayloadTail },
}

/// The continuation that carries a payload block's CRC and termination checks
/// across the bytes still to be streamed.
///
/// It performs no I/O and owns no storage: persisting the drained bytes is the
/// caller's job.
pub struct PayloadTail {
    digest: Option<Digest>,
    crc_type: CrcType,
    is_indefinite: bool,
    phase: TailPhase,
    body_remaining: u64,
    remaining: u64,
    crc_value: [u8; 4],
    crc_filled: usize,
    /// A check that failed on the pre-fed bytes, reported by the next `push` or
    /// by `finish`.
    failure: Option<Error>,
}

enum TailPhase {
    Body,
    CrcHead,
    CrcValue,
    BlockBreak,
    OuterBreak,
    Done,
}

fn crc_value_len(crc_type: CrcType) -> usize {
    match crc_type {
        CrcType::CRC16_X25 => 2,
        CrcType::CRC32_CASTAGNOLI => 4,
        _ => 0,
    }
}

fn crc_head_byte(crc_type: CrcType) -> u8 {
    match crc_type {
        CrcType::CRC16_X25 => 0x42,
        CrcType::CRC32_CASTAGNOLI => 0x44,
        _ => 0,
    }
}

fn after_body(crc_type: CrcType, is_indefinite: bool) -> TailPhase {
    if !matches!(crc_type, CrcType::None) {
        TailPhase::CrcHead
    } else if is_indefinite {
        TailPhase::BlockBreak
    } else {
        TailPhase::OuterBreak
    }
}

impl PayloadTail {
    fn new(
        digest: Option<Digest>,
        crc_type: CrcType,
        is_indefinite: bool,
        body_remaining: u64,
        remaining: u64,
    ) -> Self {
        let phase = if body_remaining > 0 {
            TailPhase::Body
        } else {
            after_body(crc_type, is_indefinite)
        };
        Self {
            digest,
            crc_type,
            is_indefinite,
            phase,
            body_remaining,
            remaining,
            crc_value: [0; 4],
            crc_filled: 0,
            failure: None,
        }
    }

    /// A check that fails here is kept for the next `push` or `finish`, so the
    /// parser still hands the tail back.
    fn prefeed(&mut self, data: &[u8]) -> bool {
        match self.push(data) {
            Ok(complete) => complete,
            Err(failure) => {
                self.failure = Some(failure);
                false
            }
        }
    }

    /// Bytes still expected before the bundle is complete (through the outer
    /// `0xFF` break).
    pub fn remaining(&self) -> u64 {
        self.remaining
    }

    /// Payload body bytes not yet seen, excluding the CRC and break trailer:
    /// the body is consumed from the front, so the difference across a
    /// [`push`](Self::push) is the run's leading body length.
    pub fn body_remaining(&self) -> u64 {
        self.body_remaining
    }

    /// Feeds the next run of streamed bytes and returns `true` once the bundle
    /// is complete.
    ///
    /// A tail handed back already failed reports that failure here. After an
    /// `Err` the tail must not be pushed again.
    pub fn push(&mut self, mut bytes: &[u8]) -> Result<bool, Error> {
        if let Some(failure) = self.failure.take() {
            return Err(failure);
        }
        let start = bytes.len();
        while let Some(&b) = bytes.first() {
            match self.phase {
                TailPhase::Body => {
                    // `Body` is only entered with `body_remaining > 0`, so this
                    // consumes at least one byte and makes progress.
                    let take = usize::try_from(self.body_remaining)
                        .unwrap_or(usize::MAX)
                        .min(bytes.len());
                    if let Some(d) = self.digest.as_mut() {
                        d.push(&bytes[..take]);
                    }
                    self.body_remaining -= take as u64;
                    bytes = &bytes[take..];
                    if self.body_remaining == 0 {
                        self.enter_after_body()?;
                    }
                }
                TailPhase::CrcHead => {
                    if b != crc_head_byte(self.crc_type) {
                        return Err(Error::NotCanonical);
                    }
                    if let Some(d) = self.digest.as_mut() {
                        // The head byte is CRC input; the value field that
                        // follows is hashed as zeros (RFC 9171 §4.2.2).
                        d.push(&[b]);
                        d.push_zeros();
                    }
                    bytes = &bytes[1..];
                    self.phase = TailPhase::CrcValue;
                }
                TailPhase::CrcValue => {
                    let want = crc_value_len(self.crc_type) - self.crc_filled;
                    let take = want.min(bytes.len());
                    self.crc_value[self.crc_filled..self.crc_filled + take]
                        .copy_from_slice(&bytes[..take]);
                    self.crc_filled += take;
                    bytes = &bytes[take..];
                    if self.crc_filled == crc_value_len(self.crc_type) {
                        if self.is_indefinite {
                            self.phase = TailPhase::BlockBreak;
                        } else {
                            self.verify_crc()?;
                            self.phase = TailPhase::OuterBreak;
                        }
                    }
                }
                TailPhase::BlockBreak => {
                    if b != 0xFF {
                        return Err(Error::NotCanonical);
                    }
                    if let Some(d) = self.digest.as_mut() {
                        d.push(&[0xFF]);
                    }
                    bytes = &bytes[1..];
                    self.verify_crc()?;
                    self.phase = TailPhase::OuterBreak;
                }
                TailPhase::OuterBreak => {
                    if b != 0xFF {
                        return Err(Error::NotCanonical);
                    }
                    bytes = &bytes[1..];
                    self.phase = TailPhase::Done;
                }
                TailPhase::Done => return Err(Error::AdditionalData),
            }
        }
        self.remaining = self.remaining.saturating_sub((start - bytes.len()) as u64);
        Ok(matches!(self.phase, TailPhase::Done))
    }

    /// Asserts the bundle completed, else reports the kept failure or
    /// `NeedMoreData` with the outstanding count.
    pub fn finish(self) -> Result<(), Error> {
        if let Some(failure) = self.failure {
            return Err(failure);
        }
        if matches!(self.phase, TailPhase::Done) {
            Ok(())
        } else {
            Err(Error::InvalidCBOR(CborError::NeedMoreData(
                usize::try_from(self.remaining).unwrap_or(usize::MAX),
            )))
        }
    }

    /// Verifies the CRC eagerly when nothing but the outer break follows the
    /// body.
    fn enter_after_body(&mut self) -> Result<(), Error> {
        self.phase = after_body(self.crc_type, self.is_indefinite);
        if matches!(self.phase, TailPhase::OuterBreak) {
            self.verify_crc()?;
        }
        Ok(())
    }

    fn verify_crc(&mut self) -> Result<(), Error> {
        if let Some(digest) = self.digest.take()
            && !digest.verify(&self.crc_value[..crc_value_len(self.crc_type)])
        {
            return Err(crc::Error::IncorrectCrc.into());
        }
        Ok(())
    }
}

/// Incremental, push-based parser for a BPv7 bundle arriving in chunks.
pub struct BundleParser {
    chunk_size: usize,
    data: Option<BytesMut>,
    state: State,
    bundle: Option<Bundle>,

    /// RFC 9171 §4.4: PreviousNode, BundleAge and HopCount appear at most once.
    unique_blocks: HashSet<Type>,

    /// BIBs decode in `finish`, once BCB coverage says whose body is
    /// ciphertext.
    pending_bibs: SmallVec<[u64; 4]>,

    /// A BCB's body is never encrypted, so it decodes inline.
    bcbs: HashMap<u64, bcb::OperationSet>,

    deferred: Option<PayloadTail>,
}

impl Default for BundleParser {
    fn default() -> Self {
        Self::new(4096)
    }
}

impl BundleParser {
    /// The buffer grows in `chunk_size`-byte increments.
    ///
    /// [`Default`] uses 4096.
    pub fn new(chunk_size: usize) -> Self {
        Self {
            chunk_size,
            data: None,
            state: State::Start,
            bundle: None,
            unique_blocks: HashSet::with_capacity(3),
            pending_bibs: SmallVec::new(),
            bcbs: HashMap::new(),
            deferred: None,
        }
    }

    /// See [`ParserProgress`] for when a push is terminal.
    ///
    /// # Panics
    ///
    /// Panics if called again after a terminal `Ready`/`Partial` result.
    pub fn push(&mut self, data_in: Bytes) -> Result<ParserProgress, Error> {
        let cached = self.data.take().map(|mut buf| {
            buf.extend_from_slice(&data_in);
            buf
        });

        // `data` borrows from `cached` or `data_in`, both locals — never
        // from `self`.
        let data: &[u8] = cached.as_deref().unwrap_or(&data_in);

        let r = match self.state {
            State::Start => self.parse_start(data),
            State::PrimaryBlock(offset) => self.parse_primary(data, offset),
            State::Blocks(offset) => self.parse_blocks(data, offset),
            State::Done | State::Partial => {
                panic!("push called after parser already reached a terminal state");
            }
        };

        match r {
            Ok(_) => {
                let bytes = match cached {
                    Some(buf) => buf.freeze(),
                    None => data_in,
                };
                match self.state {
                    State::Partial => {
                        let tail = self
                            .deferred
                            .take()
                            .expect("Partial state guarantees a stashed PayloadTail");
                        Ok(ParserProgress::Partial {
                            consumed: bytes,
                            tail,
                        })
                    }
                    _ => Ok(ParserProgress::Ready(bytes)),
                }
            }
            // `NeedMoreData` may arrive wrapped in `InvalidField`, so
            // `need_more` unwraps the chain.
            Err(e) => {
                if let Some(more) = need_more(&e) {
                    let mut buf = cached.unwrap_or_else(|| match data_in.try_into_mut() {
                        Ok(b) => b,
                        Err(orig) => BytesMut::from(orig.as_ref()),
                    });
                    // `more` is wire-derived: reserving it verbatim lets a
                    // hostile length abort the process.
                    buf.reserve(more.min(self.chunk_size));
                    self.data = Some(buf);
                    Ok(ParserProgress::NeedMore(more))
                } else {
                    Err(e)
                }
            }
        }
    }

    /// `data` is the buffer [`push`](Self::push) handed back.
    ///
    /// It is returned in the [`Parsed`] so the offsets have one authoritative
    /// source. After a [`ParserProgress::Partial`] the result is header-only:
    /// `data` holds just `consumed` and the payload block's `extent`
    /// over-claims.
    ///
    /// # Panics
    ///
    /// Panics if called before [`push`](Self::push) returned a terminal
    /// result.
    pub fn finish(mut self, data: Bytes) -> Result<Parsed, Error> {
        assert!(
            matches!(self.state, State::Done | State::Partial),
            "finish called before parser reached a terminal state"
        );
        let bibs = if !self.bcbs.is_empty() || !self.pending_bibs.is_empty() {
            self.validate_bpsec_structure(&data)?
        } else {
            HashMap::new()
        };
        let bundle = self
            .bundle
            .expect("terminal state guarantees self.bundle is populated");
        Ok(Parsed {
            data,
            bundle,
            bcbs: self.bcbs,
            bibs,
        })
    }

    /// RFC 9172 §3.7 and §3.9, keyless: BCBs first, so each block's coverage
    /// is known, then the BIBs no BCB encrypts.
    fn validate_bpsec_structure(
        &mut self,
        data: &[u8],
    ) -> Result<HashMap<u64, bib::OperationSet>, Error> {
        let pending_bibs = core::mem::take(&mut self.pending_bibs);
        let bundle = self
            .bundle
            .as_mut()
            .expect("Done state guarantees self.bundle is populated");

        for (bcb_block_number, ops) in &self.bcbs {
            ops.check(
                *bcb_block_number,
                &PlainReader {
                    blocks: &bundle.blocks,
                    source_data: data,
                },
            )?;

            for &target_number in ops.operations.keys() {
                bundle
                    .blocks
                    .get_mut(&target_number)
                    .expect("OperationSet::check verified every target exists")
                    .bcb = Some(*bcb_block_number);
            }
        }

        let mut bibs = HashMap::with_capacity(pending_bibs.len());
        let mut has_undecryptable_bibs = false;
        for bib_block_number in pending_bibs {
            let bib_block = bundle
                .blocks
                .get(&bib_block_number)
                .expect("BIB memoised but missing from bundle.blocks");
            if bib_block.bcb.is_some() {
                has_undecryptable_bibs = true;
                continue;
            }

            let body = bib_block.payload_range();
            let body_end = usize::try_from(body.end).map_err(|_| CborError::TooBig)?;
            let mut o = usize::try_from(body.start).map_err(|_| CborError::TooBig)?;
            // `OperationSet::from_cbor` wants the slice to end with the item,
            // so the whole bundle would trip `AdditionalItems`.
            let ops: bib::OperationSet =
                parse_canonical(&data[..body_end], &mut o, "BIB operation set")?;
            debug_assert_eq!(o, body_end);

            ops.check(
                bib_block_number,
                &PlainReader {
                    blocks: &bundle.blocks,
                    source_data: data,
                },
            )?;

            for &target_number in ops.operations.keys() {
                bundle
                    .blocks
                    .get_mut(&target_number)
                    .expect("OperationSet::check verified every target exists")
                    .bib = BibCoverage::Some(bib_block_number);
            }

            bibs.insert(bib_block_number, ops);
        }

        // RFC 9172 §3.9: an encrypted BIB targets only blocks a BCB also
        // covers, so every BCB-covered block with no known BIB may carry one.
        if has_undecryptable_bibs {
            for block in bundle.blocks.values_mut() {
                if block.bcb.is_some()
                    && !matches!(block.block_type, Type::BlockIntegrity | Type::BlockSecurity)
                    && matches!(block.bib, BibCoverage::None)
                {
                    block.bib = BibCoverage::Maybe;
                }
            }
        }

        Ok(bibs)
    }

    fn parse_start(&mut self, data: &[u8]) -> Result<usize, Error> {
        // RFC 9171 §4.1: a bundle is an indefinite-length array, so 0x9F is
        // the only conformant first byte; §4.1's MAY-accept carve-out for a
        // definite head is declined, as the outer break is load-bearing.
        let offset = match data.first() {
            None => return Err(Error::InvalidCBOR(CborError::NeedMoreData(1))),
            Some(0x9F) => 1,
            // A definite-length array head: a §4.1 canonical violation, not a
            // non-bundle.
            Some(0x80..=0x9B) => return Err(Error::NotCanonical),
            // 0x06 opens an RFC 5050 primary block.
            Some(0x06) => return Err(Error::PossibleBpv6),
            Some(first) => return Err(Error::NotABundle(*first)),
        };
        self.state = State::PrimaryBlock(offset);
        self.parse_primary(data, offset)
    }

    fn parse_primary(&mut self, data: &[u8], mut offset: usize) -> Result<usize, Error> {
        let block_start = offset;
        let primary: PrimaryBlock = parse_canonical(data, &mut offset, "primary block")
            .map_err(|e| Self::bound_primary_shortfall(data.len(), e))?;

        // RFC 9171 §4.2.3-4 and §4.2.3-5: the flags a null source or an admin
        // record may set.
        {
            let f = &primary.flags;
            let any_report = f.receipt_report_requested
                || f.forward_report_requested
                || f.delivery_report_requested
                || f.delete_report_requested;
            let null_source_bad =
                primary.id.source.is_null() && (f.is_fragment || !f.do_not_fragment || any_report);
            let admin_record_bad = f.is_admin_record && any_report;
            if null_source_bad || admin_record_bad {
                return Err(Error::InvalidFlags);
            }
        }

        // A primary block has no byte-string wrapper and is definite-length,
        // so `data` spans the exact extent BPSec hashes (RFC 9173 §3.7, §4.5).
        self.bundle = Some(Bundle {
            blocks: [(
                0,
                Block {
                    block_type: Type::Primary,
                    flags: Flags::primary(),
                    crc_type: primary.crc_type,
                    bib: BibCoverage::None,
                    bcb: None,
                    extent: block_start as u64..offset as u64,
                    data: 0..(offset - block_start) as u64,
                },
            )]
            .into(),
            primary,
        });
        self.state = State::Blocks(offset);
        self.parse_blocks(data, offset)
    }

    /// An implementation limit, not RFC: the pre-payload region must be
    /// resident, and a fixed bound keeps verdicts identical across pointer
    /// widths.
    const MAX_PRE_PAYLOAD_EXTENT: u64 = 256 * 1024 * 1024;

    /// Refuses an incomplete primary from its declared lengths alone when
    /// they would exceed the bound.
    fn bound_primary_shortfall(have: usize, e: Error) -> Error {
        match need_more(&e) {
            Some(shortfall) => {
                let end = (have as u64).saturating_add(shortfall as u64);
                if end > Self::MAX_PRE_PAYLOAD_EXTENT {
                    Error::PrePayloadTooLarge(end)
                } else {
                    e
                }
            }
            None => e,
        }
    }

    fn parse_blocks(&mut self, data: &[u8], mut offset: usize) -> Result<usize, Error> {
        let bundle = self
            .bundle
            .as_mut()
            .expect("parse_blocks called without a bundle");

        loop {
            // RFC 9171 §4.1: the outer break here means the bundle has no
            // payload block.
            match data.get(offset) {
                Some(&0xFF) => return Err(Error::MissingPayload),
                None => return Err(Error::InvalidCBOR(CborError::NeedMoreData(1))),
                Some(_) => {}
            }

            let block_start = offset;
            let header: BlockHeader = parse_canonical(data, &mut offset, "block")?;

            // RFC 9171 §4.4.1-3: PreviousNode, BundleAge and HopCount appear at
            // most once. Recorded after the block's last fallible step, as a
            // `NeedMore` re-parses it.
            match header.block_type {
                Type::PreviousNode | Type::BundleAge | Type::HopCount
                    if self.unique_blocks.contains(&header.block_type) =>
                {
                    return Err(Error::DuplicateBlocks(header.block_type));
                }
                _ => {}
            }
            if bundle.blocks.contains_key(&header.number) {
                return Err(Error::DuplicateBlockNumber(header.number));
            }

            // RFC 9171 §4.2.3-4 and -5: no `report_on_failure` on an admin
            // record's or a null source's extension blocks.
            if bundle.primary.forbids_report_on_failure() && header.flags.report_on_failure {
                return Err(Error::InvalidFlags);
            }

            // §4.3.2: the body is definite-length, so the block's end is known
            // from its header.
            let block_start_u64 = block_start as u64;
            let body_end = block_start_u64
                .checked_add(header.data_end)
                .ok_or(Error::InvalidCBOR(CborError::TooBig))?;
            let trailer_len = trailer_byte_len(header.crc_type, header.is_indefinite);
            let extent_end = body_end
                .checked_add(trailer_len as u64)
                .ok_or(Error::InvalidCBOR(CborError::TooBig))?;

            let is_payload = matches!(header.block_type, Type::Payload);

            // Callers slice header extents as `usize` on the strength of
            // `MAX_PRE_PAYLOAD_EXTENT`; the check fires from the declared
            // lengths alone.
            if is_payload {
                let payload_data_start = block_start_u64.saturating_add(header.data_start);
                if payload_data_start > Self::MAX_PRE_PAYLOAD_EXTENT {
                    return Err(Error::PrePayloadTooLarge(payload_data_start));
                }
            } else if extent_end > Self::MAX_PRE_PAYLOAD_EXTENT {
                return Err(Error::PrePayloadTooLarge(extent_end));
            }

            // Extension blocks arrive whole and are checked inline; the payload
            // block's trailer is the tail's.
            let mut payload_tail = None;
            if is_payload {
                let digest = match header.crc_type {
                    CrcType::None => None,
                    _ => {
                        let mut digest = Digest::new(header.crc_type)?;
                        digest.push(&data[block_start..offset]);
                        Some(digest)
                    }
                };
                // An extent ending at `u64::MAX` leaves no room for the outer
                // break, so the declaration is too big.
                let bundle_end = extent_end
                    .checked_add(1)
                    .ok_or(Error::InvalidCBOR(CborError::TooBig))?;
                let offset_u64 = offset as u64;
                let mut tail = PayloadTail::new(
                    digest,
                    header.crc_type,
                    header.is_indefinite,
                    body_end - offset_u64,
                    bundle_end - offset_u64,
                );
                if tail.prefeed(&data[offset..]) {
                    offset = data.len();
                } else {
                    payload_tail = Some(tail);
                }
            } else if (data.len() as u64) < body_end {
                // A shortfall beyond `usize` is unrepresentable here.
                let shortfall =
                    usize::try_from(body_end - data.len() as u64).map_err(|_| CborError::TooBig)?;
                return Err(Error::InvalidCBOR(CborError::NeedMoreData(shortfall)));
            } else {
                offset = usize::try_from(body_end).map_err(|_| CborError::TooBig)?;
                let (new_offset, crc_value_start) = try_consume_block_after_body(
                    data,
                    offset,
                    header.crc_type,
                    header.is_indefinite,
                )?;
                offset = new_offset;
                debug_assert_eq!(offset as u64, extent_end);
                if let Some(crc_value_start) = crc_value_start {
                    let mut digest = Digest::new(header.crc_type)?;
                    digest.push(&data[block_start..crc_value_start]);
                    let crc_value_end = digest.push_zeros() + crc_value_start;
                    digest.push(&data[crc_value_end..offset]);
                    // The slice is in bounds: `consume_crc` enforced the value
                    // length.
                    if digest.finalize() != data[crc_value_start..crc_value_end] {
                        return Err(crc::Error::IncorrectCrc.into());
                    }
                }
            }

            // A BCB's body is never encrypted, so it decodes inline; a BIB's
            // may be ciphertext under a BCB, so `finish` decides once coverage
            // is known.
            let bcb_ops = match header.block_type {
                Type::BlockSecurity => {
                    let mut o = block_start
                        + usize::try_from(header.data_start).map_err(|_| CborError::TooBig)?;
                    let body_end = block_start
                        + usize::try_from(header.data_end).map_err(|_| CborError::TooBig)?;
                    Some(parse_canonical::<bcb::OperationSet>(
                        &data[..body_end],
                        &mut o,
                        "BCB operation set",
                    )?)
                }
                _ => None,
            };

            match header.block_type {
                Type::PreviousNode | Type::BundleAge | Type::HopCount => {
                    self.unique_blocks.insert(header.block_type);
                }
                Type::BlockIntegrity => {
                    self.pending_bibs.push(header.number);
                }
                Type::BlockSecurity => {
                    self.bcbs.insert(
                        header.number,
                        bcb_ops.expect("BlockSecurity always decodes ops above"),
                    );
                }
                _ => {}
            }
            bundle.blocks.insert(
                header.number,
                Block {
                    block_type: header.block_type,
                    flags: header.flags,
                    crc_type: header.crc_type,
                    bib: BibCoverage::None,
                    bcb: None,
                    extent: block_start_u64..extent_end,
                    data: header.data_start..header.data_end,
                },
            );

            if is_payload {
                match payload_tail {
                    None => self.state = State::Done,
                    Some(tail) => {
                        self.deferred = Some(tail);
                        self.state = State::Partial;
                    }
                }
                return Ok(offset);
            }
            self.state = State::Blocks(offset);
        }
    }
}

/// The innermost `NeedMoreData` shortfall in `e`, seen through the
/// `InvalidField` wrappers.
///
/// A newly wrapped domain needs an arm here, or its truncation reads as
/// malformed input.
fn need_more(e: &Error) -> Option<usize> {
    match e {
        Error::InvalidCBOR(e) => cbor_need_more(e),
        Error::InvalidEid(e) => eid_need_more(e),
        Error::InvalidBPSec(e) => bpsec_need_more(e),
        Error::InvalidField { source, .. } => need_more(source),
        _ => None,
    }
}

fn cbor_need_more(e: &CborError) -> Option<usize> {
    match e {
        CborError::NeedMoreData(more) => Some(*more),
        _ => None,
    }
}

fn eid_need_more(e: &eid::Error) -> Option<usize> {
    match e {
        eid::Error::InvalidCBOR(e) => cbor_need_more(e),
        eid::Error::InvalidField { source, .. } => eid_need_more(source),
        _ => None,
    }
}

fn bpsec_need_more(e: &bpsec::Error) -> Option<usize> {
    match e {
        bpsec::Error::InvalidCBOR(e) => cbor_need_more(e),
        bpsec::Error::InvalidEid(e) => eid_need_more(e),
        bpsec::Error::InvalidField { source, .. } => bpsec_need_more(source),
        _ => None,
    }
}

fn trailer_byte_len(crc_type: CrcType, is_indefinite_array: bool) -> usize {
    let crc_len = match crc_type {
        CrcType::None => 0,
        CrcType::CRC16_X25 => 3,
        CrcType::CRC32_CASTAGNOLI => 5,
        CrcType::Unrecognised(_) => 0,
    };
    crc_len + if is_indefinite_array { 1 } else { 0 }
}

/// Returns the cursor after the trailer and the start of the CRC value bytes,
/// if any.
fn try_consume_block_after_body(
    data: &[u8],
    mut offset: usize,
    crc_type: CrcType,
    is_indefinite_array: bool,
) -> Result<(usize, Option<usize>), Error> {
    let crc_value_start = match crc_type {
        CrcType::None => None,
        CrcType::CRC16_X25 => Some(consume_crc(data, &mut offset, 0x42, 2)?),
        CrcType::CRC32_CASTAGNOLI => Some(consume_crc(data, &mut offset, 0x44, 4)?),
        CrcType::Unrecognised(t) => return Err(crc::Error::InvalidType(t).into()),
    };

    if is_indefinite_array {
        match data.get(offset) {
            Some(&0xFF) => offset += 1,
            Some(_) => return Err(Error::NotCanonical),
            None => return Err(Error::InvalidCBOR(CborError::NeedMoreData(1))),
        }
    }

    Ok((offset, crc_value_start))
}

/// `NeedMoreData` carries the exact shortfall, so an extension block whose
/// trailer has not arrived waits for it.
fn consume_crc(
    data: &[u8],
    offset: &mut usize,
    head: u8,
    value_len: usize,
) -> Result<usize, Error> {
    let needed = 1 + value_len;
    if data.len() < *offset + needed {
        return Err(Error::InvalidCBOR(CborError::NeedMoreData(
            *offset + needed - data.len(),
        )));
    }
    if data[*offset] != head {
        return Err(Error::NotCanonical);
    }
    let value_start = *offset + 1;
    *offset += needed;
    Ok(value_start)
}

/// Decodes through [`Untagged`], so a tag run is refused from its first byte.
///
/// The one legal tag, `#6.24` on block data, has its own guard in
/// `BlockHeader::from_cbor`.
fn parse_canonical<T>(data: &[u8], offset: &mut usize, field: &'static str) -> Result<T, Error>
where
    T: FromCbor,
    <T as FromCbor>::Error: From<CborError>,
    Error: From<<T as FromCbor>::Error>,
{
    let (Untagged(v), s, l): (Untagged<T>, bool, usize) = decode::parse(&data[*offset..])
        .map_err(Error::from)
        .map_field_err::<Error>(field)?;
    if !s {
        return Err(Error::InvalidField {
            field,
            source: Box::new(Error::NotCanonical),
        });
    }
    *offset = offset
        .checked_add(l)
        .ok_or(Error::InvalidCBOR(CborError::TooBig))?;
    Ok(v)
}

/// Decodes an array element that RFC 9171 §4.1 lets be non-canonical, returning
/// its canonical flag.
///
/// The strict counterpart is [`crate::error::require_canonical`].
pub(super) fn parse_item<T>(block: &mut Array<'_>, field: &'static str) -> Result<(T, bool), Error>
where
    T: FromCbor,
    <T as FromCbor>::Error: From<CborError>,
    Error: From<<T as FromCbor>::Error>,
{
    let (Untagged(v), s): (Untagged<T>, bool) = block.parse().map_field_err::<Error>(field)?;
    Ok((v, s))
}

/// The cold path for a bad block array head: a `Head` re-parse tells "not an
/// array" from "wrong item count", and stays bounded as a tag head never
/// reaches here.
#[cold]
fn slow_block_array_error(data: &[u8]) -> Error {
    match decode::parse::<(Head, bool, usize)>(data) {
        Ok((marker, _, _)) => match marker.marker {
            Marker::Array(Some(7..)) => Error::InvalidCBOR(CborError::AdditionalItems),
            Marker::Array(Some(_)) => Error::InvalidCBOR(CborError::NoMoreItems),
            _ => Error::InvalidCBOR(CborError::IncorrectType(
                "Definite length array",
                marker.item_type(),
            )),
        },
        Err(e) => Error::InvalidCBOR(e),
    }
}

/// A truncated input is `InvalidCBOR(NeedMoreData)`.
///
/// For input arriving in pieces, drive a [`BundleParser`] directly.
pub fn parse(data: Bytes) -> Result<Parsed, Error> {
    let mut parser = BundleParser::default();
    let data = match parser.push(data)? {
        ParserProgress::NeedMore(more) => {
            return Err(Error::InvalidCBOR(CborError::NeedMoreData(more)));
        }
        // A one-shot buffer that yields a tail is truncated, or failed a
        // payload trailer check: the tail's `finish` says which.
        ParserProgress::Partial { tail, .. } => {
            return Err(tail
                .finish()
                .expect_err("a Partial tail is unfinished or failed"));
        }
        ParserProgress::Ready(data) => data,
    };

    let parsed = parser.finish(data)?;

    // `extent.end` is wire-derived and can exceed `usize` on 32-bit targets,
    // so the bound is tested in `u64` before the conversion.
    let payload_end = parsed
        .bundle
        .blocks
        .get(&1)
        .ok_or(Error::MissingPayload)?
        .extent
        .end;
    let data_len = parsed.data.len() as u64;
    if payload_end >= data_len {
        let needed = payload_end.saturating_add(1).saturating_sub(data_len);
        return Err(Error::InvalidCBOR(CborError::NeedMoreData(
            usize::try_from(needed).unwrap_or(usize::MAX),
        )));
    }

    // A complete bundle's outer break sits at `payload_end` with nothing
    // after.
    let payload_end = usize::try_from(payload_end).expect("payload_end < data_len");
    if parsed.data[payload_end] != 0xFF || payload_end + 1 != parsed.data.len() {
        return Err(Error::AdditionalData);
    }

    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    // The fuzzer found an unbounded `reserve` abort, so the assertion is on
    // graceful failure, not a variant.
    #[test]
    fn oversized_block_length_does_not_abort_the_reserve() {
        let (bundle, full) =
            crate::builder::Builder::new("ipn:1.0".parse().unwrap(), "ipn:2.0".parse().unwrap())
                .with_payload(b"hi".as_slice().into())
                .build(crate::creation_timestamp::CreationTimestamp::now())
                .unwrap();

        // The unknown extension block claims 2^63 body bytes, past
        // `isize::MAX`.
        let payload_start = usize::try_from(bundle.blocks[&1].extent.start).unwrap();
        let mut input = full[..payload_start].to_vec();
        input.extend_from_slice(&[
            0x85, // block: array(5)
            0x18, 0xc0, // block type 192 (unknown)
            0x02, // block number 2
            0x00, // flags
            0x00, // CRC type: none
            0x5b, 0x80, 0, 0, 0, 0, 0, 0, 0, // byte string, 8-byte length 2^63
        ]);

        assert!(
            parse(Bytes::copy_from_slice(&input)).is_err(),
            "an oversized block length must fail gracefully, not abort the process"
        );
    }
}
