// Because Prost is too lose with Rustdoc comments
#![allow(clippy::doc_lazy_continuation)]

/*!
gRPC transport layer for the Hardy BPA.

This crate provides client and server implementations that allow BPA
components (CLAs, services, applications, and routing agents) to
communicate with a BPA instance over gRPC. It uses a session-oriented
bidirectional streaming RPC pattern built around `proxy::RpcProxy`,
which splits each session into independent reader and writer tasks with
message-ID correlation for request/response pairs. Stream closure drives
unregistration, ensuring automatic cleanup on disconnect or crash.

# Modules

- [`client`] -- `RemoteBpa` and per-component client sinks that connect
  to a remote BPA server.
- [`server`] -- gRPC server that exposes a local BPA to remote components,
  with configurable service endpoints.
*/

use core::{
    error::Error,
    fmt::{self, Debug, Display, Formatter, Write as _},
};
use std::sync::{Arc, Weak};

use hardy_async::sync::spin::Mutex;
use hardy_bpa::async_trait;
use hardy_bpv7::{ErrorReport, eid};
use tonic::Status;
use tracing::{
    debug,
    field::{DisplayValue, display},
    info, trace, warn,
};

pub(crate) mod proto;
pub(crate) mod proxy;

/// Cap (in bytes) on a single encoded gRPC message in either direction.
///
/// Both client and server tonic stubs are configured with this value via
/// `max_encoding_message_size` and `max_decoding_message_size`. Sinks
/// pre-check payload size against [`MAX_PAYLOAD_SIZE`] before sending so
/// an oversized message returns a typed error instead of breaking the
/// stream (which would cascade into `on_close` and unregister the
/// application).
pub const MAX_MESSAGE_SIZE: usize = 16 * 1024 * 1024;

/// Cap (in bytes) on the payload byte slice a sink will accept. Slightly
/// smaller than [`MAX_MESSAGE_SIZE`] to leave headroom for the protobuf
/// message framing (destination string, options, etc.) so a payload that
/// fits the check also fits the encoded message.
pub const MAX_PAYLOAD_SIZE: usize = MAX_MESSAGE_SIZE - 64 * 1024;

/// Client-side gRPC stubs that present a remote BPA as a local `BpaRegistration`.
pub mod client;
/// Server-side gRPC endpoints that expose a local BPA to remote components.
pub mod server;

/// The longest text from a peer, in bytes, that an event or an error records.
const MAX_PEER_TEXT: usize = 256;

/// A gRPC status from the peer, as an error: its message escaped and cut to
/// [`MAX_PEER_TEXT`] bytes, and its source the status's own.
///
/// `tonic::Status`'s own `Display` writes its source through `Debug`, and its
/// message is the peer's text.
#[derive(Debug)]
pub(crate) struct PeerStatus(pub(crate) Status);

impl Display for PeerStatus {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        for c in truncate(self.0.message()).chars() {
            if c.is_control() {
                write!(f, "{}", c.escape_default())?;
            } else {
                f.write_char(c)?;
            }
        }
        Ok(())
    }
}

impl Error for PeerStatus {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Error::source(&self.0)
    }
}

/// A failure to register a component with a remote BPA.
#[derive(Debug, thiserror::Error)]
pub(crate) enum RegistrationError {
    /// The gRPC server cannot be reached.
    #[error("cannot connect to gRPC server '{addr}'")]
    Connect {
        addr: String,
        #[source]
        source: tonic::transport::Error,
    },
    /// The BPA refused the registration stream.
    #[error("gRPC registration refused")]
    Refused(#[source] PeerStatus),
    /// The registration request was not sent.
    #[error("gRPC registration not sent")]
    NotSent(#[source] PeerStatus),
    /// The BPA sent a node ID or an EID that does not parse.
    #[error("BPA sent an invalid EID")]
    InvalidEid(#[source] eid::Error),
}

/// A gRPC status's message, as the `grpc.message` field records it.
///
/// The message can come from the peer, so it is cut to [`MAX_PEER_TEXT`]
/// bytes; the field records it with `?`, which escapes control characters.
pub(crate) fn peer_message(status: &Status) -> &str {
    truncate(status.message())
}

/// A gRPC status's source and its causes, as the `error` field records them.
///
/// `tonic::Status`'s own `Display` writes its source through `Debug`, so an
/// event records the status through its parts.
pub(crate) fn status_cause(status: &Status) -> Option<DisplayValue<ErrorReport<'_>>> {
    Error::source(status).map(|source| display(ErrorReport(source)))
}

/// Returns `text` cut to at most [`MAX_PEER_TEXT`] bytes, at a character
/// boundary.
fn truncate(text: &str) -> &str {
    let end = (0..=MAX_PEER_TEXT.min(text.len()))
        .rev()
        .find(|&end| text.is_char_boundary(end))
        .unwrap_or(0);
    &text[..end]
}

/// The name of a message's variant: its `Debug` output up to the first field.
///
/// The fields can hold bundle bytes, which an event never records.
fn variant_name(msg: &impl Debug) -> String {
    let mut name = format!("{msg:?}");
    let end = name
        .find(|c: char| !c.is_alphanumeric() && c != '_')
        .unwrap_or(name.len());
    name.truncate(end);
    name
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_stops_at_a_character_boundary() {
        let text = format!("{}é", "x".repeat(MAX_PEER_TEXT - 1));

        assert_eq!(truncate(&text), "x".repeat(MAX_PEER_TEXT - 1));
    }

    #[test]
    fn peer_status_escapes_a_line_feed_in_the_message() {
        let status = Status::internal("refused\nforged line");

        assert_eq!(PeerStatus(status).to_string(), "refused\\nforged line");
    }

    #[test]
    fn peer_status_truncates_a_long_message() {
        let status = Status::internal("x".repeat(MAX_PEER_TEXT + 1));

        assert_eq!(PeerStatus(status).to_string(), "x".repeat(MAX_PEER_TEXT));
    }

    #[derive(Debug)]
    #[expect(dead_code, reason = "only the Debug output of the field is read")]
    enum Msg {
        Receive(Vec<u8>),
    }

    #[test]
    fn variant_name_omits_the_fields() {
        assert_eq!(variant_name(&Msg::Receive(vec![1, 2, 3])), "Receive");
    }
}
