//! The block data model: [`Block`], its [`Type`], [`Flags`] and [`Payload`].

use alloc::boxed::Box;
use core::{
    cmp::Ordering,
    fmt,
    hash::{Hash, Hasher},
    ops::Range,
};

use hardy_cbor::{
    decode::{FromCbor, parse_exact},
    encode::{Array, Encoder, Raw, ToCbor, emit_array},
};

use crate::{Error, crc};
/// The block processing control flags (RFC 9171 §4.2.4).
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
    /// The block is replicated in every fragment of the bundle.
    pub must_replicate: bool,
    /// A status report is requested if processing the block fails.
    pub report_on_failure: bool,
    pub delete_bundle_on_failure: bool,
    pub delete_block_on_failure: bool,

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
    must_replicate: bool,
    #[serde(default, skip_serializing_if = "<&bool as core::ops::Not>::not")]
    report_on_failure: bool,
    #[serde(default, skip_serializing_if = "<&bool as core::ops::Not>::not")]
    delete_bundle_on_failure: bool,
    #[serde(default, skip_serializing_if = "<&bool as core::ops::Not>::not")]
    delete_block_on_failure: bool,
    #[serde(default, skip_serializing_if = "is_zero")]
    unrecognised: u64,
}

#[cfg(feature = "serde")]
impl From<FlagsRepr> for Flags {
    fn from(repr: FlagsRepr) -> Self {
        Self {
            must_replicate: repr.must_replicate,
            report_on_failure: repr.report_on_failure,
            delete_bundle_on_failure: repr.delete_bundle_on_failure,
            delete_block_on_failure: repr.delete_block_on_failure,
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
            must_replicate: flags.must_replicate,
            report_on_failure: flags.report_on_failure,
            delete_bundle_on_failure: flags.delete_bundle_on_failure,
            delete_block_on_failure: flags.delete_block_on_failure,
            unrecognised: flags.unrecognised,
        }
    }
}

/// serde's `skip_serializing_if` predicate for the `unrecognised` fields.
#[cfg(feature = "serde")]
pub(crate) const fn is_zero(bits: &u64) -> bool {
    *bits == 0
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

impl From<&Flags> for u64 {
    fn from(value: &Flags) -> Self {
        let mut flags = value.unrecognised;
        if value.must_replicate {
            flags |= 1 << 0;
        }
        if value.report_on_failure {
            flags |= 1 << 1;
        }
        if value.delete_bundle_on_failure {
            flags |= 1 << 2;
        }
        if value.delete_block_on_failure {
            flags |= 1 << 4;
        }
        flags
    }
}

impl From<u64> for Flags {
    fn from(value: u64) -> Self {
        let mut flags = Self::default();
        let mut unrecognised = value;

        if (value & (1 << 0)) != 0 {
            flags.must_replicate = true;
            unrecognised &= !(1 << 0);
        }
        if (value & (1 << 1)) != 0 {
            flags.report_on_failure = true;
            unrecognised &= !(1 << 1);
        }
        if (value & (1 << 2)) != 0 {
            flags.delete_bundle_on_failure = true;
            unrecognised &= !(1 << 2);
        }
        if (value & (1 << 4)) != 0 {
            flags.delete_block_on_failure = true;
            unrecognised &= !(1 << 4);
        }

        flags.unrecognised = unrecognised;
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
        let (value, len) = crate::error::parse_canonical::<u64, _>(data, Error::NotCanonical)?;
        Ok((value.into(), true, len))
    }
}

impl Flags {
    /// The nominal flags of block 0: the primary block has no flags field on
    /// the wire, so these are never encoded.
    pub fn primary() -> Self {
        Self {
            must_replicate: true,
            report_on_failure: true,
            delete_bundle_on_failure: true,
            delete_block_on_failure: false,
            unrecognised: 0,
        }
    }
}

/// The type of a block (RFC 9171 §4.2.1).
///
/// An [`Unrecognised`](Type::Unrecognised) code that names a known type is an
/// alias of it: equality compares the code, pattern matching does not, so code
/// that matches on named variants must [`canonicalize`](Type::canonicalize)
/// first. Serde canonicalizes both ways.
#[derive(Debug, Copy, Clone)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(from = "TypeRepr", into = "TypeRepr")
)]
pub enum Type {
    /// Primary Block (type code 0).
    Primary,
    /// Payload Block (type code 1).
    Payload,
    /// Previous Node Block (type code 6).
    PreviousNode,
    /// Bundle Age Block (type code 7).
    BundleAge,
    /// Hop Count Block (type code 10).
    HopCount,
    /// Block Integrity Block (from BPSec, RFC 9172).
    BlockIntegrity,
    /// Block Confidentiality Block (from BPSec, RFC 9172).
    BlockSecurity,
    /// An unrecognized block type with its type code.
    Unrecognised(u64),
}

impl Type {
    /// Folds an [`Unrecognised`](Type::Unrecognised) alias of a known code back
    /// to its named variant.
    ///
    /// Policy that matches on named variants without it misreads the type the
    /// bytes carry.
    #[must_use]
    pub fn canonicalize(self) -> Self {
        Self::from(u64::from(self))
    }

    /// Returns `true` if this is not an [`Unrecognised`](Type::Unrecognised)
    /// alias of a known code, which `==` cannot tell.
    #[must_use]
    pub fn is_canonical(&self) -> bool {
        match self {
            Self::Unrecognised(code) => matches!(Self::from(*code), Self::Unrecognised(_)),
            _ => true,
        }
    }
}

impl PartialEq for Type {
    fn eq(&self, other: &Self) -> bool {
        u64::from(*self) == u64::from(*other)
    }
}

impl Eq for Type {}

impl PartialOrd for Type {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Type {
    fn cmp(&self, other: &Self) -> Ordering {
        u64::from(*self).cmp(&u64::from(*other))
    }
}

impl Hash for Type {
    fn hash<H: Hasher>(&self, state: &mut H) {
        u64::from(*self).hash(state);
    }
}

/// The serde form, canonicalized both ways.
#[cfg(feature = "serde")]
#[derive(serde::Serialize, serde::Deserialize)]
enum TypeRepr {
    Primary,
    Payload,
    PreviousNode,
    BundleAge,
    HopCount,
    BlockIntegrity,
    BlockSecurity,
    Unrecognised(u64),
}

#[cfg(feature = "serde")]
impl From<TypeRepr> for Type {
    fn from(repr: TypeRepr) -> Self {
        match repr {
            TypeRepr::Primary => Self::Primary,
            TypeRepr::Payload => Self::Payload,
            TypeRepr::PreviousNode => Self::PreviousNode,
            TypeRepr::BundleAge => Self::BundleAge,
            TypeRepr::HopCount => Self::HopCount,
            TypeRepr::BlockIntegrity => Self::BlockIntegrity,
            TypeRepr::BlockSecurity => Self::BlockSecurity,
            TypeRepr::Unrecognised(code) => Self::Unrecognised(code),
        }
        .canonicalize()
    }
}

#[cfg(feature = "serde")]
impl From<Type> for TypeRepr {
    fn from(block_type: Type) -> Self {
        match block_type.canonicalize() {
            Type::Primary => Self::Primary,
            Type::Payload => Self::Payload,
            Type::PreviousNode => Self::PreviousNode,
            Type::BundleAge => Self::BundleAge,
            Type::HopCount => Self::HopCount,
            Type::BlockIntegrity => Self::BlockIntegrity,
            Type::BlockSecurity => Self::BlockSecurity,
            Type::Unrecognised(code) => Self::Unrecognised(code),
        }
    }
}

impl From<Type> for u64 {
    fn from(value: Type) -> Self {
        match value {
            Type::Primary => 0,
            Type::Payload => 1,
            Type::PreviousNode => 6,
            Type::BundleAge => 7,
            Type::HopCount => 10,
            Type::BlockIntegrity => 11,
            Type::BlockSecurity => 12,
            Type::Unrecognised(v) => v,
        }
    }
}

impl From<u64> for Type {
    fn from(value: u64) -> Self {
        match value {
            0 => Type::Primary,
            1 => Type::Payload,
            6 => Type::PreviousNode,
            7 => Type::BundleAge,
            10 => Type::HopCount,
            11 => Type::BlockIntegrity,
            12 => Type::BlockSecurity,
            value => Type::Unrecognised(value),
        }
    }
}

impl ToCbor for Type {
    type Result = ();

    fn to_cbor(&self, encoder: &mut Encoder) -> Self::Result {
        encoder.emit(&u64::from(*self))
    }
}

impl FromCbor for Type {
    type Error = Error;

    fn from_cbor(data: &[u8]) -> Result<(Self, bool, usize), Self::Error> {
        let (value, len) = crate::error::parse_canonical::<u64, _>(data, Error::NotCanonical)?;
        Ok((value.into(), true, len))
    }
}

/// A block's payload: a slice of the bundle's bytes, or a decrypted copy.
pub enum Payload<'a> {
    /// A borrowed slice: the block's wire bytes, or a decrypted payload lent
    /// by a caching reader, so not always a sub-slice of the bundle buffer.
    Borrowed(&'a [u8]),
    /// An owned byte slice, typically holding a decrypted payload.
    Decrypted(zeroize::Zeroizing<Box<[u8]>>),
}

impl Payload<'_> {
    pub fn len(&self) -> usize {
        match self {
            Payload::Borrowed(items) => items.len(),
            Payload::Decrypted(zeroizing) => zeroizing.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        match self {
            Payload::Borrowed(items) => items.is_empty(),
            Payload::Decrypted(zeroizing) => zeroizing.is_empty(),
        }
    }
}

impl fmt::Debug for Payload<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_ref().fmt(f)
    }
}

impl AsRef<[u8]> for Payload<'_> {
    fn as_ref(&self) -> &[u8] {
        match self {
            Self::Borrowed(arg0) => arg0,
            Self::Decrypted(arg0) => arg0.as_ref(),
        }
    }
}

/// A block's BIB coverage, including the case where an encrypted BIB's
/// targets are unknown.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(tag = "state", content = "block_number"))]
pub enum BibCoverage {
    /// No BIB is known to target this block.
    #[default]
    None,
    /// A BIB at the given block number targets this block.
    Some(u64),
    /// An encrypted BIB could not be decrypted, so it may target this block.
    ///
    /// The parser marks only BCB-covered blocks, as RFC 9172 §3.9 lets an
    /// encrypted BIB target only those.
    Maybe,
}

#[cfg(feature = "serde")]
fn bib_is_none(bib: &BibCoverage) -> bool {
    matches!(bib, BibCoverage::None)
}

/// A block's header fields and the ranges its bytes occupy in the bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Block {
    #[cfg_attr(feature = "serde", serde(rename = "type"))]
    pub block_type: Type,
    pub flags: Flags,
    pub crc_type: crc::CrcType,
    #[cfg_attr(feature = "serde", serde(default, skip_serializing_if = "bib_is_none"))]
    pub bib: BibCoverage,
    /// The block number of the BCB that protects this block, if any.
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub bcb: Option<u64>,
    /// The bytes the block occupies in the bundle, CBOR array wrapper included.
    ///
    /// `u64`, as a streamed bundle need not fit in `usize`.
    pub extent: Range<u64>,
    /// The block-type-specific data bytes within [`extent`](Self::extent).
    pub data: Range<u64>,
}

impl Default for Block {
    fn default() -> Self {
        Self {
            block_type: Type::Payload,
            flags: Flags::default(),
            crc_type: crc::CrcType::None,
            bib: BibCoverage::None,
            bcb: None,
            extent: 0..0,
            data: 0..0,
        }
    }
}

impl Block {
    /// The bundle-absolute range of the block's payload.
    ///
    /// Only the payload block's `end` can exceed `usize`, as the parser bounds
    /// every pre-payload offset ([`Error::PrePayloadTooLarge`]).
    pub fn payload_range(&self) -> Range<u64> {
        self.extent.start + self.data.start..self.extent.start + self.data.end
    }

    /// The block's payload bytes sliced from `source`, the complete bundle
    /// buffer the offsets were parsed against, or `None` if they fall outside
    /// it.
    ///
    /// A bundle not held whole in memory is read through
    /// [`payload_range`](Self::payload_range) instead.
    pub fn payload<'a>(&self, source: &'a [u8]) -> Option<&'a [u8]> {
        let r = self.payload_range();
        let (Ok(start), Ok(end)) = (usize::try_from(r.start), usize::try_from(r.end)) else {
            return None;
        };
        source.get(start..end)
    }

    /// Decodes the payload in `source` as a single CBOR `T` with no trailing
    /// bytes.
    ///
    /// `Ok(None)` when no plaintext is resident, as under a BCB or in a
    /// headers-only buffer.
    pub fn extract<T>(&self, source: &[u8]) -> Result<Option<T>, Error>
    where
        T: FromCbor,
        T::Error: From<hardy_cbor::decode::Error>,
        Error: From<T::Error>,
    {
        if self.bcb.is_some() {
            return Ok(None);
        }
        self.payload(source)
            .map(parse_exact)
            .transpose()
            .map_err(Error::from)
    }

    pub(crate) fn emit(
        &mut self,
        block_number: u64,
        data: &[u8],
        array: &mut Array,
    ) -> Result<(), Error> {
        let extent = array.emit(&Raw(&crc::append_crc_value(
            self.crc_type,
            emit_array(
                Some(if matches!(self.crc_type, crc::CrcType::None) {
                    5
                } else {
                    6
                }),
                |a| {
                    a.emit(&self.block_type);
                    a.emit(&block_number);
                    a.emit(&self.flags);
                    a.emit(&self.crc_type);

                    let data_range = a.emit(&hardy_cbor::encode::Bytes(data));
                    self.data = data_range.start as u64..data_range.end as u64;

                    if !matches!(self.crc_type, crc::CrcType::None) {
                        a.skip_value();
                    }
                },
            ),
        )?));
        self.extent = extent.start as u64..extent.end as u64;
        Ok(())
    }
}
