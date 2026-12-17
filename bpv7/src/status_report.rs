/*!
This module provides functionality for creating, parsing, and managing BPv7 bundle status reports.

A `BundleStatusReport` is a type of `AdministrativeRecord` used in a Bundle Protocol agent to report
on the status of a bundle. This can include events like bundle reception, forwarding, delivery, and deletion.
*/

use alloc::boxed::Box;

use hardy_cbor::{
    decode::{FromCbor, Untagged, parse_array},
    encode::{Array, Encoder, ToCbor},
};
use thiserror::Error;

use crate::{
    bpsec, bundle, dtn_time,
    error::{CaptureFieldErr, HasInvalidField, require_canonical},
};
/// Errors that can occur when working with status reports.
#[derive(Error, Debug)]
pub enum Error {
    /// Indicates that an unknown administrative record type was encountered.
    #[error("Unknown administrative record type {0}")]
    UnknownAdminRecordType(u64),

    /// Indicates that a reserved and unassigned reason code (255) was used.
    #[error("Reserved Status Report Reason Code (255)")]
    ReservedStatusReportReason,

    /// Error resulting from a failure to parse a field within the status report.
    #[error("Failed to parse {field}: {source}")]
    InvalidField {
        field: &'static str,
        source: Box<Error>,
    },

    /// An EID field within the status report failed to parse.
    #[error(transparent)]
    InvalidEid(#[from] crate::eid::Error),

    /// A bundle-domain field (e.g. the creation timestamp) failed to parse.
    #[error(transparent)]
    InvalidBundle(Box<crate::Error>),

    /// Indicates a violation of the canonical CBOR encoding requirements
    /// from RFC 9171 §4.1 — non-shortest scalar encoding, non-shortest
    /// array head, or unexpected tags in a status-report field (refused
    /// from the tag's first byte, without reading the run).
    #[error("Status report violates RFC 9171 canonical CBOR encoding requirements")]
    NotCanonical,

    /// Error resulting from invalid CBOR data.
    #[error(transparent)]
    InvalidCBOR(hardy_cbor::decode::Error),
}

// Manual rather than `#[from]`: an `UnexpectedTag` from an `Untagged`
// decode is an RFC 9171 §4.1 violation in this domain, so it surfaces as
// `NotCanonical` (see `crate::error` for the rationale).
impl From<hardy_cbor::decode::Error> for Error {
    fn from(e: hardy_cbor::decode::Error) -> Self {
        match e {
            hardy_cbor::decode::Error::UnexpectedTag => Self::NotCanonical,
            e => Self::InvalidCBOR(e),
        }
    }
}

impl From<crate::Error> for Error {
    fn from(e: crate::Error) -> Self {
        Self::InvalidBundle(Box::new(e))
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

/// Represents the reason for a bundle status report.
///
/// These codes are defined in the BPv7 specification and indicate why the status report was generated.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ReasonCode {
    /// No additional information is available.
    #[default]
    NoAdditionalInformation,
    /// The bundle's lifetime has expired.
    LifetimeExpired,
    /// The bundle was forwarded over a unidirectional link.
    ForwardedOverUnidirectionalLink,
    /// The transmission of the bundle was canceled.
    TransmissionCanceled,
    /// The bundle was deleted due to depleted storage.
    DepletedStorage,
    /// The destination endpoint ID was unavailable.
    DestinationEndpointIDUnavailable,
    /// There is no known route to the destination from the reporting node.
    NoKnownRouteToDestinationFromHere,
    /// There was no timely contact with the next node on the route.
    NoTimelyContactWithNextNodeOnRoute,
    /// A block in the bundle was unintelligible.
    BlockUnintelligible,
    /// The bundle's hop limit was exceeded.
    HopLimitExceeded,
    /// Traffic was pared (i.e., some bundles were dropped).
    TrafficPared,
    /// A block in the bundle is unsupported.
    BlockUnsupported,
    /// A required security operation was missing.
    MissingSecurityOperation,
    /// An unknown security operation was encountered.
    UnknownSecurityOperation,
    /// An unexpected security operation was encountered.
    UnexpectedSecurityOperation,
    /// A security operation failed.
    FailedSecurityOperation,
    /// A conflicting security operation was encountered.
    ConflictingSecurityOperation,
    /// An unassigned reason code.
    Unassigned(u64),
}

impl From<ReasonCode> for u64 {
    fn from(value: ReasonCode) -> Self {
        match value {
            ReasonCode::NoAdditionalInformation => 0,
            ReasonCode::LifetimeExpired => 1,
            ReasonCode::ForwardedOverUnidirectionalLink => 2,
            ReasonCode::TransmissionCanceled => 3,
            ReasonCode::DepletedStorage => 4,
            ReasonCode::DestinationEndpointIDUnavailable => 5,
            ReasonCode::NoKnownRouteToDestinationFromHere => 6,
            ReasonCode::NoTimelyContactWithNextNodeOnRoute => 7,
            ReasonCode::BlockUnintelligible => 8,
            ReasonCode::HopLimitExceeded => 9,
            ReasonCode::TrafficPared => 10,
            ReasonCode::BlockUnsupported => 11,
            ReasonCode::MissingSecurityOperation => 12,
            ReasonCode::UnknownSecurityOperation => 13,
            ReasonCode::UnexpectedSecurityOperation => 14,
            ReasonCode::FailedSecurityOperation => 15,
            ReasonCode::ConflictingSecurityOperation => 16,
            ReasonCode::Unassigned(v) => v,
        }
    }
}

impl TryFrom<u64> for ReasonCode {
    type Error = Error;

    fn try_from(value: u64) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(ReasonCode::NoAdditionalInformation),
            1 => Ok(ReasonCode::LifetimeExpired),
            2 => Ok(ReasonCode::ForwardedOverUnidirectionalLink),
            3 => Ok(ReasonCode::TransmissionCanceled),
            4 => Ok(ReasonCode::DepletedStorage),
            5 => Ok(ReasonCode::DestinationEndpointIDUnavailable),
            6 => Ok(ReasonCode::NoKnownRouteToDestinationFromHere),
            7 => Ok(ReasonCode::NoTimelyContactWithNextNodeOnRoute),
            8 => Ok(ReasonCode::BlockUnintelligible),
            9 => Ok(ReasonCode::HopLimitExceeded),
            10 => Ok(ReasonCode::TrafficPared),
            11 => Ok(ReasonCode::BlockUnsupported),
            12 => Ok(ReasonCode::MissingSecurityOperation),
            13 => Ok(ReasonCode::UnknownSecurityOperation),
            14 => Ok(ReasonCode::UnexpectedSecurityOperation),
            15 => Ok(ReasonCode::FailedSecurityOperation),
            16 => Ok(ReasonCode::ConflictingSecurityOperation),
            255 => Err(Error::ReservedStatusReportReason),
            v => Ok(ReasonCode::Unassigned(v)),
        }
    }
}

/// The reason a bundle deleted for `error` is reported with.
///
/// A block this node cannot process (RFC 9171 §5.6 Step 4) is
/// [`BlockUnsupported`](ReasonCode::BlockUnsupported): an unsupported block
/// type, or a security operation it holds no key for, since RFC 9172's
/// [`FailedSecurityOperation`](ReasonCode::FailedSecurityOperation) excludes
/// misconfiguration, which a missing key is. The other RFC 9172 codes an
/// error can carry are those detectable without security policy:
/// [`UnknownSecurityOperation`](ReasonCode::UnknownSecurityOperation) for an
/// unknown security context or parameter,
/// [`FailedSecurityOperation`](ReasonCode::FailedSecurityOperation) for an
/// operation that failed to decrypt or verify, and
/// [`ConflictingSecurityOperation`](ReasonCode::ConflictingSecurityOperation)
/// for an encrypted BIB over a Previous Node or Bundle Age block, or over a
/// block no BCB encrypts.
/// [`MissingSecurityOperation`](ReasonCode::MissingSecurityOperation) and
/// [`UnexpectedSecurityOperation`](ReasonCode::UnexpectedSecurityOperation)
/// follow from security policy, never from an error. Every other error is a
/// malformed block, [`BlockUnintelligible`](ReasonCode::BlockUnintelligible)
/// (Step 3), [`MissingBundleAge`](crate::Error::MissingBundleAge) among
/// them: a bundle without a creation time whose Bundle Age block stays
/// encrypted here is refused as one without the block, not as a block this
/// node holds no key for. Whether a security reason code is sent at all is
/// security policy's to decide (RFC 9172 §7.1).
impl From<&crate::Error> for ReasonCode {
    fn from(error: &crate::Error) -> Self {
        match error {
            crate::Error::Unsupported(_) | crate::Error::InvalidBPSec(bpsec::Error::NoKey) => {
                Self::BlockUnsupported
            }
            crate::Error::InvalidBPSec(
                bpsec::Error::UnrecognisedContext(_) | bpsec::Error::UnsupportedOperation,
            ) => Self::UnknownSecurityOperation,
            crate::Error::InvalidBPSec(
                bpsec::Error::DecryptionFailed | bpsec::Error::IntegrityCheckFailed,
            ) => Self::FailedSecurityOperation,
            crate::Error::InvalidBPSec(
                bpsec::Error::EncryptedBibCoversPerHopBlock(_)
                | bpsec::Error::EncryptedBibCoversPlaintextBlock(_),
            ) => Self::ConflictingSecurityOperation,
            error if is_unknown_parameter(error) => Self::UnknownSecurityOperation,
            _ => Self::BlockUnintelligible,
        }
    }
}

/// Returns `true` if `error` is an unknown security context parameter, under
/// the `MalformedBlock` and field labels the parse of a security block wraps
/// it in.
fn is_unknown_parameter(error: &crate::Error) -> bool {
    match error {
        crate::Error::MalformedBlock { source, .. } => is_unknown_parameter(source),
        crate::Error::InvalidField { source, .. } => is_unknown_parameter(source),
        crate::Error::InvalidBPSec(error) => is_unknown_bpsec_parameter(error),
        _ => false,
    }
}

/// Returns `true` if `error` is an unknown security context parameter, under
/// the field labels the parse of the parameters wraps it in.
fn is_unknown_bpsec_parameter(error: &bpsec::Error) -> bool {
    match error {
        bpsec::Error::InvalidField { source, .. } => is_unknown_bpsec_parameter(source),
        bpsec::Error::InvalidContextParameter(_) => true,
        _ => false,
    }
}

impl ToCbor for ReasonCode {
    type Result = ();

    fn to_cbor(&self, encoder: &mut Encoder) -> Self::Result {
        encoder.emit(&u64::from(*self))
    }
}

impl FromCbor for ReasonCode {
    type Error = Error;

    fn from_cbor(data: &[u8]) -> Result<(Self, bool, usize), Self::Error> {
        let (v, len) = crate::error::parse_canonical::<u64, Error>(data, Error::NotCanonical)?;
        Ok((v.try_into()?, true, len))
    }
}

/// Represents a status assertion, which may include a timestamp.
///
/// A `StatusAssertion` is used to indicate that a particular event (e.g., reception, forwarding)
/// has occurred. It can optionally include the time at which the event happened.
#[derive(Debug, Clone)]
pub struct StatusAssertion(pub Option<time::OffsetDateTime>);

fn emit_status_assertion(a: &mut Array, sa: &Option<StatusAssertion>) {
    // This is a horrible format!
    match sa {
        None => a.emit(&[false]),
        Some(StatusAssertion(None)) => a.emit(&[true]),
        Some(StatusAssertion(Some(timestamp))) => {
            a.emit(&(true, dtn_time::DtnTime::saturating_from(*timestamp)))
        }
    }
}

fn parse_status_assertion(
    a: &mut hardy_cbor::decode::Array,
    canonical: &mut bool,
) -> Result<Option<StatusAssertion>, Error> {
    a.parse_array(|a, s, tags| {
        // RFC 9171 §4.1 carveout: indefinite-length array OK; non-shortest
        // array head and unexpected tags are RFC violations.
        if !s || !tags.is_empty() {
            return Err(Error::NotCanonical);
        }
        *canonical = *canonical && a.is_definite();

        // `require_canonical` rather than a bare parse: a bare `bool`
        // decode folds tag presence into the (discarded) canonical flag,
        // silently accepting a tagged status.
        let status: bool = require_canonical(a, "status", Error::NotCanonical)?;
        if status {
            if let Some(timestamp) = a
                .try_parse::<dtn_time::DtnTime>()
                .map_field_err::<Error>("timestamp")?
            {
                if timestamp.is_unknown() {
                    Ok::<_, Error>(Some(StatusAssertion(None)))
                } else {
                    Ok(Some(StatusAssertion(Some(timestamp.into()))))
                }
            } else {
                Ok(Some(StatusAssertion(None)))
            }
        } else {
            Ok(None)
        }
    })
}

/// Represents a bundle status report.
///
/// This struct contains information about the status of a bundle, including which events
/// have occurred (reception, forwarding, delivery, deletion) and the reason for the report.
#[derive(Default, Debug, Clone)]
pub struct BundleStatusReport {
    /// The ID of the bundle that this report pertains to.
    pub bundle_id: bundle::Id,
    /// Status assertion for when the bundle was received.
    pub received: Option<StatusAssertion>,
    /// Status assertion for when the bundle was forwarded.
    pub forwarded: Option<StatusAssertion>,
    /// Status assertion for when the bundle was delivered.
    pub delivered: Option<StatusAssertion>,
    /// Status assertion for when the bundle was deleted.
    pub deleted: Option<StatusAssertion>,
    /// The reason for this status report.
    pub reason: ReasonCode,
}

impl ToCbor for BundleStatusReport {
    type Result = ();

    fn to_cbor(&self, encoder: &mut Encoder) -> Self::Result {
        encoder.emit_array(
            Some(if self.bundle_id.fragment_info.is_none() {
                4
            } else {
                6
            }),
            |a| {
                // Statuses
                a.emit_array(Some(4), |a| {
                    emit_status_assertion(a, &self.received);
                    emit_status_assertion(a, &self.forwarded);
                    emit_status_assertion(a, &self.delivered);
                    emit_status_assertion(a, &self.deleted);
                });

                // Reason code
                a.emit(&self.reason);
                // Source EID
                a.emit(&self.bundle_id.source);
                // Creation Timestamp
                a.emit(&self.bundle_id.timestamp);

                if let Some(fragment_info) = &self.bundle_id.fragment_info {
                    // Add fragment info
                    a.emit(&fragment_info.offset);
                    a.emit(&fragment_info.total_adu_length);
                }
            },
        )
    }
}

impl FromCbor for BundleStatusReport {
    type Error = Error;

    /// Strict-canonical-with-§4.1-carveout decode: non-shortest scalars
    /// and unexpected tags are RFC violations and rejected;
    /// indefinite-length arrays are RFC-permitted and demote the
    /// returned `shortest` flag without erroring.
    fn from_cbor(data: &[u8]) -> Result<(Self, bool, usize), Self::Error> {
        parse_array(data, |a, s, tags| {
            if !s || !tags.is_empty() {
                return Err(Error::NotCanonical);
            }
            let mut canonical = a.is_definite();

            let mut report = Self::default();
            a.parse_array(|a, s, tags| {
                if !s || !tags.is_empty() {
                    return Err(Error::NotCanonical);
                }
                canonical = canonical && a.is_definite();

                report.received = parse_status_assertion(a, &mut canonical)
                    .map_field_err::<Error>("received status")?;
                report.forwarded = parse_status_assertion(a, &mut canonical)
                    .map_field_err::<Error>("forwarded status")?;
                report.delivered = parse_status_assertion(a, &mut canonical)
                    .map_field_err::<Error>("delivered status")?;
                report.deleted = parse_status_assertion(a, &mut canonical)
                    .map_field_err::<Error>("deleted status")?;

                Ok::<_, Self::Error>(())
            })
            .map_field_err::<Error>("bundle status information")?;

            report.reason = require_canonical(a, "reason", Error::NotCanonical)?;
            let source = require_canonical(a, "source", Error::NotCanonical)?;
            let timestamp = require_canonical(a, "timestamp", Error::NotCanonical)?;

            report.bundle_id = bundle::Id {
                source,
                timestamp,
                fragment_info: None,
            };

            // `Error::from` first, so a tag refused by `Untagged` is
            // labelled as this domain's `NotCanonical`, not the raw cbor
            // error.
            if let Some((Untagged(offset), s, _)) = a
                .try_parse::<(Untagged<u64>, bool, usize)>()
                .map_err(Error::from)
                .map_field_err::<Error>("fragment offset")?
            {
                if !s {
                    return Err(Error::invalid_field("fragment offset", Error::NotCanonical));
                }
                let total_adu_length =
                    require_canonical(a, "fragment total ADU length", Error::NotCanonical)?;
                report.bundle_id.fragment_info = Some(bundle::FragmentInfo {
                    offset,
                    total_adu_length,
                });
            }
            Ok((report, canonical))
        })
        .map(|((v, s), len)| (v, s, len))
    }
}

/// Represents an administrative record.
///
/// An administrative record is a special type of bundle payload that is used for network
/// management purposes. The only type currently supported is the `BundleStatusReport`.
#[derive(Debug)]
pub enum AdministrativeRecord {
    /// A bundle status report.
    BundleStatusReport(BundleStatusReport),
}

impl ToCbor for AdministrativeRecord {
    type Result = ();

    fn to_cbor(&self, encoder: &mut Encoder) -> Self::Result {
        match self {
            AdministrativeRecord::BundleStatusReport(report) => encoder.emit(&(1, report)),
        }
    }
}

impl FromCbor for AdministrativeRecord {
    type Error = Error;

    /// Strict-canonical-with-§4.1-carveout decode: non-shortest scalars
    /// and unexpected tags are RFC violations and rejected;
    /// indefinite-length arrays are RFC-permitted and demote the
    /// returned `shortest` flag without erroring.
    fn from_cbor(data: &[u8]) -> Result<(Self, bool, usize), Self::Error> {
        parse_array(data, |a, s, tags| {
            // Canonical: reject non-shortest encodings and any tags.
            if !s || !tags.is_empty() {
                return Err(Error::NotCanonical);
            }
            let canonical = a.is_definite();

            let code = require_canonical(a, "record type code", Error::NotCanonical)?;
            match code {
                1u64 => {
                    let (Untagged(r), s): (Untagged<BundleStatusReport>, bool) =
                        a.parse().map_field_err::<Error>("bundle status report")?;
                    Ok((Self::BundleStatusReport(r), canonical && s))
                }
                v => Err(Error::UnknownAdminRecordType(v)),
            }
        })
        .map(|((v, s), len)| (v, s, len))
    }
}
