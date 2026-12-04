//! The two endpoint APIs, `hardy.application.v1` and `hardy.service.v1`, and
//! what they share.
//!
//! Both register an endpoint on the BPA and exchange bundles with it, one as
//! ADUs and one whole, and both read a server's status the same way.

pub mod application;
pub mod service;

use hardy_bpa::services::Error;
use hardy_bpv7::eid::Service;
use tonic::{Code, Status};

/// Maps the status a session stream ends with to the component's error.
///
/// A code the server sends only when it has ended the session maps to
/// `Disconnected`. Any other code, a transport failure included, maps to
/// `Internal`, which keeps the status and its message.
fn session_error(status: Status) -> Error {
    match status.code() {
        Code::Unauthenticated | Code::Unavailable | Code::DeadlineExceeded => Error::Disconnected,
        _ => Error::Internal(status.into()),
    }
}

/// Maps a status from a data-plane call to the component's error.
///
/// As [`session_error`], except that a code the server sends for a single
/// exchange ends only that exchange: a cancelled or truncated transfer is
/// `StreamCancelled`, a bundle the BPA already holds is `DuplicateBundle`, and
/// a bundle a filter refused is `Dropped`.
fn transfer_error(status: Status) -> Error {
    match status.code() {
        Code::Cancelled | Code::Aborted => Error::StreamCancelled,
        Code::AlreadyExists => Error::DuplicateBundle,
        Code::FailedPrecondition => Error::Dropped(None),
        // A `DEADLINE_EXCEEDED` means the server has closed the session over
        // a stall, not that one exchange was lost.
        _ => session_error(status),
    }
}

/// Maps a status from the registration handshake to the component's error.
///
/// As [`session_error`], except that `ALREADY_EXISTS` is `ServiceIdInUse` and
/// `FAILED_PRECONDITION` is `NoDtnNodeId` or `NoIpnNodeId`, by the scheme of
/// `service_id`. The status carries no id, so the caller passes the one it
/// asked for. A request with no `service_id` asks for a service number of the
/// BPA's choosing, in the ipn scheme; no other session can hold a number the
/// BPA has not yet chosen, so `ALREADY_EXISTS` on such a request is outside
/// the contract and maps to `Internal`.
fn registration_error(status: Status, service_id: Option<&Service>) -> Error {
    match (status.code(), service_id) {
        (Code::AlreadyExists, Some(Service::Ipn(n))) => Error::ServiceIdInUse(n.to_string()),
        (Code::AlreadyExists, Some(Service::Dtn(name))) => Error::ServiceIdInUse(name.to_string()),
        (Code::AlreadyExists, None) => Error::Internal(status.into()),
        (Code::FailedPrecondition, Some(Service::Dtn(_))) => Error::NoDtnNodeId,
        (Code::FailedPrecondition, Some(Service::Ipn(_)) | None) => Error::NoIpnNodeId,
        _ => session_error(status),
    }
}
