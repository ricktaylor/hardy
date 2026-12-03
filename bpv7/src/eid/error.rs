use alloc::{boxed::Box, string::String};

use thiserror::Error;
/// Errors that can occur when parsing or converting an EID.
#[derive(Error, Debug)]
pub enum Error {
    /// The `ipn` allocator identifier, given here, does not fit in 32 bits.
    #[error("invalid ipn allocator id {0}")]
    IpnInvalidAllocatorId(u64),

    /// The `ipn` node number, given here, does not fit in 32 bits.
    #[error("invalid ipn node number {0}")]
    IpnInvalidNodeNumber(u64),

    /// The `ipn` service number, given here, does not fit in 32 bits.
    #[error("invalid ipn service number {0}")]
    IpnInvalidServiceNumber(u64),

    /// The scheme code, given here, is not one this crate parses.
    #[error("unsupported EID scheme {0}")]
    UnsupportedScheme(u64),

    /// The EID is not a node identifier: it carries a service component, or
    /// its scheme has no node part.
    #[error("not a NodeId")]
    InvalidNodeId,

    /// The node identifier and the service being joined belong to different
    /// schemes.
    #[error("the node id and the service have different schemes")]
    MismatchedService,

    /// The EID's text form does not parse, for the reason given.
    #[error("parse error: {0}")]
    ParseError(String),

    /// A named field of the EID failed to parse, for the reason given by its
    /// source.
    #[error("failed to parse {field}: {source}")]
    InvalidField {
        field: &'static str,
        source: Box<Error>,
    },

    /// An unknown-scheme EID's SSP is not exactly one CBOR data item.
    #[error("unknown-scheme SSP is not a single CBOR data item")]
    InvalidSsp,

    /// An unknown-scheme EID's text form has digits that are not hex.
    #[error("unknown-scheme SSP is not hex")]
    InvalidSspHex,

    /// An unknown-scheme text form names the `dtn` or `ipn` scheme.
    #[error("scheme {0} has a text form of its own, not the unknown-scheme one")]
    KnownSchemeAsUnknown(u64),

    /// Indicates a violation of the canonical CBOR encoding requirements
    /// from RFC 9171 §4.1 — non-shortest scalar encoding, non-shortest
    /// array head, or unexpected tags in an EID field (refused from the
    /// tag's first byte, without reading the run).
    #[error("the EID violates RFC 9171 canonical CBOR encoding requirements")]
    NotCanonical,

    /// The EID is not well-formed CBOR.
    #[error(transparent)]
    InvalidCBOR(hardy_cbor::decode::Error),
}

/// Manual rather than `#[from]`: an `UnexpectedTag` from an `Untagged`
/// decode is an RFC 9171 §4.1 violation in this domain, so it surfaces as
/// `NotCanonical` (see `crate::error` for the rationale).
impl From<hardy_cbor::decode::Error> for Error {
    fn from(e: hardy_cbor::decode::Error) -> Self {
        match e {
            hardy_cbor::decode::Error::UnexpectedTag => Self::NotCanonical,
            e => Self::InvalidCBOR(e),
        }
    }
}

impl crate::error::HasInvalidField for Error {
    fn invalid_field(field: &'static str, source: Self) -> Self {
        Error::InvalidField {
            field,
            source: Box::new(source),
        }
    }
}
