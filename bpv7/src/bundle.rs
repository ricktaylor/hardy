//! The bundle data model: [`Bundle`] with its [`Id`], [`Flags`] and
//! [`FragmentInfo`].

use alloc::{
    boxed::Box,
    collections::{BTreeMap, BTreeSet},
    string::String,
    vec::Vec,
};
use core::{
    fmt::{self, Display, Formatter},
    hash::{Hash, Hasher},
};

use base64::prelude::*;
use hardy_cbor::{
    decode::{self, FromCbor, parse, parse_array},
    encode::{Encoder, ToCbor, emit},
};

#[cfg(feature = "serde")]
use crate::block::is_zero;
use crate::{
    Error, HashMap,
    block::{Block, Type},
    bpsec::{bcb, bib},
    bundle_age::BundleAge,
    creation_timestamp::CreationTimestamp,
    eid::Eid,
    error::parse_canonical,
    hop_info::HopInfo,
    primary_block::PrimaryBlock,
};

/// The derived `==` is offset-sensitive, as block extents are buffer-relative.
///
/// [`semantic_eq`](Self::semantic_eq) compares re-encodings of the same bundle
/// equal.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Bundle {
    pub primary: PrimaryBlock,
    /// `blocks[0]` is the primary block in raw form, for byte-exact access.
    pub blocks: HashMap<u64, Block>,
}

impl Bundle {
    /// The byte length of the encoded bundle, from the block index alone:
    /// RFC 9171 §4.1 makes the payload block the last and closes the bundle
    /// with one break, so it is the payload block's extent end plus one.
    ///
    /// # Panics
    ///
    /// Panics if the bundle has no payload block.
    pub fn encoded_len(&self) -> u64 {
        self.blocks
            .get(&1)
            .expect("bundle has no payload block")
            .extent
            .end
            + 1
    }

    /// Compares two parsed bundles tolerating the encoding freedoms of RFC
    /// 9171, 9172 and 9173: block order and numbering, non-canonical
    /// re-encodings of known extension blocks, BPSec target order, and the CRC
    /// choice.
    ///
    /// `self_data` and `other_data` are the buffers the block offsets index
    /// into.
    ///
    /// An operation with an unrecognised security context, every one when the
    /// `rfc9173` feature is off, compares as not equal: without the context a
    /// false "equal" is the worse failure for the round-trip tests this serves.
    pub fn semantic_eq(&self, self_data: &[u8], other: &Bundle, other_data: &[u8]) -> bool {
        let (pa, pb) = (&self.primary, &other.primary);
        if pa.id != pb.id
            || pa.destination != pb.destination
            || pa.report_to != pb.report_to
            || pa.lifetime != pb.lifetime
            || pa.flags != pb.flags
        {
            return false;
        }

        // Block identity is type plus position, not block number.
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
                    Type::BlockIntegrity if blk_a.bcb.is_none() && blk_b.bcb.is_none() => {
                        bpsec_block_eq::<bib::OperationSet>(
                            blk_a, self_data, blk_b, other_data, &index_a, &index_b,
                        )
                    }
                    Type::BlockSecurity => bpsec_block_eq::<bcb::OperationSet>(
                        blk_a, self_data, blk_b, other_data, &index_a, &index_b,
                    ),
                    // A known extension block compares by decoded value; an
                    // encrypted body falls through to raw bytes.
                    Type::PreviousNode | Type::BundleAge | Type::HopCount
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

    /// The block numbers by type code, each list ascending, without the
    /// primary.
    pub fn blocks_by_type(&self) -> BTreeMap<u64, (Type, Vec<u64>)> {
        let mut map: BTreeMap<u64, (Type, Vec<u64>)> = BTreeMap::new();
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

/// Positions within type, so BPSec targets resolve across renumbering.
fn build_index(by_type: &BTreeMap<u64, (Type, Vec<u64>)>) -> BTreeMap<u64, (Type, usize)> {
    let mut index = BTreeMap::new();
    index.insert(0, (Type::Primary, 0));
    for (bt, bns) in by_type.values() {
        for (idx, bn) in bns.iter().enumerate() {
            index.insert(*bn, (*bt, idx));
        }
    }
    index
}

fn block_data_eq(blk_a: &Block, data_a: &[u8], blk_b: &Block, data_b: &[u8]) -> bool {
    match (blk_a.payload(data_a), blk_b.payload(data_b)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

fn known_extension_eq(
    bt: Type,
    blk_a: &Block,
    data_a: &[u8],
    blk_b: &Block,
    data_b: &[u8],
) -> bool {
    let (Some(a_body), Some(b_body)) = (blk_a.payload(data_a), blk_b.payload(data_b)) else {
        return false;
    };
    match bt {
        Type::PreviousNode => decoded_eq::<Eid>(a_body, b_body),
        Type::BundleAge => decoded_eq::<BundleAge>(a_body, b_body),
        Type::HopCount => decoded_eq::<HopInfo>(a_body, b_body),
        _ => block_data_eq(blk_a, data_a, blk_b, data_b),
    }
}

/// A decode failure on either side compares as not equal.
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

trait OperationSet: FromCbor<Error: From<decode::Error>> {
    type Operation;
    fn source(&self) -> &Eid;
    fn operations(&self) -> &HashMap<u64, Self::Operation>;
    fn operation_eq(a: &Self::Operation, b: &Self::Operation) -> bool;
}

impl OperationSet for bib::OperationSet {
    type Operation = bib::Operation;
    fn source(&self) -> &Eid {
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
    fn source(&self) -> &Eid {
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

fn bpsec_block_eq<S: OperationSet>(
    blk_a: &Block,
    data_a: &[u8],
    blk_b: &Block,
    data_b: &[u8],
    index_a: &BTreeMap<u64, (Type, usize)>,
    index_b: &BTreeMap<u64, (Type, usize)>,
) -> bool {
    let (Some(a_data), Some(b_data)) = (blk_a.payload(data_a), blk_b.payload(data_b)) else {
        return false;
    };
    let (Ok(set_a), Ok(set_b)) = (parse::<S>(a_data), parse::<S>(b_data)) else {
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

/// A dangling target is dropped, being caught elsewhere.
fn resolve_targets(
    targets: &BTreeSet<&u64>,
    index: &BTreeMap<u64, (Type, usize)>,
) -> BTreeSet<(Type, usize)> {
    targets
        .iter()
        .filter_map(|&&bn| index.get(&bn).copied())
        .collect()
}

/// The fragment fields of a primary block (RFC 9171 §4.2.1).
#[derive(Debug, Clone, Hash, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct FragmentInfo {
    /// The offset of this fragment's payload within the original payload.
    pub offset: u64,
    /// The total length of the original bundle's payload.
    pub total_adu_length: u64,
}

/// The bundle [`Id`] and its key form.
pub mod id {
    use alloc::boxed::Box;

    use base64::DecodeError;
    // This module's own `Error` keeps the bare name, so the CBOR one is
    // aliased.
    use hardy_cbor::decode::Error as CborError;
    use thiserror::Error;

    use crate::eid;

    /// Errors from parsing a bundle [`Id`](super::Id) out of a key.
    #[derive(Error, Debug)]
    pub enum Error {
        /// The key string is malformed.
        #[error("bad bundle id key")]
        BadKey,

        /// The key is not valid Base64.
        #[error("bad base64 encoding: {0}")]
        BadBase64(DecodeError),

        /// A field within the decoded CBOR data is invalid.
        #[error("failed to decode {field}: {source}")]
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

        /// The CBOR does not decode.
        #[error(transparent)]
        InvalidCBOR(#[from] CborError),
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

/// The unique identifier of a bundle (RFC 9171 §4.2.1).
#[derive(Default, Debug, Clone, Hash, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Id {
    pub source: Eid,
    pub timestamp: CreationTimestamp,
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub fragment_info: Option<FragmentInfo>,
}

impl Id {
    /// Parses the compact base64 key form [`to_key`](Self::to_key) produces.
    pub fn from_key(k: &str) -> Result<Self, id::Error> {
        parse_array(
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

    /// Encodes the ID as a compact base64 key, for use as a database key.
    pub fn to_key(&self) -> String {
        BASE64_URL_SAFE_NO_PAD.encode(
            if let Some(fragment_info) = &self.fragment_info {
                emit(&(
                    &self.source,
                    &self.timestamp,
                    fragment_info.offset,
                    fragment_info.total_adu_length,
                ))
            } else {
                emit(&(&self.source, &self.timestamp))
            }
            .0,
        )
    }
}

impl Display for Id {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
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

/// The bundle processing control flags (RFC 9171 §4.2.3).
///
/// A bit in [`unrecognised`](Self::unrecognised) that names a flag is an
/// alias of it: it encodes as the flag's bit, and equality compares what the
/// value encodes. Code that reads the named fields must
/// [`canonicalize`](Self::canonicalize) first; parsed values, serde and the
/// flag setters already are. Direct field writes are not canonicalized.
#[derive(Default, Debug, Clone)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(from = "FlagsRepr", into = "FlagsRepr")
)]
pub struct Flags {
    pub is_fragment: bool,

    /// The payload is an administrative record.
    pub is_admin_record: bool,

    pub do_not_fragment: bool,

    /// The destination application is asked to acknowledge the bundle.
    pub app_ack_requested: bool,

    /// Status reports carry the time of the reported event.
    pub report_status_time: bool,

    pub receipt_report_requested: bool,

    pub forward_report_requested: bool,

    pub delivery_report_requested: bool,

    pub delete_report_requested: bool,

    /// The flag bits this implementation does not name.
    ///
    /// A parsed value never holds a named bit here.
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

/// The serde form: the plain field list, canonicalized both ways.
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
    /// Folds every alias bit of [`unrecognised`](Self::unrecognised) into its
    /// named field.
    ///
    /// Policy that reads the named fields without it misreads the flags the
    /// bytes carry.
    #[must_use]
    pub fn canonicalize(self) -> Self {
        Self::from(u64::from(&self))
    }

    /// Returns `true` if no bit of [`unrecognised`](Self::unrecognised) names
    /// a flag, which `==` cannot tell.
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

impl ToCbor for Flags {
    type Result = ();

    fn to_cbor(&self, encoder: &mut Encoder) -> Self::Result {
        encoder.emit(&u64::from(self))
    }
}

impl FromCbor for Flags {
    type Error = Error;

    fn from_cbor(data: &[u8]) -> Result<(Self, bool, usize), Self::Error> {
        let (value, len) = parse_canonical::<u64, Error>(data, Error::NotCanonical)?;
        Ok((value.into(), true, len))
    }
}
