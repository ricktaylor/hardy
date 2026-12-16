/*!
The streaming wire parser for BPv7 bundles ([RFC 9171]). [`BundleParser`]
drives the structural decode incrementally; [`parse()`] is the one-shot
convenience over it. Both yield a [`Parsed`] — the authoritative byte
buffer, the structural [`Bundle`], the decoded BPSec OperationSets, the
values of the per-hop blocks and the classification of the blocks this node
cannot process ([`Parsed::classification`], by their flags). Keyed BPSec
validation is layered on top by composing [`crate::checks`] and
[`crate::rewrite`].

[RFC 9171]: https://www.rfc-editor.org/rfc/rfc9171.html
*/

use super::*;

use bytes::{Bytes, BytesMut};
use hardy_cbor::decode::{Error as CborError, Head, Marker, Untagged, parse_exact};
use smallvec::SmallVec;

use crate::{
    block::ExtensionBlock, bundle_age::BundleAge, eid::Eid, error::CaptureFieldErr,
    hop_info::HopInfo, primary_block::PrimaryBlock, reader::PlainReader,
};

struct BlockHeader {
    /// `true` if the block array uses indefinite-length encoding (a trailing
    /// `0xFF` break byte must be consumed after the CRC). `false` for the
    /// definite-length forms (`0x85` = 5 items / no CRC, `0x86` = 6 items /
    /// with CRC), whose item count is validated against `crc_type` by
    /// `from_cbor`.
    is_indefinite: bool,
    number: u64,
    block_type: block::Type,
    flags: block::Flags,
    crc_type: crc::CrcType,
    // Block payload relative to the start of the block
    data_start: u64,
    data_end: u64,
}

impl hardy_cbor::decode::FromCbor for BlockHeader {
    type Error = Error;

    fn from_cbor(data: &[u8]) -> Result<(Self, bool, usize), Self::Error> {
        // Block array head — RFC 9171 §4.3.2: SHALL be a CBOR array with
        // 5 items (no CRC) or 6 items (with CRC); §4.1 carve-out permits
        // indefinite-length. The three legal head bytes are 0x85, 0x86, 0x9F.
        // Anything else is either a non-shortest definite-length form
        // (NotCanonical) or not an array at all. (A tag head never gets
        // this far: the caller's `parse_canonical` rejects it from the
        // first byte.)
        let (is_indefinite, mut offset) = match data.first() {
            Some(&0x85) => (false, 1),
            Some(&0x86) => (false, 1),
            Some(&0x9F) => (true, 1),
            Some(_) => return Err(slow_block_array_error(data)),
            None => return Err(Error::InvalidCBOR(CborError::NeedMoreData(1))),
        };
        let expected_count = data[0];

        let block_type: block::Type = parse_canonical(data, &mut offset, "block type")?;

        let block_number: u64 = parse_canonical(data, &mut offset, "block number")?;
        match (block_number, block_type) {
            (1, block::Type::Payload) => {}
            (0 | 1, _) | (_, block::Type::Primary | block::Type::Payload) => {
                return Err(Error::InvalidBlockNumber(block_number, block_type));
            }
            _ => {}
        }

        let flags: block::Flags = parse_canonical(data, &mut offset, "block flags")?;

        let crc_type: crc::CrcType = parse_canonical(data, &mut offset, "block crc type")?;

        // Definite-length array item count must agree with crc_type.
        // (Indefinite arrays carry no count; the trailing-break consumer
        // enforces termination separately.)
        match (expected_count, crc_type) {
            (0x85, crc::CrcType::None) => {}
            (0x86, t) if !matches!(t, crc::CrcType::None) => {}
            (0x9F, _) => {}
            _ => return Err(Error::InvalidCBOR(CborError::AdditionalItems)),
        }

        // Block-type-specific data byte string head. RFC 9171 §4.3.2 is
        // categorical for this field: "a single definite-length CBOR byte
        // string, i.e., a CBOR byte string that is not of indefinite length"
        // — a specific override of §4.1's general "indefinite-length items
        // are not prohibited" carve-out. The `Bytes(None)` rejection below is
        // therefore deliberate and spec-backed: do not relax it to
        // accept-and-canonicalise. §4.1's separate "MAY accept ... and
        // transform it into conformant BP structure" robustness clause is
        // intentionally not exercised — a definite extent is also what makes
        // zero-copy payload ranges and sequential payload spooling possible.
        // The primary block is the opposite case: no §4.3.2-style override
        // applies there, §4.1 governs, and a non-canonical primary is
        // tolerated (see `bpsec::rfc9173::canonical_primary`). Pinned by
        // `tests/parse.rs`.
        //
        // Appendix B permits an optional `#6.24` tag (CBOR-embedded
        // content); no other tags are allowed. This is the one grammar
        // position where a tag is legal at all, so it cannot ride the
        // `Untagged`-based `parse_canonical`; the tag-run guard is
        // hand-rolled instead. The only shortest-form encoding of tag 24
        // is `D8 18` (non-shortest forms fail the `!s` check below), so
        // any other tag head — or a second consecutive tag — is rejected
        // from at most three bytes, never reading an adversarial tag run.
        // A buffer truncated inside a possible `D8 18` prefix must fall
        // through to the `Head` parse below so a streamed caller gets
        // `NeedMoreData`, not a premature `NotCanonical`.
        if let Some(first @ 0xC0..=0xDB) = data.get(offset)
            && (*first != 0xD8
                || matches!(data.get(offset + 1), Some(b) if *b != 0x18)
                || matches!(data.get(offset + 2), Some(0xC0..=0xDB)))
        {
            return Err(Error::NotCanonical);
        }
        let (marker, s, l): (Head, bool, usize) =
            hardy_cbor::decode::parse(&data[offset..]).map_field_err::<Error>("block data")?;
        if !s {
            return Err(Error::InvalidField {
                field: "block data",
                source: Box::new(Error::NotCanonical),
            });
        }
        offset = offset
            .checked_add(l)
            .ok_or(Error::InvalidCBOR(CborError::TooBig))?;
        // The guard above already narrows the tags to `[]` or `[24]`;
        // this stays as the normative statement of what is accepted.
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

/// The blocks this node can't process, classified in [`BundleParser::finish`]
/// into [`Parsed::classification`] by what the caller may do about them, and
/// the deletion one of them may demand: `Type::Unrecognised` blocks (A1),
/// BCBs with an unsupported security operation (A2), and plaintext BIBs with
/// an unsupported security operation (A3). BCB-encrypted BIBs aren't visible
/// here — their bodies are ciphertext; they surface once decrypted. Pure
/// classification: the caller decides whether to honour the `*_deletable`
/// lists.
#[derive(Debug, Default)]
pub struct Classification {
    /// Unrecognised blocks flagged `delete_block_on_failure`. The caller
    /// decides whether to honour the request (schedule them for removal).
    pub unrecognised_deletable: SmallVec<[u64; 4]>,
    /// Plaintext BIB blocks with an unsupported security operation, flagged
    /// `delete_block_on_failure`. The caller decides whether to honour the
    /// request (schedule them for removal). A plaintext BIB with an
    /// unsupported security operation, listed here or not, is one the keyed
    /// checks cannot check.
    pub bib_deletable: SmallVec<[u64; 4]>,
    /// At least one unrecognised (non-security) block had
    /// `report_on_failure` set.
    pub report_unsupported_block: bool,
    /// At least one BCB/BIB carrying an unsupported security operation had
    /// `report_on_failure` set.
    pub report_unsupported_security: bool,
    /// The bundle's deletion, where a block this node can't process sets
    /// `delete_bundle_on_failure`: `Error::Unsupported(n)` for an A1 block,
    /// or the error of the security block's first unsupported operation, such
    /// as [`UnrecognisedContext`](bpsec::Error::UnrecognisedContext), for an
    /// A2/A3 block, so the caller can tell the two kinds apart; an A1 block's
    /// before an A2 block's before an A3 block's, and within a kind the
    /// lowest-numbered such block's. The facts beside it are complete, so a caller
    /// reporting the deletion still sees which blocks request a status
    /// report: RFC 9171 §5.6 Step 4 reports, then deletes.
    pub delete_bundle: Option<Error>,
}

/// A successfully-parsed [`Bundle`] paired with the authoritative
/// `Bytes` buffer the parser owns (the source of truth that the
/// returned `Bundle::blocks` extent/data offsets index into), its
/// decoded BPSec OperationSet maps (BCBs and BIBs, keyed by block
/// number), its [`PerHopFields`] and the classification of the blocks
/// this node can't process ([`classification`](Self::classification)).
/// Returned by [`BundleParser::finish`] and [`parse()`].
///
/// Slice with `&parsed.data[block.payload_range()]` (or `block.extent`)
/// using [`data`](Self::data) rather than a separate copy of the input —
/// for the single-`push()` / one-shot [`parse()`] path this is the input
/// verbatim, but the multi-`push()` streaming path freezes the
/// concatenated staging buffer, so the offsets are only meaningful
/// against *that* buffer.
pub struct Parsed {
    /// The authoritative byte buffer the returned block offsets index into.
    pub data: Bytes,
    /// The structural bundle (primary block + blocks map).
    pub bundle: Bundle,
    /// Decoded BCB OperationSets, keyed by BCB block number.
    pub bcbs: HashMap<u64, bpsec::bcb::OperationSet>,
    /// Decoded BIB OperationSets, keyed by BIB block number.
    pub bibs: HashMap<u64, bpsec::bib::OperationSet>,
    /// The per-hop blocks, decoded where no BCB covers them.
    pub per_hop: PerHopFields,
    /// The blocks this node can't process, classified by their flags in
    /// [`BundleParser::finish`], and the deletion one of them may demand
    /// ([`Classification::delete_bundle`]), which the caller takes.
    pub classification: Classification,
}

/// Classifies the blocks this node can't process (§A), for
/// [`BundleParser::finish`]. The deletion verdict is an A1 block's before
/// an A2 block's before an A3 block's, and within a kind the
/// lowest-numbered such block's, so it does not depend on the maps'
/// iteration order.
fn classify(
    blocks: &HashMap<u64, block::Block>,
    bcbs: &HashMap<u64, bpsec::bcb::OperationSet>,
    bibs: &HashMap<u64, bpsec::bib::OperationSet>,
) -> Classification {
    let mut classification = Classification::default();
    // The lowest-numbered block of the current kind that demands the
    // bundle's deletion.
    fn lowest(deletes: &mut Option<u64>, block_number: u64) {
        *deletes = Some(deletes.map_or(block_number, |n| n.min(block_number)));
    }

    // A1 — unrecognised blocks.
    let mut deletes = None;
    for (&block_number, block) in blocks {
        if !matches!(block.block_type, block::Type::Unrecognised(_)) {
            continue;
        }
        if block.flags.report_on_failure {
            classification.report_unsupported_block = true;
        }
        if block.flags.delete_bundle_on_failure {
            lowest(&mut deletes, block_number);
        } else if block.flags.delete_block_on_failure {
            classification.unrecognised_deletable.push(block_number);
        }
    }
    if let Some(block_number) = deletes {
        classification.delete_bundle = Some(Error::Unsupported(block_number));
    }

    // A2 — BCBs with an unsupported security operation.
    let mut deletes = None;
    for (&bcb_block_number, ops) in bcbs {
        if ops.unsupported_error().is_none() {
            continue;
        }
        let flags = &blocks
            .get(&bcb_block_number)
            .expect("the parse's BCB is in its blocks")
            .flags;
        if flags.report_on_failure {
            classification.report_unsupported_security = true;
        }
        if flags.delete_bundle_on_failure {
            lowest(&mut deletes, bcb_block_number);
        }
    }
    if classification.delete_bundle.is_none()
        && let Some(bcb_block_number) = deletes
    {
        classification.delete_bundle = bcbs[&bcb_block_number].unsupported_error().map(Into::into);
    }

    // A3 — plaintext BIBs with an unsupported security operation.
    let mut deletes = None;
    for (&bib_block_number, ops) in bibs {
        if ops.unsupported_error().is_none() {
            continue;
        }
        let flags = &blocks
            .get(&bib_block_number)
            .expect("the parse's BIB is in its blocks")
            .flags;
        if flags.report_on_failure {
            classification.report_unsupported_security = true;
        }
        if flags.delete_bundle_on_failure {
            lowest(&mut deletes, bib_block_number);
        } else if flags.delete_block_on_failure {
            classification.bib_deletable.push(bib_block_number);
        }
    }
    if classification.delete_bundle.is_none()
        && let Some(bib_block_number) = deletes
    {
        classification.delete_bundle = bibs[&bib_block_number].unsupported_error().map(Into::into);
    }

    classification
}

/// A bundle's RFC 9171 §4.4 per-hop blocks: the Previous Node, Bundle Age
/// and Hop Count blocks.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct PerHopFields {
    /// The Previous Node block's node ID (§4.4.1).
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "ExtensionBlock::is_absent")
    )]
    pub previous_node: ExtensionBlock<Eid>,
    /// The Bundle Age block's age (§4.4.2).
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "ExtensionBlock::is_absent")
    )]
    pub bundle_age: ExtensionBlock<BundleAge>,
    /// The Hop Count block's limit and count (§4.4.3).
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "ExtensionBlock::is_absent")
    )]
    pub hop_count: ExtensionBlock<HopInfo>,
}

impl PerHopFields {
    /// Reads the per-hop blocks among `blocks`: one a BCB covers is
    /// [`Encrypted`](ExtensionBlock::Encrypted), and the others are decoded from
    /// the bytes `data` their extents index into. Data that does not decode
    /// as §4.4 defines it makes the bundle malformed (RFC 9171 §5.6 Step 3):
    /// [`Error::MalformedBlock`].
    pub fn from_blocks(blocks: &HashMap<u64, block::Block>, data: &[u8]) -> Result<Self, Error> {
        let mut fields = Self::default();
        for (&block_number, block) in blocks {
            match block.bcb {
                Some(bcb) => fields.set_encrypted(block.block_type, bcb),
                None => {
                    if let Some(body) = block.payload(data) {
                        fields.decode_block(block_number, block, body)?;
                    }
                }
            }
        }
        Ok(fields)
    }

    // `decode` for a block of a bundle, whose decode error names the block:
    // `decode` itself cannot, as an `ExtensionEditor` insert has no block
    // number yet. A Previous Node that decodes but is not a node ID is not
    // malformed data, so its error is returned unwrapped.
    pub(crate) fn decode_block(
        &mut self,
        block_number: u64,
        block: &block::Block,
        data: &[u8],
    ) -> Result<(), Error> {
        self.decode(block.block_type, data)
            .map_err(|error| match error {
                Error::InvalidPreviousNodeId(_) => error,
                source => Error::MalformedBlock {
                    block_number,
                    block_type: block.block_type,
                    source: Box::new(source),
                },
            })
    }

    fn set_encrypted(&mut self, block_type: block::Type, bcb: u64) {
        match block_type {
            block::Type::PreviousNode => self.previous_node = ExtensionBlock::Encrypted { bcb },
            block::Type::BundleAge => self.bundle_age = ExtensionBlock::Encrypted { bcb },
            block::Type::HopCount => self.hop_count = ExtensionBlock::Encrypted { bcb },
            _ => {}
        }
    }

    /// Decodes `data` as a `block_type` block's data into its field, as RFC
    /// 9171 §4.4 defines it: a Previous Node, Bundle Age or Hop Count block,
    /// which becomes [`Decoded`](ExtensionBlock::Decoded).
    /// A Previous Node's endpoint must be a node ID (§4.4.1), the EID of a
    /// singleton endpoint (§4.2.5.2): an ipn EID (§4.2.5.1.2) or a dtn EID
    /// whose demux does not begin with `~` (§4.2.5.1.1), but not the null
    /// endpoint, which has no members, nor a LocalNode EID, which RFC 9758
    /// §5.4 bars from any part of a bundle that leaves its node. Any other
    /// endpoint of these schemes fails with [`Error::InvalidPreviousNodeId`],
    /// and one of an unrecognised scheme passes, its singleton rule being
    /// unknown here. Any other type's data is opaque, and left alone.
    pub fn decode(&mut self, block_type: block::Type, data: &[u8]) -> Result<(), Error> {
        match block_type {
            block::Type::PreviousNode => {
                let previous_node: Eid = parse_exact(data)?;
                match &previous_node {
                    Eid::LegacyIpn { .. } | Eid::Ipn { .. } | Eid::Unknown { .. } => {}
                    Eid::Dtn { service_name, .. } if !service_name.starts_with('~') => {}
                    Eid::Null | Eid::LocalNode(_) | Eid::Dtn { .. } => {
                        return Err(Error::InvalidPreviousNodeId(previous_node));
                    }
                }
                self.previous_node = ExtensionBlock::Decoded(previous_node);
            }
            block::Type::BundleAge => self.bundle_age = ExtensionBlock::Decoded(parse_exact(data)?),
            block::Type::HopCount => self.hop_count = ExtensionBlock::Decoded(parse_exact(data)?),
            _ => {}
        }
        Ok(())
    }
}

enum State {
    Start,
    PrimaryBlock(usize),
    Blocks(usize),
    Done,
    /// Headers + all BPSec blocks parsed, and the payload block's tail is
    /// the caller's: not complete in the buffer, or failed on what is.
    /// Terminal, like `Done`, but `push` reports it as
    /// [`ParserProgress::Partial`].
    Partial,
}

/// The outcome of a [`BundleParser::push`] call.
///
/// Through the header region a push answers [`NeedMore`](Self::NeedMore).
/// Once the payload block's header has parsed, a push is terminal:
/// [`Ready`](Self::Ready) if the bundle is complete through the outer break
/// and its payload trailer verifies, else [`Partial`](Self::Partial), whose
/// tail owns the rest of the payload block and its verdict.
pub enum ParserProgress {
    /// The header region is incomplete: more input is required before
    /// parsing can continue. Carries a lower-bound hint for the number of
    /// additional bytes to feed next.
    NeedMore(usize),
    /// Parsing is complete and the payload trailer verified. Carries the
    /// concatenation of all bytes received via `push()` as a single contiguous
    /// `Bytes`. Yielded exactly once.
    Ready(Bytes),
    /// Headers and all BPSec blocks are parsed; the rest of the payload block
    /// is the tail's. `consumed` is everything received so far — headers plus
    /// any of the payload block, possibly all of it and more; pass it to
    /// [`BundleParser::finish`] to obtain the (header-only) [`Parsed`] index —
    /// in that `Parsed` the payload block's `extent` may over-claim and
    /// `data` holds only `consumed`.
    ///
    /// The caller owns the rest of the stream from here: it drains the
    /// remaining bytes (e.g. from the CLA segment stream) and persists them.
    /// `tail` is a synchronous continuation, already fed what `consumed` holds
    /// of the payload block; feed it each subsequent run of bytes via
    /// [`PayloadTail::push`] to carry the payload CRC and the block/outer-break
    /// checks to completion. The tail may already have failed on the bytes in
    /// `consumed` — a CRC mismatch, a malformed break, bytes after the outer
    /// break — in which case its next `push`, or its `finish`, reports that.
    /// Yielded at most once; do not `push` the parser after it.
    Partial { consumed: Bytes, tail: PayloadTail },
}

/// Synchronous continuation that carries a payload block's CRC and termination
/// checks: over the bytes the parser's buffer already holds, then across the
/// streamed rest. Handed back in [`ParserProgress::Partial`], already fed what
/// `consumed` holds of the payload block — and failed, if those bytes failed a
/// check. The caller pushes each subsequent run of bytes through
/// [`push`](Self::push); the continuation feeds the running CRC
/// (entering the CRC-value field as zeros per RFC 9171 §4.2.2), validates the
/// block-level and outer `0xFF` breaks, verifies the CRC, and reports when the
/// bundle is complete. It performs no I/O and owns no storage — persisting the
/// drained bytes is the caller's job.
pub struct PayloadTail {
    /// `None` when the payload block declared no CRC; otherwise pre-fed the
    /// block header + body prefix, and consumed by `verify_crc`.
    digest: Option<crc::Digest>,
    crc_type: crc::CrcType,
    is_indefinite: bool,
    phase: TailPhase,
    /// Body bytes not yet seen (decrements through the `Body` phase).
    body_remaining: u64,
    /// Total bytes still expected, through the outer `0xFF` break.
    remaining: u64,
    /// Captured wire CRC value bytes (`crc_value[..crc_value_len]`).
    crc_value: [u8; 4],
    crc_filled: usize,
    /// A check that failed on the bytes the parser fed in: reported once, by
    /// the next `push` or by `finish`.
    failure: Option<Error>,
}

/// Where in the post-`consumed` byte stream a [`PayloadTail`] currently is.
enum TailPhase {
    /// Consuming the rest of the payload body (fed to the digest).
    Body,
    /// Expecting the 1-byte CRC byte-string head (`0x42`/`0x44`).
    CrcHead,
    /// Capturing the CRC value bytes (not fed to the digest — zeros were).
    CrcValue,
    /// Expecting the block array's `0xFF` break (indefinite-length blocks only).
    BlockBreak,
    /// Expecting the bundle's outer `0xFF` break.
    OuterBreak,
    /// Bundle complete; any further bytes are trailing data.
    Done,
}

/// Wire width of the CRC value for `crc_type` (0 if none).
fn crc_value_len(crc_type: crc::CrcType) -> usize {
    match crc_type {
        crc::CrcType::CRC16_X25 => 2,
        crc::CrcType::CRC32_CASTAGNOLI => 4,
        _ => 0,
    }
}

/// CBOR byte-string head for the CRC value (`0x42` for CRC-16, `0x44` for
/// CRC-32). Only meaningful — and only consulted — when a CRC is present.
fn crc_head_byte(crc_type: crc::CrcType) -> u8 {
    match crc_type {
        crc::CrcType::CRC16_X25 => 0x42,
        crc::CrcType::CRC32_CASTAGNOLI => 0x44,
        _ => 0,
    }
}

/// The phase that follows the payload body, given the trailer shape.
fn after_body(crc_type: crc::CrcType, is_indefinite: bool) -> TailPhase {
    if !matches!(crc_type, crc::CrcType::None) {
        TailPhase::CrcHead
    } else if is_indefinite {
        TailPhase::BlockBreak
    } else {
        TailPhase::OuterBreak
    }
}

impl PayloadTail {
    fn new(
        digest: Option<crc::Digest>,
        crc_type: crc::CrcType,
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

    // Feeds the bytes the parser's buffer already holds, and returns whether
    // they complete the bundle. A check that fails on them is kept rather
    // than returned, so the parser still hands the tail back; the next `push`
    // or `finish` reports it.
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

    /// Payload block-type-specific data bytes not yet seen — the target's
    /// own content, excluding the CRC and break trailer. A caller feeding a
    /// per-target digest (e.g. a deferred payload BIB) reads this before and
    /// after each [`push`](Self::push) to slice the body prefix of the run
    /// out from the trailer: the body is always consumed from the front, so
    /// `body_remaining` before minus after is the run's leading body length.
    pub fn body_remaining(&self) -> u64 {
        self.body_remaining
    }

    /// Feed the next run of streamed bytes. Returns `true` once the bundle is
    /// complete (body drained, CRC verified, breaks consumed). Errors on a CRC
    /// mismatch ([`crc::Error::IncorrectCrc`]), a malformed trailer
    /// ([`Error::NotCanonical`]), or bytes after the outer break
    /// ([`Error::AdditionalData`]). On `Ok`, the whole run belonged to the
    /// bundle and should be persisted by the caller. A tail handed back
    /// already failed reports that failure here. After an `Err` the tail
    /// must not be pushed again: its state past the failure is unspecified.
    /// Every caller settles on the first `Err`.
    pub fn push(&mut self, mut bytes: &[u8]) -> Result<bool, Error> {
        if let Some(failure) = self.failure.take() {
            return Err(failure);
        }
        let start = bytes.len();
        while let Some(&b) = bytes.first() {
            match self.phase {
                TailPhase::Body => {
                    // `Body` is only entered with `body_remaining > 0`, so this
                    // consumes at least one byte and makes progress. A
                    // remainder beyond `usize` is longer than any slice.
                    let take = usize::try_from(self.body_remaining)
                        .map_or(bytes.len(), |remaining| remaining.min(bytes.len()));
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

    /// Assert the bundle completed. Errors with the failure a tail handed back
    /// already failed carries, else with `NeedMoreData` (the still-outstanding
    /// count) if the stream ended before the outer break — i.e. the bundle was
    /// truncated.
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

    /// Transition out of the `Body` phase, running the CRC verification eagerly
    /// when the next thing expected is the outer break (no CRC / no block break
    /// between here and it).
    fn enter_after_body(&mut self) -> Result<(), Error> {
        self.phase = after_body(self.crc_type, self.is_indefinite);
        if matches!(self.phase, TailPhase::OuterBreak) {
            self.verify_crc()?;
        }
        Ok(())
    }

    /// Compare the accumulated digest against the captured wire value. A no-op
    /// when the block declared no CRC. Consumes the digest so it runs once.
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

    /// RFC 9171 §4.4: PreviousNode, BundleAge, and HopCount blocks
    /// MUST appear at most once per bundle. Tracked as a small set
    /// during the streaming walk: a type already in the set is a
    /// duplicate. `finish` reads the Bundle Age's presence from it
    /// (§4.4.2).
    unique_types: HashSet<block::Type>,

    /// Block numbers of every BIB encountered, recorded in walk
    /// order. BIBs are NOT parsed inline because a BIB may itself be
    /// the target of a BCB — in which case its body is ciphertext,
    /// not a valid OperationSet, and we can't decrypt without keys.
    /// `finish()` resolves this after BCBs are processed: BIBs that
    /// aren't BCB-protected get parsed and validated (body range
    /// recovered from `bundle.blocks[n].extent + .data`); BCB-protected
    /// BIBs are skipped and trigger a `BibCoverage::Maybe` sweep on
    /// the remaining BCB-covered blocks. Empty (no allocation) for
    /// bundles with no BIBs.
    pending_bibs: SmallVec<[u64; 4]>,

    /// Parsed BCB OperationSets for every BCB encountered, keyed by
    /// BCB block number. BCB bodies are always plaintext (the ASB
    /// describes what the BCB encrypts; the ASB itself isn't encrypted),
    /// so we can parse them inline during `parse_blocks`. Consumed by
    /// `finish()` for BCB cross-block validation and to mark BCB
    /// coverage on target blocks before the BIB pass runs.
    bcbs: HashMap<u64, bpsec::bcb::OperationSet>,

    /// Set when the payload block's tail is the caller's — not complete in
    /// the buffer, or failed on what is: the CRC continuation, fed whatever
    /// of the payload block arrived, that `push` hands out in
    /// [`ParserProgress::Partial`]. `None` on every other path.
    deferred: Option<PayloadTail>,
}

impl Default for BundleParser {
    fn default() -> Self {
        Self::new(4096)
    }
}

impl BundleParser {
    /// Creates a parser that grows its internal buffer in `chunk_size`-byte
    /// increments. [`Default`] uses 4096.
    pub fn new(chunk_size: usize) -> Self {
        Self {
            chunk_size,
            data: None,
            state: State::Start,
            bundle: None,
            unique_types: HashSet::with_capacity(3),
            pending_bibs: SmallVec::new(),
            bcbs: HashMap::new(),
            deferred: None,
        }
    }

    /// Feeds the next run of bytes and advances parsing, returning a
    /// [`ParserProgress`] — see there for when a push is terminal.
    ///
    /// # Panics
    ///
    /// Panics if called again after a terminal `Ready`/`Partial` result.
    pub fn push(&mut self, data_in: Bytes) -> Result<ParserProgress, Error> {
        // If we have a cached buffer, extend with data_in and take it out for parsing.
        // Otherwise leave cached = None and parse against data_in directly.
        let cached = self.data.take().map(|mut buf| {
            buf.extend_from_slice(&data_in);
            buf
        });

        // `data` borrows from cached (a local) or data_in (a local) — never from self.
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
                // Terminal state reached (Ok only ever returned at Done or
                // Partial). Hand back the consumed bytes as a single contiguous
                // Bytes:
                //   - multi-chunk: freeze the cached BytesMut (zero-copy)
                //   - single-chunk: the original data_in
                let bytes = match cached {
                    Some(buf) => buf.freeze(),
                    None => data_in,
                };
                match self.state {
                    // The payload block's tail is the caller's: hand it the
                    // continuation `parse_blocks` stashed, fed what the buffer
                    // holds of the block.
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
            // `NeedMoreData` may surface directly (from `parse_start` /
            // `parse_blocks`) or wrapped in `InvalidField` field labels (when a
            // primary/extension field straddles a chunk boundary and bubbles up
            // through `parse_canonical`). Either is "feed me more", not a hard
            // error — `need_more` unwraps the field-label chain to find it.
            Err(e) => {
                if let Some(more) = need_more(&e) {
                    // First-time materialisation if we don't have a cache yet.
                    // try_into_mut is zero-copy when refcount=1.
                    let mut buf = cached.unwrap_or_else(|| match data_in.try_into_mut() {
                        Ok(b) => b,
                        Err(orig) => BytesMut::from(orig.as_ref()),
                    });
                    // `more` is a wire-derived shortfall (a block can claim a
                    // body far larger than any bundle we would accept), so it is
                    // only a growth hint — never an allocation size. Reserving it
                    // verbatim lets a hostile length abort the process before the
                    // caller's own size cap is consulted. Grow by at most one
                    // `chunk_size`; the buffer still fills from the bytes that
                    // actually arrive on later pushes.
                    buf.reserve(more.min(self.chunk_size));
                    self.data = Some(buf);
                    Ok(ParserProgress::NeedMore(more))
                } else {
                    Err(e)
                }
            }
        }
    }

    /// The primary block, once its CRC and the RFC 9171 §4.2.3 flag rules
    /// have passed: from the push that parses it on, whether or not a later
    /// block parses.
    pub fn primary(&self) -> Option<&PrimaryBlock> {
        self.bundle.as_ref().map(|bundle| &bundle.primary)
    }

    /// Drains the parser into the final bundle index plus the BIB and
    /// BCB `OperationSet`s decoded along the way. Returning the
    /// OperationSets lets the keyed BPSec filter skip a full CBOR
    /// re-decode of every BIB/BCB body (see `bpv7/docs/TODO.md` M1).
    /// Bundles with no BPSec return empty maps. The per-hop blocks are read
    /// into [`Parsed::per_hop`], decoded where no BCB covers them, and one whose data does
    /// not decode as RFC 9171 §4.4 defines it makes the bundle malformed
    /// (§5.6 Step 3), as does a zero creation time without a Bundle Age
    /// block ([`Error::MissingBundleAge`], §4.4.2). The blocks this node
    /// can't process are classified into [`Parsed::classification`], at a
    /// complete and at a headers-only parse alike.
    ///
    /// `data` should be the buffer this parser handed back from
    /// [`push`](Self::push) — the [`ParserProgress::Ready`] buffer, or the
    /// [`ParserProgress::Partial`] `consumed` buffer. It is moved through
    /// `finish` and returned in the [`Parsed`] result so callers have a single
    /// authoritative byte source for the returned offsets — slicing their own
    /// copy of the input risks aliasing against a different buffer in the
    /// streaming case.
    ///
    /// After a [`ParserProgress::Partial`] the returned [`Parsed`] is
    /// header-only: `data` holds just `consumed` and the payload block's
    /// `extent` over-claims (its `end` lies beyond `data`). The keyless BPSec
    /// structural checks `finish` runs are header-only, so this is sound; the
    /// payload body — and its CRC — are the streaming caller's to validate.
    ///
    /// # Errors
    ///
    /// Every failure comes back with the bundle's [`PrimaryBlock`], whose
    /// CRC and flags have passed, as [`primary`](Self::primary) returns it.
    ///
    /// # Panics
    ///
    /// Panics if called before [`push`](Self::push) has returned a terminal
    /// [`ParserProgress::Ready`] or [`ParserProgress::Partial`] result.
    // The error carries the primary block by value, for a caller that
    // reports the bundle.
    #[allow(clippy::result_large_err)]
    pub fn finish(mut self, data: Bytes) -> Result<Parsed, (PrimaryBlock, Error)> {
        assert!(
            matches!(self.state, State::Done | State::Partial),
            "finish called before parser reached a terminal state"
        );
        let bibs = if !self.bcbs.is_empty() || !self.pending_bibs.is_empty() {
            self.validate_bpsec_structure(&data)
        } else {
            Ok(HashMap::new())
        };
        let bundle = self
            .bundle
            .expect("terminal state guarantees self.bundle is populated");
        let bibs = match bibs {
            Ok(bibs) => bibs,
            Err(error) => return Err((bundle.primary, error)),
        };

        // RFC 9171 §4.4.2: a bundle whose creation time is zero MUST carry
        // a Bundle Age block, readable here or not.
        if bundle.primary.requires_bundle_age()
            && !self.unique_types.contains(&block::Type::BundleAge)
        {
            return Err((bundle.primary, Error::MissingBundleAge));
        }

        // Decoded once BCB coverage is known: a BCB-covered block holds
        // ciphertext, for its acceptor to decode.
        let per_hop = match PerHopFields::from_blocks(&bundle.blocks, &data) {
            Ok(per_hop) => per_hop,
            Err(error) => return Err((bundle.primary, error)),
        };
        let classification = classify(&bundle.blocks, &self.bcbs, &bibs);
        Ok(Parsed {
            data,
            bundle,
            bcbs: self.bcbs,
            bibs,
            per_hop,
            classification,
        })
    }

    /// Cross-block structural validation of every BIB / BCB against
    /// the keyless rules from RFC 9172 §3.7 and §3.9. BCBs are processed
    /// first so each block's BCB-coverage is known, then BIBs (skipping any
    /// that are BCB-encrypted — their bodies are ciphertext and we can't
    /// decode the OperationSet without keys). BCB-protected BIBs trigger a
    /// `BibCoverage::Maybe` sweep on the remaining BCB-covered blocks.
    ///
    /// All errors map to existing `bpsec::Error` variants — no new
    /// error surface. As a side effect, populates `Block::bib` and
    /// `Block::bcb` on every targeted block so downstream filters
    /// can query coverage directly off the block index. Drains
    /// `self.pending_bibs` and returns the freshly-decoded BIB
    /// `OperationSet`s so the keyed BPSec filter can reuse them
    /// without re-decoding; `self.bcbs` is borrowed and left intact
    /// for `finish()` to hand back to the caller.
    fn validate_bpsec_structure(
        &mut self,
        data: &[u8],
    ) -> Result<HashMap<u64, bpsec::bib::OperationSet>, Error> {
        let pending_bibs = core::mem::take(&mut self.pending_bibs);
        let bundle = self
            .bundle
            .as_mut()
            .expect("Done state guarantees self.bundle is populated");

        // BCB pass — tracks targets cross-BCB so the "block at most
        // one BCB target" rule (§3.9) is checked while we walk.
        // Borrow the bcbs map so we can hand it back to the caller
        // intact at the end.
        for (bcb_block_number, ops) in &self.bcbs {
            // Per-OperationSet rules (including §3.9 duplicate-target
            // check via the already-stamped .bcb fields). Single source
            // of truth shared with the post-decrypt keyed filter.
            ops.check(
                *bcb_block_number,
                &PlainReader {
                    blocks: &bundle.blocks,
                    source_data: data,
                },
            )?;

            // Stamp each target. OperationSet::check has already verified
            // every target exists and is not claimed by a different BCB.
            for &target_number in ops.operations.keys() {
                bundle
                    .blocks
                    .get_mut(&target_number)
                    .expect("OperationSet::check verified every target exists")
                    .bcb = Some(*bcb_block_number);
            }
        }

        // BIB pass — BCB coverage on every block is now settled, so
        // we can tell which BIBs we can decode and which are
        // ciphertext. Decode the plaintext ones, validate their
        // targets, stash them for the caller, and remember whether any
        // were skipped.
        let mut bibs = HashMap::with_capacity(pending_bibs.len());
        let mut has_undecryptable_bibs = false;
        for bib_block_number in pending_bibs {
            let bib_block = bundle
                .blocks
                .get(&bib_block_number)
                .expect("BIB memoised but missing from bundle.blocks");
            if bib_block.bcb.is_some() {
                // BCB-protected BIB — body is ciphertext, can't decode
                // without keys. Defer to the Maybe-sweep below.
                has_undecryptable_bibs = true;
                continue;
            }

            // Body recovered from the block index — no need for the parser
            // to have stashed it separately. A BIB precedes the payload
            // block, so its body is in `data`.
            let body = bib_block.payload(data).ok_or(CborError::TooBig)?;
            let mut o = 0;
            let ops: bpsec::bib::OperationSet = parse_canonical(body, &mut o, "BIB operation set")
                .map_err(|source| Error::MalformedBlock {
                    block_number: bib_block_number,
                    block_type: bib_block.block_type,
                    source: Box::new(source),
                })?;
            debug_assert_eq!(o, body.len());

            // Per-OperationSet rules (including §2.6 duplicate-target
            // check via the already-stamped .bib fields). Single source
            // of truth shared with the post-decrypt keyed filter.
            ops.check(
                bib_block_number,
                &PlainReader {
                    blocks: &bundle.blocks,
                    source_data: data,
                },
            )?;

            // Stamp each target. OperationSet::check has already verified
            // every target exists and is not claimed by a different BIB.
            for &target_number in ops.operations.keys() {
                bundle
                    .blocks
                    .get_mut(&target_number)
                    .expect("OperationSet::check verified every target exists")
                    .bib = block::BibCoverage::Some(bib_block_number);
            }

            bibs.insert(bib_block_number, ops);
        }

        // Encrypted BIBs whose targets we couldn't read: every BCB-covered
        // non-security block whose BIB coverage is still `None` becomes
        // `Maybe`. A block no BCB covers stays `None`. As built under RFC
        // 9172 §3.9 ("when adding a BCB"), an encrypted BIB targets only
        // blocks a BCB also covers: a BIB whose targets a new BCB matches
        // is encrypted with them, and a partially matched one is split so
        // only the matched results move to an encrypted BIB. Two later
        // states break that: a security acceptor that decrypts a target but
        // not the BIB over it (RFC 9172 §5.1.1 permits partial acceptance,
        // and `bpsec::edit::remove_encryption` does exactly this for one
        // target), and a non-conformant sender. An edit to such a block
        // breaks the hidden signature, which fails closed at the downstream
        // key-holder. A Previous Node or Bundle Age block is never marked:
        // no valid bundle has an encrypted BIB over one, since only the
        // forwarder that inserted the block can source an operation on it,
        // and RFC 9172 §3.9 forbids it a BIB and then a BCB on one target. A
        // reader without the BIB's key so treats either as covered by none;
        // a keyed one that decrypts such a BIB stamps the coverage, and the
        // operation it reveals is the caller's policy. The Hop Count is
        // marked, since a signature on a count no node has incremented can
        // stand (its increment is a SHOULD, RFC 9171 §4.4.3).
        if has_undecryptable_bibs {
            for block in bundle.blocks.values_mut() {
                // Compared by encoding, so an alias of either type counts.
                let per_hop = block.block_type == block::Type::PreviousNode
                    || block.block_type == block::Type::BundleAge;
                if block.bcb.is_some()
                    && !per_hop
                    && !matches!(
                        block.block_type,
                        block::Type::BlockIntegrity | block::Type::BlockSecurity
                    )
                    && matches!(block.bib, block::BibCoverage::None)
                {
                    block.bib = block::BibCoverage::Maybe;
                }
            }
        }

        Ok(bibs)
    }

    fn parse_start(&mut self, data: &[u8]) -> Result<usize, Error> {
        // Bundle outer array head. RFC 9171 §4.1: a bundle SHALL be
        // represented as a CBOR *indefinite-length* array, so the only
        // conformant first byte is 0x9F. A definite-length outer array is
        // therefore non-conformant — and §4.1 explicitly lets an
        // implementation "MAY discard any sequence of bytes that does not
        // conform", which is what we do (the match below maps a
        // definite-length head to NotCanonical).
        //
        // §4.1 also grants a MAY-*accept* carve-out (definite-length arrays
        // are its worked example): an implementation may accept the
        // non-conformant bytes and "transform [them] into conformant BP
        // structure before processing", the transform itself being out of
        // scope. We deliberately decline it. It is optional; every real
        // BPv7 encoder emits the indefinite form; and the RFC's model is a
        // transform pre-pass, not a second framing mode — whereas the outer
        // 0xFF break is load-bearing both here (loop termination) and in
        // parse() (the completeness check). If a definite-length sender ever
        // turns up, add a normalisation shim in front of BundleParser
        // rather than making this parser bimodal.
        //
        // Note the asymmetry with BlockHeader, which accepts 0x85/0x86/0x9F:
        // individual block arrays MAY be definite OR indefinite (§4.1's
        // deterministic-encoding rule, "indefinite-length items are not
        // prohibited"). Only the *outer* array is pinned to indefinite.
        //
        // Appendix B's CDDL `bpv7_start = bundle / #6.55799(bundle)` is
        // informational and "the textual representation rules" on conflict,
        // so the self-describing CBOR tag (0xD9D9F7) is rejected here too.
        //
        // This is the first gate every datagram crosses, so under
        // adversarial traffic each malformed packet is rejected here: the
        // classification works from the single byte and the error variants
        // carry no owned data, keeping the reject path free of heap
        // allocation.
        let offset = match data.first() {
            None => return Err(Error::InvalidCBOR(CborError::NeedMoreData(1))),
            Some(0x9F) => 1,
            // Major type 4, definite length: a canonical-encoding violation
            // of §4.1's indefinite-length requirement, not a non-bundle.
            Some(0x80..=0x9B) => return Err(Error::NotCanonical),
            // CBOR unsigned integer 6 == the version byte opening an
            // RFC 5050 primary block.
            Some(0x06) => return Err(Error::PossibleBpv6),
            // Anything else — including a tag wrapper — cannot start a
            // bundle at all.
            Some(first) => return Err(Error::NotABundle(*first)),
        };
        self.state = State::PrimaryBlock(offset);
        self.parse_primary(data, offset)
    }

    fn parse_primary(&mut self, data: &[u8], mut offset: usize) -> Result<usize, Error> {
        let block_start = offset;
        let primary: PrimaryBlock = parse_canonical(data, &mut offset, "primary block")
            .map_err(|e| Self::bound_primary_shortfall(data.len(), e))?;

        // RFC 9171 §4.2.3-4 / §4.2.3-5: invalid bundle-flag combinations.
        // Null source ⇒ must not be a fragment, must set do_not_fragment,
        // and must not request any status reports. Admin record ⇒ must
        // not request any status reports.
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

        // Primary blocks have no inner byte-string wrapper — the CBOR
        // array IS the block — and must be definite-length. §4.1's
        // indefinite-length carveout applies only to the outer bundle
        // array, not to individual blocks. `parse_canonical` above
        // enforces this via its `!s` check: an indefinite-length primary
        // array returns `s = false` from `from_cbor`, which `parse_canonical`
        // turns into `NotCanonical`. So `data` always spans the full
        // canonical extent — what BPSec hashes for primary AAD
        // (RFC 9173 §3.7 / §4.5) and what Builder/Editor emit via `as_block`.
        self.bundle = Some(Bundle {
            blocks: [(
                0,
                block::Block {
                    block_type: block::Type::Primary,
                    flags: block::Flags::primary(),
                    crc_type: primary.crc_type,
                    bib: block::BibCoverage::None,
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

    // The pre-payload bound: everything before the payload block's data — the
    // primary, every extension block and the payload block's header — must
    // end within 256 MiB. An implementation limit, not RFC: real header
    // chains are kilobytes, the whole pre-payload region must be resident
    // for verification, and a fixed bound keeps accept/reject decisions
    // identical on every node regardless of pointer width.
    const MAX_PRE_PAYLOAD_EXTENT: u64 = 256 * 1024 * 1024;

    // An incomplete primary is bounded like the blocks after it: when the
    // input it still needs (a declared EID length, say) would take the
    // buffer past the bound, it is refused now, from the declaration alone,
    // rather than asking for bytes the parser must reject anyway.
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
            // RFC 9171 §4.1: the outer indefinite array terminates with
            // `0xFF`. Encountering it here means the bundle had no payload
            // block — surface a clean `MissingPayload` rather than letting
            // `parse_canonical` fail trying to parse `0xFF` as a block
            // array head.
            match data.get(offset) {
                Some(&0xFF) => return Err(Error::MissingPayload),
                None => return Err(Error::InvalidCBOR(CborError::NeedMoreData(1))),
                Some(_) => {}
            }

            let block_start = offset;
            let header: BlockHeader = parse_canonical(data, &mut offset, "block")?;

            // RFC 9171 §4.4.1-3: PreviousNode, BundleAge, HopCount MUST
            // each appear at most once per bundle. (Payload uniqueness
            // is enforced indirectly: it must be block number 1, so a
            // second payload would trip `DuplicateBlockNumber` below.)
            // Checked here but recorded only after the block's last
            // fallible step: a `NeedMore` below re-parses this block from
            // `block_start` on the next push, so bookkeeping written before
            // that point would read as a duplicate on the retry.
            match header.block_type {
                block::Type::PreviousNode | block::Type::BundleAge | block::Type::HopCount
                    if self.unique_types.contains(&header.block_type) =>
                {
                    return Err(Error::DuplicateBlocks(header.block_type));
                }
                _ => {}
            }
            if bundle.blocks.contains_key(&header.number) {
                return Err(Error::DuplicateBlockNumber(header.number));
            }

            // RFC 9171 §4.2.3-4 / §4.2.3-5: an admin-record or null-source
            // bundle MUST NOT have the `report_on_failure` flag set on any
            // extension block.
            if bundle.primary.forbids_report_on_failure() && header.flags.report_on_failure {
                return Err(Error::InvalidFlags);
            }

            // offset now sits at the start of the byte-string body. Per
            // §4.3.2 the byte string is definite-length, so the body end
            // is known from the header — and so is the post-trailer end
            // (CRC head byte + value bytes per §4.2.2, plus a possible
            // 0xFF break for indefinite block arrays).
            let block_start_u64 = block_start as u64;
            let body_end = block_start_u64
                .checked_add(header.data_end)
                .ok_or(Error::InvalidCBOR(CborError::TooBig))?;
            let trailer_len = trailer_byte_len(header.crc_type, header.is_indefinite);
            let extent_end = body_end
                .checked_add(trailer_len as u64)
                .ok_or(Error::InvalidCBOR(CborError::TooBig))?;

            let is_payload = matches!(header.block_type, block::Type::Payload);

            // Enforce the pre-payload bound: everything before the payload
            // body — every extension block and the payload block's header —
            // must end within MAX_PRE_PAYLOAD_EXTENT (callers convert header
            // extents to usize with `try_from`, which this bound keeps from
            // failing). Only the payload body may run past the bound, and the
            // check fires from the declared lengths alone, before any body
            // byte arrives.
            if is_payload {
                let payload_data_start = block_start_u64.saturating_add(header.data_start);
                if payload_data_start > Self::MAX_PRE_PAYLOAD_EXTENT {
                    return Err(Error::PrePayloadTooLarge(payload_data_start));
                }
            } else if extent_end > Self::MAX_PRE_PAYLOAD_EXTENT {
                return Err(Error::PrePayloadTooLarge(extent_end));
            }

            // The payload block's trailer (CRC, breaks) is the tail's, fed
            // whatever of the block the buffer holds (see `ParserProgress`).
            // Extension blocks must arrive whole and are checked inline.
            let mut payload_tail = None;
            if is_payload {
                // `Digest::new` rejects an unrecognised CRC type here.
                let digest = match header.crc_type {
                    crc::CrcType::None => None,
                    _ => {
                        let mut digest = crc::Digest::new(header.crc_type)?;
                        digest.push(&data[block_start..offset]);
                        Some(digest)
                    }
                };
                // The bundle ends with the payload block's trailer and the
                // outer break. Kept in u64: `extent_end` is wire-derived and
                // can exceed usize on 32-bit. Checked, like the two sums
                // above: an extent ending at u64::MAX leaves no room for the
                // break, so the bundle's length is unrepresentable and the
                // declaration is too big (`crafted_max_extent_payload`).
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
                    // Complete and verified through the outer break, with
                    // nothing after it: the bundle is `Ready`, and the return
                    // below reports the whole buffer consumed.
                    offset = data.len();
                } else {
                    payload_tail = Some(tail);
                }
            } else if (data.len() as u64) < body_end {
                // An extension block's body doesn't fit in the buffer yet; it
                // must arrive whole. A shortfall beyond usize is
                // unrepresentable (and unaddressable) here.
                let shortfall =
                    usize::try_from(body_end - data.len() as u64).map_err(|_| CborError::TooBig)?;
                return Err(Error::InvalidCBOR(CborError::NeedMoreData(shortfall)));
            } else {
                // An extension block's body is in the buffer. Consume CRC +
                // trailing break and verify the CRC; a short trailer surfaces
                // as NeedMoreData.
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
                    let mut digest = crc::Digest::new(header.crc_type)?;
                    digest.push(&data[block_start..crc_value_start]);
                    let crc_value_end = digest.push_zeros() + crc_value_start;
                    digest.push(&data[crc_value_end..offset]);
                    // consume_crc above already enforced the exact
                    // value length, so no length pre-check is needed.
                    if digest.finalize() != data[crc_value_start..crc_value_end] {
                        return Err(crc::Error::IncorrectCrc.into());
                    }
                }
            }

            // BPSec block handling. Non-payload blocks always reach
            // the body-fits branch above, so `data` covers the block-
            // type-specific data byte string body in full.
            //
            // BCBs are decoded inline: BCB bodies are always plaintext
            // (the OperationSet describes what the BCB encrypts; the
            // OperationSet itself is never encrypted).
            //
            // BIBs are deferred: a BIB may itself be the target of a
            // BCB, in which case its body is ciphertext and decoding
            // it as an OperationSet here would fail (or produce garbage
            // on a chance CBOR shape match). We stash the body range
            // and let `finish()` decide after BCBs have been processed
            // and BCB-coverage on each block is known.
            let bcb_ops = match header.block_type {
                block::Type::BlockSecurity => {
                    let mut o = block_start
                        + usize::try_from(header.data_start).map_err(|_| CborError::TooBig)?;
                    let body_end = block_start
                        + usize::try_from(header.data_end).map_err(|_| CborError::TooBig)?;
                    // The slice ends at the body: `OperationSet::from_cbor`
                    // uses `parse_sequence`, which must consume its whole
                    // input. The body is whole here, so an operation set
                    // that runs short of it is malformed data, which a push
                    // must not read as a stream still arriving.
                    Some(
                        parse_canonical::<bpsec::bcb::OperationSet>(
                            &data[..body_end],
                            &mut o,
                            "BCB operation set",
                        )
                        .map_err(|source| Error::MalformedBlock {
                            block_number: header.number,
                            block_type: header.block_type,
                            source: Box::new(source),
                        })?,
                    )
                }
                _ => None,
            };

            // Past every fallible step for this block — record it.
            match header.block_type {
                block::Type::PreviousNode | block::Type::BundleAge | block::Type::HopCount => {
                    self.unique_types.insert(header.block_type);
                }
                block::Type::BlockIntegrity => {
                    // Body range is recoverable from bundle.blocks[n]
                    // (extent + data) at finalize time — no need to
                    // duplicate it here.
                    self.pending_bibs.push(header.number);
                }
                block::Type::BlockSecurity => {
                    self.bcbs.insert(
                        header.number,
                        bcb_ops.expect("BlockSecurity always decodes ops above"),
                    );
                }
                _ => {}
            }
            bundle.blocks.insert(
                header.number,
                block::Block {
                    block_type: header.block_type,
                    flags: header.flags,
                    crc_type: header.crc_type,
                    bib: block::BibCoverage::None,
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

/// Extract a `NeedMoreData` shortfall from an error, seeing through the
/// `InvalidField` field-label chain that wrap-time conversion builds around
/// errors from nested field parses. `NeedMoreData` always means "the input
/// is truncated here", never "this is malformed", so any occurrence in the
/// chain is a genuine need-more signal for the streaming `push` loop.
/// Returns the innermost shortfall (a lower-bound hint for buffer
/// reservation).
///
/// Each domain gets its own recursive helper, and every arm that is not a
/// wrapper or a shortfall falls through to `None`. A newly wrapped domain
/// therefore needs an arm added here by hand: without one it reads as "not
/// a shortfall", and the streaming `push` loop reports the truncation as
/// malformed input instead of asking for more.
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

/// Wire-form length of a block's post-body trailer: optional CRC byte
/// string (head byte 0x42 / 0x44 + 2 / 4 value bytes, §4.2.2) and an
/// optional `0xFF` break if the block array used indefinite-length
/// encoding.
fn trailer_byte_len(crc_type: crc::CrcType, is_indefinite_array: bool) -> usize {
    let crc_len = match crc_type {
        crc::CrcType::None => 0,
        crc::CrcType::CRC16_X25 => 3,
        crc::CrcType::CRC32_CASTAGNOLI => 5,
        crc::CrcType::Unrecognised(_) => 0,
    };
    crc_len + if is_indefinite_array { 1 } else { 0 }
}

/// Consume the bytes after a block's body: the CRC byte string (if
/// declared) and any trailing `0xFF` break for indefinite-length block
/// arrays. Strict canonical layout per §4.2.2 / §4.3.2 makes the CRC
/// head byte exact (`0x42` for CRC-16, `0x44` for CRC-32) and the
/// value length fixed (2 or 4), so this reduces to byte matching plus
/// arithmetic. Returns the new cursor position plus the absolute start
/// offset of the CRC value bytes (if any), for the caller to run
/// `Digest::finalize` over the now-known full block extent.
fn try_consume_block_after_body(
    data: &[u8],
    mut offset: usize,
    crc_type: crc::CrcType,
    is_indefinite_array: bool,
) -> Result<(usize, Option<usize>), Error> {
    let crc_value_start = match crc_type {
        crc::CrcType::None => None,
        crc::CrcType::CRC16_X25 => Some(consume_crc(data, &mut offset, 0x42, 2)?),
        crc::CrcType::CRC32_CASTAGNOLI => Some(consume_crc(data, &mut offset, 0x44, 4)?),
        crc::CrcType::Unrecognised(t) => return Err(crc::Error::InvalidType(t).into()),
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

/// Strict-shape CRC byte-string consumer: expects `head` (0x42 or 0x44)
/// at `data[*offset]`, followed by exactly `value_len` value bytes.
/// Returns the absolute offset of the first CRC value byte and advances
/// `*offset` past the CRC. `NeedMoreData` is reported for the exact
/// shortfall, so an extension block whose trailer has not arrived waits for
/// it; any other shape is a canonical-encoding violation.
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

/// Parses a `T` from `data` starting at `*offset`, advancing `*offset`
/// by the bytes consumed (TooBig on overflow). Fails with `NotCanonical`
/// if the encoding isn't shortest-form; labels both that failure and any
/// underlying parse error with `field` (so the diagnostic carries the
/// field name in either case). A non-shortest encoding is rejected
/// outright as `NotCanonical`.
/// Decodes through [`Untagged`], so a tag run in front of the item is
/// rejected from its first byte without being read, surfacing as a
/// field-labelled `NotCanonical` (the `Error::from` conversion below is
/// what translates the cbor-level rejection into the domain error). The
/// one grammar position where a tag is legal (`#6.24` on block data) has
/// its own hand-rolled guard in `BlockHeader::from_cbor` instead.
fn parse_canonical<T>(data: &[u8], offset: &mut usize, field: &'static str) -> Result<T, Error>
where
    T: hardy_cbor::decode::FromCbor,
    <T as hardy_cbor::decode::FromCbor>::Error: From<CborError>,
    Error: From<<T as hardy_cbor::decode::FromCbor>::Error>,
{
    let (Untagged(v), s, l): (Untagged<T>, bool, usize) =
        hardy_cbor::decode::parse(&data[*offset..])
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

/// Array-element decode that accepts non-canonical encodings —
/// for CBOR array fields (EIDs, timestamps) where RFC 9171 §4.1 permits
/// indefinite-length encoding. Returns the value and its canonical flag;
/// the caller accumulates the flag to decide whether re-encoding is
/// needed. Still decodes through [`Untagged`] — §4.1 has no carveout for
/// tags. The strict counterpart (shortest-form required) is
/// [`crate::error::require_canonical`].
pub(super) fn parse_item<T>(
    block: &mut hardy_cbor::decode::Array<'_>,
    field: &'static str,
) -> Result<(T, bool), Error>
where
    T: hardy_cbor::decode::FromCbor,
    <T as hardy_cbor::decode::FromCbor>::Error: From<CborError>,
    Error: From<<T as hardy_cbor::decode::FromCbor>::Error>,
{
    let (Untagged(v), s): (Untagged<T>, bool) = block.parse().map_field_err::<Error>(field)?;
    Ok((v, s))
}

/// Cold path: the block-array first byte wasn't `0x85`, `0x86`, or
/// `0x9F`. Re-parse via `Head` to distinguish "not an array" from
/// "definite-length array with the wrong item count" (the latter is
/// still a canonical violation, but we map it to `InvalidCBOR` for
/// diagnostic continuity with the underlying CBOR machinery). The
/// re-parse is bounded: a tag head never reaches here — the caller's
/// `parse_canonical` rejects a tag run from its first byte — and for any
/// non-tag first byte the `Head` tag scan exits immediately, so this
/// reject path stays free of attacker-driven work and allocation.
#[cold]
fn slow_block_array_error(data: &[u8]) -> Error {
    match hardy_cbor::decode::parse::<(Head, bool, usize)>(data) {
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

/// One-shot bundle parse: feeds `data` to a fresh [`BundleParser`],
/// asserts it parsed to completion (otherwise the input was truncated
/// — returned as `InvalidCBOR(NeedMoreData)`), then returns the
/// finalised [`Parsed`].
///
/// For streamed input arriving in pieces, drive a [`BundleParser`]
/// directly via [`BundleParser::push`] until it yields
/// [`ParserProgress::Ready`] (complete) or [`ParserProgress::Partial`]
/// (headers parsed, the rest still to come — the caller drains it).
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

    let parsed = parser.finish(data).map_err(|(_, error)| error)?;

    // For one-shot parse(), enforce that the bundle is complete. The payload
    // tail already consumed the outer 0xFF and checked for trailing data
    // before the parser returned `Ready`, and a `Partial` returned above; the
    // check below keeps the guarantee local to one-shot use.
    //
    // The outer bundle array is always indefinite-length (parse_start
    // enforces 0x9F as the only legal first byte), so in a complete, valid
    // bundle the outer 0xFF break sits at the payload block's end with
    // nothing after it; if the §4.1 MAY-accept carve-out for
    // definite-length outer arrays is ever implemented, this must be
    // revisited. An end at or past the buffer's, `usize` or not, is a
    // truncated bundle.
    let payload_end = parsed
        .bundle
        .blocks
        .get(&1)
        .ok_or(Error::MissingPayload)?
        .extent
        .end;
    match usize::try_from(payload_end)
        .ok()
        .and_then(|end| parsed.data.get(end..))
    {
        Some([0xFF]) => Ok(parsed),
        Some([]) | None => {
            let needed = payload_end
                .saturating_add(1)
                .saturating_sub(parsed.data.len() as u64);
            Err(Error::InvalidCBOR(CborError::NeedMoreData(
                usize::try_from(needed).unwrap_or(usize::MAX),
            )))
        }
        Some(_) => Err(Error::AdditionalData),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A block whose byte-string body header claims a length far larger than
    // the bytes present must not drive an unbounded `BytesMut::reserve` on the
    // `NeedMoreData` growth path. Reserving the raw wire shortfall aborts the
    // process with a capacity overflow (before any caller size cap is
    // consulted) — a remotely reachable DoS the `random_bundles` fuzzer found.
    // The reserve is clamped to `chunk_size`, so the truncated input is
    // rejected gracefully instead of aborting. The valid builder-made primary
    // keeps this on the block-length path across the whole parse train (a
    // non-canonical primary would be rejected earlier on later legs); the
    // guarded regression is abort-vs-return, so the assertion is on graceful
    // failure rather than a specific error variant that evolves down the train.
    #[test]
    fn oversized_block_length_does_not_abort_the_reserve() {
        let (bundle, full) =
            crate::builder::Builder::new("ipn:1.0".parse().unwrap(), "ipn:2.0".parse().unwrap())
                .with_payload(b"hi".as_slice().into())
                .build(crate::creation_timestamp::CreationTimestamp::now())
                .unwrap();

        // Keep `0x9f` + the valid canonical primary block (so the input stays
        // on the block-length path across the whole parse train — a
        // non-canonical primary is rejected earlier on later legs), then
        // append an unknown extension block whose byte-string body claims
        // 2^63 bytes and truncate. 2^63 exceeds `isize::MAX`, so an unclamped
        // `reserve` aborts with a capacity overflow; the clamp turns it into a
        // graceful rejection instead.
        let payload_start = bundle.blocks[&1].extent.start as usize;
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
