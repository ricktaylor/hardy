/*!
This module defines the core bundle data model: the [`Bundle`] structure
(primary block + blocks map) together with its identifying types
([`Id`], [`Flags`], [`FragmentInfo`]). The wire parser lives in
[`crate::parse`]; the BPSec transform primitives in [`rewrite`].
*/
#![cfg_attr(
    feature = "bpsec",
    doc = "The BPSec validation primitives are in [`bpsec::checks`]."
)]

use alloc::collections::{BTreeMap, BTreeSet};
use core::hash::{Hash, Hasher};

use base64::prelude::*;
use hardy_cbor::decode::{self, FromCbor};

use super::*;
#[cfg(feature = "serde")]
use crate::block::is_zero;
use crate::{
    block::BibCoverage,
    bpsec::{bcb, bib},
    crc::CrcType,
    primary_block::PrimaryBlock,
};

/// A parsed BPv7 bundle: the primary block plus the extension and payload
/// blocks keyed by block number. This is the crate's structural bundle
/// representation, produced by [`parse`](crate::parse::parse) and emitted
/// by [`Builder`](crate::builder::Builder) / [`Editor`](crate::editor::Editor).
///
/// The derived `==` is offset-sensitive — block extents are
/// buffer-relative, so re-encodings of the same bundle compare unequal —
/// and compares flags and block types by what they encode, so an alias
/// equals its canonical form. For data-aware, offset-insensitive
/// equivalence use [`semantic_eq`](Self::semantic_eq).
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Bundle {
    /// The bundle's primary block, decoded into typed fields.
    pub primary: PrimaryBlock,
    /// All blocks keyed by wire block number (primary = 0, payload = 1,
    /// extensions = 2+). `blocks[0]` is the primary block in raw form, kept for
    /// byte-exact access (e.g. BPSec primary-block AAD); [`primary`](Self::primary)
    /// above is the same block decoded.
    pub blocks: HashMap<u64, block::Block>,
}

impl Bundle {
    /// Returns `true` if the primary block has integrity protection: a CRC,
    /// or a BIB that targets it or may (an encrypted BIB whose targets cannot
    /// be read). RFC 9171 §4.3.1 requires one of them.
    #[must_use]
    pub fn primary_has_integrity(&self) -> bool {
        !matches!(self.primary.crc_type, CrcType::None)
            || self
                .blocks
                .get(&0)
                .is_some_and(|primary| !matches!(primary.bib, BibCoverage::None))
    }

    /// The exact byte length of the bundle's encoded form, derived from
    /// the block index alone.
    ///
    /// Two RFC 9171 §4.1 mandates make this a pure function of the payload
    /// block's extent: the payload block MUST be the last block of the
    /// bundle, and a bundle SHALL be an indefinite-length CBOR array,
    /// closed by exactly one "break" byte after the last block. The
    /// encoded length is therefore the payload block's bundle-absolute
    /// [`extent`](block::Block::extent) end plus one.
    ///
    /// Canonical CBOR gives the payload a definite-length head, so the
    /// value is known once the block headers have been parsed — no payload
    /// bytes, loaded buffer, or stored measurement is needed.
    ///
    /// # Panics
    ///
    /// Panics if the bundle has no payload block (block number 1); every
    /// bundle produced by [`parse`](crate::parse::parse) or
    /// [`Builder`](crate::builder::Builder) has exactly one.
    pub fn encoded_len(&self) -> u64 {
        self.blocks
            .get(&1)
            .expect("bundle has no payload block")
            .extent
            .end
            + 1
    }

    /// Compare this bundle against `other` for semantic equivalence,
    /// tolerating the encoding freedoms in RFC 9171, RFC 9172, and
    /// RFC 9173: block order, block numbering, non-canonical re-encodings
    /// of known extension blocks, and BPSec target ordering all compare
    /// equal. CRC type and presence are a transport choice and are
    /// ignored.
    ///
    /// Both bundles must already be parsed; `self_data` / `other_data` are
    /// the backing wire buffers their block offsets index into (the
    /// [`data`](crate::parse::Parsed::data) returned alongside each by
    /// [`parse`](crate::parse::parse)). This answers the yes/no question
    /// round-trip and conformance tests need; the `bundle compare` CLI in
    /// `hardy-bpv7-tools` layers a human-readable diff on top of the same
    /// rules.
    ///
    /// Security-block comparison is exact only for contexts this build
    /// recognises: operations with an unrecognised context id — including
    /// every BIB/BCB operation when the `rfc9173` feature is disabled —
    /// compare as *not* equal, so byte-identical bundles carrying such
    /// blocks report as semantically different. This is deliberate:
    /// without the context's semantics, parameter/result equivalence
    /// cannot be judged, and a false "equal" is the worse failure mode
    /// for the round-trip tests this serves.
    pub fn semantic_eq(&self, self_data: &[u8], other: &Bundle, other_data: &[u8]) -> bool {
        // Primary block — semantic fields only; CRC is a transport choice.
        let (pa, pb) = (&self.primary, &other.primary);
        if pa.id != pb.id
            || pa.destination != pb.destination
            || pa.report_to != pb.report_to
            || pa.lifetime != pb.lifetime
            || pa.flags != pb.flags
        {
            return false;
        }

        // Block identity is by type + position, not block number, so group
        // each side by type code and pair the groups up.
        let by_type_a = self.blocks_by_type();
        let by_type_b = other.blocks_by_type();
        if !by_type_a.keys().eq(by_type_b.keys()) {
            return false;
        }

        let index_a = build_index(&by_type_a);
        let index_b = build_index(&by_type_b);

        for (type_code, (bt, a_bns)) in &by_type_a {
            let (_, b_bns) = &by_type_b[type_code];
            if a_bns.len() != b_bns.len() {
                return false;
            }
            for (a_bn, b_bn) in a_bns.iter().zip(b_bns) {
                let blk_a = &self.blocks[a_bn];
                let blk_b = &other.blocks[b_bn];
                if blk_a.flags != blk_b.flags {
                    return false;
                }
                let eq = match bt {
                    block::Type::BlockIntegrity if blk_a.bcb.is_none() && blk_b.bcb.is_none() => {
                        bpsec_block_eq::<bib::OperationSet>(
                            blk_a, self_data, blk_b, other_data, &index_a, &index_b,
                        )
                    }
                    block::Type::BlockSecurity => bpsec_block_eq::<bcb::OperationSet>(
                        blk_a, self_data, blk_b, other_data, &index_a, &index_b,
                    ),
                    // Known extension blocks compare by decoded content, so a
                    // non-canonical re-encoding of the same value is equal.
                    // Encrypted bodies are opaque — fall through to raw bytes.
                    block::Type::PreviousNode | block::Type::BundleAge | block::Type::HopCount
                        if blk_a.bcb.is_none() && blk_b.bcb.is_none() =>
                    {
                        known_extension_eq(*bt, blk_a, self_data, blk_b, other_data)
                    }
                    _ => block_data_eq(blk_a, self_data, blk_b, other_data),
                };
                if !eq {
                    return false;
                }
            }
        }
        true
    }

    /// Group block numbers by type code, each list sorted ascending. The
    /// primary block (number 0) is handled separately and excluded.
    pub fn blocks_by_type(&self) -> BTreeMap<u64, (block::Type, Vec<u64>)> {
        let mut map: BTreeMap<u64, (block::Type, Vec<u64>)> = BTreeMap::new();
        for (&bn, blk) in &self.blocks {
            if bn == 0 {
                continue;
            }
            let type_code: u64 = blk.block_type.into();
            map.entry(type_code)
                .or_insert_with(|| (blk.block_type, Vec::new()))
                .1
                .push(bn);
        }
        for v in map.values_mut() {
            v.1.sort();
        }
        map
    }
}

/// Map each block number to its (type, position-within-type) so that
/// BPSec targets resolve across renumbering and reordering.
fn build_index(
    by_type: &BTreeMap<u64, (block::Type, Vec<u64>)>,
) -> BTreeMap<u64, (block::Type, usize)> {
    let mut index = BTreeMap::new();
    index.insert(0, (block::Type::Primary, 0));
    for (bt, bns) in by_type.values() {
        for (idx, bn) in bns.iter().enumerate() {
            index.insert(*bn, (*bt, idx));
        }
    }
    index
}

/// Compare a block's raw payload bytes.
fn block_data_eq(blk_a: &block::Block, data_a: &[u8], blk_b: &block::Block, data_b: &[u8]) -> bool {
    match (blk_a.payload(data_a), blk_b.payload(data_b)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// Compare a known extension block (PreviousNode / BundleAge / HopCount)
/// by its decoded value rather than its wire bytes.
fn known_extension_eq(
    bt: block::Type,
    blk_a: &block::Block,
    data_a: &[u8],
    blk_b: &block::Block,
    data_b: &[u8],
) -> bool {
    let (Some(a_body), Some(b_body)) = (blk_a.payload(data_a), blk_b.payload(data_b)) else {
        return false;
    };
    match bt {
        block::Type::PreviousNode => decoded_eq::<eid::Eid>(a_body, b_body),
        block::Type::BundleAge => decoded_eq::<bundle_age::BundleAge>(a_body, b_body),
        block::Type::HopCount => decoded_eq::<hop_info::HopInfo>(a_body, b_body),
        _ => block_data_eq(blk_a, data_a, blk_b, data_b),
    }
}

/// Decode `T` from both bodies and compare the values. A non-canonical
/// encoding still compares by content — that tolerance lives in
/// `T::from_cbor`, which accepts it — but trailing bytes after the item are
/// rejected via [`decode::parse_exact`]. A decode failure on either side is
/// treated as not equal.
fn decoded_eq<T>(a_body: &[u8], b_body: &[u8]) -> bool
where
    T: FromCbor<Error: From<decode::Error>> + PartialEq,
{
    match (
        decode::parse_exact::<T>(a_body),
        decode::parse_exact::<T>(b_body),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Abstracts BIB and BCB operation sets for the generic
/// [`bpsec_block_eq`].
trait OperationSet: FromCbor<Error: From<decode::Error>> {
    type Operation;
    fn source(&self) -> &eid::Eid;
    fn operations(&self) -> &HashMap<u64, Self::Operation>;
    fn operation_eq(a: &Self::Operation, b: &Self::Operation) -> bool;
}

impl OperationSet for bib::OperationSet {
    type Operation = bib::Operation;
    fn source(&self) -> &eid::Eid {
        &self.source
    }
    fn operations(&self) -> &HashMap<u64, Self::Operation> {
        &self.operations
    }
    fn operation_eq(a: &bib::Operation, b: &bib::Operation) -> bool {
        match (a, b) {
            #[cfg(feature = "rfc9173")]
            (bib::Operation::HMAC_SHA2(a), bib::Operation::HMAC_SHA2(b)) => {
                a.parameters == b.parameters && a.results.0 == b.results.0
            }
            _ => false,
        }
    }
}

impl OperationSet for bcb::OperationSet {
    type Operation = bcb::Operation;
    fn source(&self) -> &eid::Eid {
        &self.source
    }
    fn operations(&self) -> &HashMap<u64, Self::Operation> {
        &self.operations
    }
    fn operation_eq(a: &bcb::Operation, b: &bcb::Operation) -> bool {
        match (a, b) {
            #[cfg(feature = "rfc9173")]
            (bcb::Operation::AES_GCM(a), bcb::Operation::AES_GCM(b)) => {
                a.parameters == b.parameters && a.results.0 == b.results.0
            }
            _ => false,
        }
    }
}

/// Compare two security blocks (BIB or BCB) semantically: same source
/// EID, same target set (resolved to type + position), and equal
/// per-target operations.
fn bpsec_block_eq<S: OperationSet>(
    blk_a: &block::Block,
    data_a: &[u8],
    blk_b: &block::Block,
    data_b: &[u8],
    index_a: &BTreeMap<u64, (block::Type, usize)>,
    index_b: &BTreeMap<u64, (block::Type, usize)>,
) -> bool {
    let (Some(a_data), Some(b_data)) = (blk_a.payload(data_a), blk_b.payload(data_b)) else {
        return false;
    };
    let (Ok(set_a), Ok(set_b)) = (decode::parse::<S>(a_data), decode::parse::<S>(b_data)) else {
        return false;
    };

    if set_a.source() != set_b.source() {
        return false;
    }

    let targets_a: BTreeSet<_> = set_a.operations().keys().collect();
    let targets_b: BTreeSet<_> = set_b.operations().keys().collect();
    let resolved_a = resolve_targets(&targets_a, index_a);
    let resolved_b = resolve_targets(&targets_b, index_b);
    if resolved_a != resolved_b {
        return false;
    }

    let r2raw_a: BTreeMap<_, _> = targets_a
        .iter()
        .filter_map(|&&bn| index_a.get(&bn).map(|&r| (r, bn)))
        .collect();
    let r2raw_b: BTreeMap<_, _> = targets_b
        .iter()
        .filter_map(|&&bn| index_b.get(&bn).map(|&r| (r, bn)))
        .collect();

    resolved_a.iter().all(|resolved| {
        S::operation_eq(
            &set_a.operations()[&r2raw_a[resolved]],
            &set_b.operations()[&r2raw_b[resolved]],
        )
    })
}

/// Resolve target block numbers to (type, position) tuples, dropping any
/// that don't resolve (a dangling target is caught elsewhere).
fn resolve_targets(
    targets: &BTreeSet<&u64>,
    index: &BTreeMap<u64, (block::Type, usize)>,
) -> BTreeSet<(block::Type, usize)> {
    targets
        .iter()
        .filter_map(|&&bn| index.get(&bn).copied())
        .collect()
}

/// Holds fragmentation information for a bundle.
///
/// As defined in RFC 9171 Section 4.2.1, this information is present in the
/// primary block if the bundle is a fragment of a larger original bundle.
#[derive(Debug, Clone, Hash, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct FragmentInfo {
    /// The offset of this fragment's payload within the original bundle's payload.
    pub offset: u64,
    /// The total length of the original bundle's payload.
    pub total_adu_length: u64,
}

/// Contains the [`Id`] struct for uniquely identifying a bundle and related helpers.
pub mod id {
    use super::*;
    use thiserror::Error;

    /// Errors that can occur when parsing a bundle [`Id`] from a key.
    #[derive(Error, Debug)]
    pub enum Error {
        /// The key string is malformed and cannot be parsed.
        #[error("Bad bundle id key")]
        BadKey,

        /// The key is not valid Base64.
        #[error("Bad base64 encoding: {0}")]
        BadBase64(base64::DecodeError),

        /// A field within the decoded CBOR data is invalid.
        #[error("Failed to decode {field}: {source}")]
        InvalidField {
            field: &'static str,
            source: Box<Error>,
        },

        /// An EID field failed to parse.
        #[error(transparent)]
        InvalidEid(#[from] eid::Error),

        /// A bundle-domain field (the creation timestamp) failed to parse.
        #[error(transparent)]
        InvalidBundle(Box<crate::Error>),

        /// An error occurred during CBOR decoding.
        #[error(transparent)]
        InvalidCBOR(#[from] hardy_cbor::decode::Error),
    }

    impl From<crate::Error> for Error {
        fn from(e: crate::Error) -> Self {
            Self::InvalidBundle(Box::new(e))
        }
    }
}

trait CaptureFieldIdErr<T> {
    fn map_field_id_err(self, field: &'static str) -> Result<T, id::Error>;
}

impl<T, E: Into<id::Error>> CaptureFieldIdErr<T> for Result<T, E> {
    fn map_field_id_err(self, field: &'static str) -> Result<T, id::Error> {
        self.map_err(|e| id::Error::InvalidField {
            field,
            source: Box::new(e.into()),
        })
    }
}

/// Represents the unique identifier of a BPv7 bundle.
///
/// A bundle ID is a tuple of `(source EID, creation timestamp, fragment info)`.
/// This combination is guaranteed to be unique across the DTN.
#[derive(Default, Debug, Clone, Hash, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Id {
    /// The EID of the node that created the bundle.
    pub source: eid::Eid,
    /// The creation timestamp, including a sequence number for uniqueness.
    pub timestamp: creation_timestamp::CreationTimestamp,
    /// Fragmentation information, if this bundle is a fragment.
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub fragment_info: Option<FragmentInfo>,
}

impl Id {
    /// Deserializes a bundle ID from a compact, base64-encoded string representation.
    ///
    /// This is useful for using the bundle ID as a key in databases or other systems.
    pub fn from_key(k: &str) -> Result<Self, id::Error> {
        hardy_cbor::decode::parse_array(
            &BASE64_URL_SAFE_NO_PAD
                .decode(k)
                .map_err(id::Error::BadBase64)?,
            |array, _, _| {
                let s = Self {
                    source: array.parse().map_field_id_err("source EID")?,
                    timestamp: array.parse().map_field_id_err("creation timestamp")?,
                    fragment_info: if array.count() == Some(4) {
                        Some(FragmentInfo {
                            offset: array.parse().map_field_id_err("fragment offset")?,
                            total_adu_length: array
                                .parse()
                                .map_field_id_err("total application data unit Length")?,
                        })
                    } else {
                        None
                    },
                };
                if !array.at_end()? {
                    Err(id::Error::BadKey)
                } else {
                    Ok(s)
                }
            },
        )
        .map(|v| v.0)
    }

    /// Serializes the bundle ID into a compact, base64-encoded string representation.
    ///
    /// This is useful for using the bundle ID as a key in databases or other systems.
    pub fn to_key(&self) -> String {
        BASE64_URL_SAFE_NO_PAD.encode(
            if let Some(fragment_info) = &self.fragment_info {
                hardy_cbor::encode::emit(&(
                    &self.source,
                    &self.timestamp,
                    fragment_info.offset,
                    fragment_info.total_adu_length,
                ))
            } else {
                hardy_cbor::encode::emit(&(&self.source, &self.timestamp))
            }
            .0,
        )
    }
}

impl core::fmt::Display for Id {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if let Some(fi) = &self.fragment_info {
            write!(
                f,
                "[{} @ {} fragment {}/{}]",
                self.source, self.timestamp, fi.offset, fi.total_adu_length
            )
        } else {
            write!(f, "[{} @ {}]", self.source, self.timestamp)
        }
    }
}

/// Represents the processing control flags for a BPv7 bundle.
///
/// These flags, defined in RFC 9171 Section 4.2.3, control how a node should
/// handle the bundle, such as whether it can be fragmented or if status reports
/// are requested.
///
/// A bit carried in [`unrecognised`](Self::unrecognised) that names a flag
/// is an alias of that flag: it encodes as the flag's bit, so the next
/// parser reads the flag set. Equality and hashing compare what the value
/// encodes, so an alias equals its named flag; code that reads the named
/// fields must [`canonicalize`](Self::canonicalize) first. Parsed
/// values are canonical, serde canonicalizes in both directions, and the
/// methods that take bundle flags canonicalize them:
/// [`Builder::with_flags`](crate::builder::Builder::with_flags) and
/// [`Editor::set_bundle_flags`](crate::editor::Editor::set_bundle_flags).
/// Direct field writes are not canonicalized.
#[derive(Default, Debug, Clone)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(from = "FlagsRepr", into = "FlagsRepr")
)]
pub struct Flags {
    /// If set, this bundle is a fragment of a larger bundle.
    pub is_fragment: bool,

    /// If set, the payload is an administrative record.
    pub is_admin_record: bool,

    /// If set, the bundle must not be fragmented.
    pub do_not_fragment: bool,

    /// If set, the destination application is requested to send an acknowledgement.
    pub app_ack_requested: bool,

    /// If set, status reports should include the time of the reported event.
    pub report_status_time: bool,

    /// If set, a status report should be generated upon bundle reception.
    pub receipt_report_requested: bool,

    /// If set, a status report should be generated upon bundle forwarding.
    pub forward_report_requested: bool,

    /// If set, a status report should be generated upon bundle delivery.
    pub delivery_report_requested: bool,

    /// If set, a status report should be generated upon bundle deletion.
    pub delete_report_requested: bool,

    /// A bitmask of the flag bits this implementation does not name; zero
    /// when there are none.
    ///
    /// Encoding carries every bit set here; a parsed `Flags` never holds a
    /// named bit in it.
    pub unrecognised: u64,
}

impl PartialEq for Flags {
    fn eq(&self, other: &Self) -> bool {
        u64::from(self) == u64::from(other)
    }
}

impl Eq for Flags {}

impl Hash for Flags {
    fn hash<H: Hasher>(&self, state: &mut H) {
        u64::from(self).hash(state);
    }
}

// The serde form: the same fields as `Flags`, so the stored shape is the
// plain field list; `Flags` converts through it, canonicalizing both ways.
#[cfg(feature = "serde")]
#[derive(serde::Serialize, serde::Deserialize)]
struct FlagsRepr {
    #[serde(default, skip_serializing_if = "<&bool as core::ops::Not>::not")]
    is_fragment: bool,
    #[serde(default, skip_serializing_if = "<&bool as core::ops::Not>::not")]
    is_admin_record: bool,
    #[serde(default, skip_serializing_if = "<&bool as core::ops::Not>::not")]
    do_not_fragment: bool,
    #[serde(default, skip_serializing_if = "<&bool as core::ops::Not>::not")]
    app_ack_requested: bool,
    #[serde(default, skip_serializing_if = "<&bool as core::ops::Not>::not")]
    report_status_time: bool,
    #[serde(default, skip_serializing_if = "<&bool as core::ops::Not>::not")]
    receipt_report_requested: bool,
    #[serde(default, skip_serializing_if = "<&bool as core::ops::Not>::not")]
    forward_report_requested: bool,
    #[serde(default, skip_serializing_if = "<&bool as core::ops::Not>::not")]
    delivery_report_requested: bool,
    #[serde(default, skip_serializing_if = "<&bool as core::ops::Not>::not")]
    delete_report_requested: bool,
    #[serde(default, skip_serializing_if = "is_zero")]
    unrecognised: u64,
}

#[cfg(feature = "serde")]
impl From<FlagsRepr> for Flags {
    fn from(repr: FlagsRepr) -> Self {
        Self {
            is_fragment: repr.is_fragment,
            is_admin_record: repr.is_admin_record,
            do_not_fragment: repr.do_not_fragment,
            app_ack_requested: repr.app_ack_requested,
            report_status_time: repr.report_status_time,
            receipt_report_requested: repr.receipt_report_requested,
            forward_report_requested: repr.forward_report_requested,
            delivery_report_requested: repr.delivery_report_requested,
            delete_report_requested: repr.delete_report_requested,
            unrecognised: repr.unrecognised,
        }
        .canonicalize()
    }
}

#[cfg(feature = "serde")]
impl From<Flags> for FlagsRepr {
    fn from(flags: Flags) -> Self {
        let flags = flags.canonicalize();
        Self {
            is_fragment: flags.is_fragment,
            is_admin_record: flags.is_admin_record,
            do_not_fragment: flags.do_not_fragment,
            app_ack_requested: flags.app_ack_requested,
            report_status_time: flags.report_status_time,
            receipt_report_requested: flags.receipt_report_requested,
            forward_report_requested: flags.forward_report_requested,
            delivery_report_requested: flags.delivery_report_requested,
            delete_report_requested: flags.delete_report_requested,
            unrecognised: flags.unrecognised,
        }
    }
}

impl Flags {
    /// Folds every bit of [`unrecognised`](Self::unrecognised) that names a
    /// flag into its named field; genuinely unrecognised bits are kept.
    ///
    /// A hand-built `unrecognised` encodes bit for bit, so `1 << 1`
    /// *is* `is_admin_record` to the next parser. Policy that reads the
    /// named fields must canonicalize first, or it misreads the flags the
    /// bytes carry.
    #[must_use]
    pub fn canonicalize(self) -> Self {
        Self::from(u64::from(&self))
    }

    /// Whether no bit of [`unrecognised`](Self::unrecognised) names a flag —
    /// the form [`canonicalize`](Self::canonicalize) returns. Equality
    /// cannot tell an alias from its canonical form; this can.
    #[must_use]
    pub fn is_canonical(&self) -> bool {
        Self::from(self.unrecognised).unrecognised == self.unrecognised
    }
}

impl From<u64> for Flags {
    fn from(value: u64) -> Self {
        let mut flags = Self::default();
        let mut unrecognised = value;

        if (value & (1 << 0)) != 0 {
            flags.is_fragment = true;
            unrecognised &= !(1 << 0);
        }
        if (value & (1 << 1)) != 0 {
            flags.is_admin_record = true;
            unrecognised &= !(1 << 1);
        }
        if (value & (1 << 2)) != 0 {
            flags.do_not_fragment = true;
            unrecognised &= !(1 << 2);
        }
        if (value & (1 << 5)) != 0 {
            flags.app_ack_requested = true;
            unrecognised &= !(1 << 5);
        }
        if (value & (1 << 6)) != 0 {
            flags.report_status_time = true;
            unrecognised &= !(1 << 6);
        }
        if (value & (1 << 14)) != 0 {
            flags.receipt_report_requested = true;
            unrecognised &= !(1 << 14);
        }
        if (value & (1 << 16)) != 0 {
            flags.forward_report_requested = true;
            unrecognised &= !(1 << 16);
        }
        if (value & (1 << 17)) != 0 {
            flags.delivery_report_requested = true;
            unrecognised &= !(1 << 17);
        }
        if (value & (1 << 18)) != 0 {
            flags.delete_report_requested = true;
            unrecognised &= !(1 << 18);
        }

        flags.unrecognised = unrecognised;
        flags
    }
}

impl From<&Flags> for u64 {
    fn from(value: &Flags) -> Self {
        let mut flags = value.unrecognised;
        if value.is_fragment {
            flags |= 1 << 0;
        }
        if value.is_admin_record {
            flags |= 1 << 1;
        }
        if value.do_not_fragment {
            flags |= 1 << 2;
        }
        if value.app_ack_requested {
            flags |= 1 << 5;
        }
        if value.report_status_time {
            flags |= 1 << 6;
        }
        if value.receipt_report_requested {
            flags |= 1 << 14;
        }
        if value.forward_report_requested {
            flags |= 1 << 16;
        }
        if value.delivery_report_requested {
            flags |= 1 << 17;
        }
        if value.delete_report_requested {
            flags |= 1 << 18;
        }
        flags
    }
}

impl hardy_cbor::encode::ToCbor for Flags {
    type Result = ();

    fn to_cbor(&self, encoder: &mut hardy_cbor::encode::Encoder) -> Self::Result {
        encoder.emit(&u64::from(self))
    }
}

impl hardy_cbor::decode::FromCbor for Flags {
    type Error = Error;

    fn from_cbor(data: &[u8]) -> Result<(Self, bool, usize), Self::Error> {
        let (value, len) = crate::error::parse_canonical::<u64, Error>(data, Error::NotCanonical)?;
        Ok((value.into(), true, len))
    }
}
