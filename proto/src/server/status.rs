//! The statuses a server ends a call with when the BPA refuses it.
//!
//! A call handler writes the [`Status`] for a fault it finds itself, where it
//! finds it. This module holds the one translation written once, a BPA error
//! becoming the status its call ends with, as one function per API.
//!
//! A status is a gRPC code and a message. The code is all a client, a proxy or
//! a retry policy reads. The message is a short phrase for a developer reading
//! a log, and it never carries a string the client sent: the client holds its
//! own request already, and a message of a length the client chooses can push
//! the status past the HTTP/2 header limit. See `proto/docs/design.md`,
//! "Errors are gRPC statuses, and no Rust type crosses the wire".

use core::fmt::Display;

use hardy_bpa::{cla, routing::agent, services};
use hardy_bpv7::status_report::ReasonCode;
use tonic::Status;
use tracing::{debug, error};

use crate::cla::AddressError;

/// Returns the `INTERNAL` status for a fault the server does not disclose.
///
/// `cause` is logged at `error` and never sent.
pub fn internal(cause: impl Display) -> Status {
    error!(%cause, "internal error");
    Status::internal("internal error")
}

/// Returns the status a call ends with for a BPA service error.
///
/// The mapping is many-to-one: nothing in the status names a BPA type. The
/// SDK rebuilds what it can from the status and the request it holds, and maps
/// the rest to its own `Internal`.
pub fn service_status(error: services::Error) -> Status {
    match error {
        services::Error::ServiceIdInUse(id) => {
            debug!(service_id = %id, "service id registered on another session");
            Status::already_exists("service id already registered")
        }
        services::Error::DtnInvalidServiceName(_) => {
            Status::invalid_argument("Register.dtn is not a valid dtn service name")
        }
        services::Error::AdministrativeEndpoint(_) => Status::invalid_argument(
            "Register.service_id names the administrative endpoint, which cannot be registered",
        ),
        services::Error::NoIpnNodeId | services::Error::NoDtnNodeId => {
            debug!(%error, "no node id for the registration");
            Status::failed_precondition("the node has no node id of the requested scheme")
        }
        services::Error::NodeId(ref inner) => {
            debug!(error = %inner, "no node id for the registration");
            Status::failed_precondition("the node's node id cannot carry this service")
        }
        services::Error::Disconnected => Status::unavailable("registration closed"),
        services::Error::PayloadTooLarge { size, max } => Status::resource_exhausted(format!(
            "the ADU of {size} bytes exceeds the limit of {max} bytes"
        )),
        services::Error::PayloadUnderrun { size, expected } => Status::invalid_argument(format!(
            "the ADU was declared as {expected} bytes, only {size} arrived"
        )),
        services::Error::PayloadUnaddressable { total_len } => Status::resource_exhausted(format!(
            "the ADU of {total_len} bytes cannot be addressed on this node"
        )),
        services::Error::InvalidDestination(_) => {
            Status::invalid_argument("the bundle's source is not the registered endpoint")
        }
        services::Error::FragmentedBundle => {
            Status::invalid_argument("the bundle is a fragment, which a source never emits")
        }
        services::Error::StreamCancelled => Status::cancelled("transfer cancelled"),
        // RFC 9171 reserves reason code 255: `ReasonCode` holds it as
        // unassigned, but no report may carry it, so the status names no such
        // code.
        services::Error::Dropped(reason) => Status::failed_precondition(
            match reason
                .map(u64::from)
                .filter(|code| ReasonCode::try_from(*code).is_ok())
            {
                Some(code) => format!("bundle refused by a filter, reason code {code}"),
                None => "bundle refused by a filter".to_string(),
            },
        ),
        services::Error::DuplicateBundle => Status::already_exists("duplicate bundle"),
        services::Error::InvalidBundle(_) => {
            Status::invalid_argument("the bytes are not a valid bundle")
        }
        services::Error::Internal(ref inner) => internal(inner),
    }
}

/// Returns the status a call ends with for a BPA CLA error.
pub fn cla_status(error: cla::Error) -> Status {
    match error {
        cla::Error::AlreadyExists(name) => {
            debug!(cla = %name, "cla registered on another session");
            Status::already_exists("cla already registered")
        }
        cla::Error::Disconnected => Status::unavailable("registration closed"),
        cla::Error::StreamCancelled => Status::cancelled("transfer cancelled"),
        cla::Error::PayloadTooLarge { size, max } => Status::resource_exhausted(format!(
            "the bundle of {size} bytes exceeds the limit of {max} bytes"
        )),
        cla::Error::PayloadUnderrun { size, expected } => Status::invalid_argument(format!(
            "the bundle was declared as {expected} bytes, only {size} arrived"
        )),
        cla::Error::PayloadUnaddressable { total_len } => Status::resource_exhausted(format!(
            "the bundle of {total_len} bytes cannot be addressed on this node"
        )),
        cla::Error::Internal(ref inner) => internal(inner),
    }
}

/// Names the `ClaAddress` field at fault.
impl From<AddressError> for Status {
    fn from(error: AddressError) -> Self {
        Status::invalid_argument(match error {
            AddressError::Unspecified => "ClaAddress.type is unspecified or unknown",
            AddressError::Invalid(_) => "ClaAddress.address is not an address of its type",
        })
    }
}

/// Returns the status a call ends with for a BPA routing agent error.
pub fn routing_status(error: agent::Error) -> Status {
    match error {
        agent::Error::AlreadyExists(name) => {
            debug!(routing_agent = %name, "routing agent registered on another session");
            Status::already_exists("routing agent already registered")
        }
        agent::Error::Disconnected => Status::unavailable("registration closed"),
        agent::Error::NullNextHop => {
            Status::invalid_argument("RouteAction.via is the null endpoint")
        }
        agent::Error::ViaOwnNode(_) => Status::invalid_argument("RouteAction.via is this node"),
        agent::Error::Internal(ref inner) => internal(inner),
    }
}
