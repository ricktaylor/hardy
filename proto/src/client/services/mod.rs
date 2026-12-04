//! One session type per API, and the functions they share.
//!
//! An API's `*Session` is created by its `subscribe`, which performs the
//! registration handshake and hands the component its sink, and driven by
//! `handle_events`, which runs the event loop until the session ends.

pub mod cla;
pub mod endpoint;
pub mod routing;

use core::ops::ControlFlow;

use hardy_async::CancellationToken;
use tonic::{Status, Streaming};
use tracing::debug;

use crate::grammar::Registration;

/// The capacity of the request channel of a data-plane call.
///
/// One message queues while tonic sends the one before it.
pub const TRANSFER_REQUEST_CAPACITY: usize = 2;

/// The capacity of the request channel of a session's `Subscribe` call.
pub const SUBSCRIBE_REQUEST_CAPACITY: usize = 4;

/// Reads the `Registration` event that opens a session's response stream.
///
/// # Errors
///
/// Returns the stream's own status if it fails, and `INTERNAL` if the stream
/// ends or yields any other event first. That `INTERNAL` is the client's own
/// status for an answer the contract does not allow.
async fn expect_registration<M: Registration>(
    events: &mut Streaming<M>,
) -> Result<M::Registration, Status> {
    events
        .message()
        .await?
        .and_then(Registration::into_registration)
        .ok_or_else(|| Status::internal("the session stream did not open with a Registration"))
}

/// Reads the next event from a session stream, unless `cancel` fires first.
///
/// `Break(None)` means the session ended cleanly, by cancellation or by the
/// stream closing; `Break(Some(status))` means it failed.
async fn next_event<M>(
    events: &mut Streaming<M>,
    cancel: &CancellationToken,
) -> ControlFlow<Option<Status>, M> {
    let message = tokio::select! {
        biased;
        _ = cancel.cancelled() => return ControlFlow::Break(None),
        message = events.message() => message,
    };
    match message {
        Ok(Some(message)) => ControlFlow::Continue(message),
        Ok(None) => ControlFlow::Break(None),
        Err(status) => {
            debug!(%status, "session stream failed");
            ControlFlow::Break(Some(status))
        }
    }
}

/// Reads a response stream to its end, discarding what it yields.
///
/// Dropping a response stream cancels its call, possibly before a request
/// already sent on it reaches the server.
async fn read_to_end<M>(responses: &mut Streaming<M>) {
    while responses
        .message()
        .await
        .is_ok_and(|message| message.is_some())
    {}
}
