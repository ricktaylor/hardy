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

use hardy_async::sync::spin::Mutex;
use hardy_bpa::async_trait;
use hardy_bpv7::eid;
use std::sync::{Arc, Weak};
use tracing::{debug, info, trace, warn};

/// Logs a message the peer was not expected to send: the event at `debug!`
/// (L11), the message itself only at `trace!` (L17).
macro_rules! unexpected_msg {
    ($message:literal, $msg:expr) => {{
        debug!($message);
        trace!(msg = ?$msg, $message);
    }};
}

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

/// A gRPC status as its message followed by its causes, on one line.
///
/// `tonic::Status`'s own `Display` includes its source through `Debug`.
pub(crate) struct StatusText<'a>(pub(crate) &'a tonic::Status);

impl core::fmt::Display for StatusText<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write_chain(
            f,
            self.0.message().to_string(),
            core::error::Error::source(self.0),
        )
    }
}

// Writes `text`, then each cause whose message `text` and the earlier causes
// do not already contain: hyper and tonic repeat their source's message in
// their own.
fn write_chain(
    f: &mut core::fmt::Formatter<'_>,
    mut text: String,
    mut source: Option<&(dyn core::error::Error + 'static)>,
) -> core::fmt::Result {
    while let Some(e) = source {
        let cause = e.to_string();
        if !text.contains(&cause) {
            text.push_str(": ");
            text.push_str(&cause);
        }
        source = e.source();
    }
    f.write_str(&text)
}

/// An error followed by its causes, on one line.
pub(crate) struct ErrorChain<'a>(pub(crate) &'a (dyn core::error::Error + 'static));

impl core::fmt::Display for ErrorChain<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write_chain(f, self.0.to_string(), self.0.source())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct Layer {
        message: &'static str,
        source: Option<Box<Layer>>,
    }

    impl core::fmt::Display for Layer {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.write_str(self.message)
        }
    }

    impl core::error::Error for Layer {
        fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
            self.source.as_deref().map(|e| e as _)
        }
    }

    fn layer(message: &'static str, source: Option<Layer>) -> Layer {
        Layer {
            message,
            source: source.map(Box::new),
        }
    }

    #[test]
    fn error_chain_skips_a_cause_its_message_repeats() {
        let error = layer(
            "h2 protocol error: error reading a body from connection",
            Some(layer(
                "error reading a body from connection",
                Some(layer("stream closed because of a broken pipe", None)),
            )),
        );

        assert_eq!(
            ErrorChain(&error).to_string(),
            "h2 protocol error: error reading a body from connection: stream closed because of a broken pipe"
        );
    }
}
