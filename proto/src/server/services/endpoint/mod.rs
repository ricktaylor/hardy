//! The two endpoint APIs, `hardy.application.v1` and `hardy.service.v1`, and
//! what they share.
//!
//! Both register an endpoint on the BPA and exchange bundles with it, one as
//! ADUs and one whole, so both end a collection the same way: with the `ack`
//! that commits the bundle or the `cancel` that leaves it parked.

pub mod application;
pub mod service;

use hardy_bpa::{
    services::{self, Error},
    stream::{Receiver, Segment},
};
use tonic::{Status, Streaming};
use tracing::{debug, warn};

use crate::{
    chunking::{BoundedChunkSender, MaxChunkSize},
    grammar::{Ack, Cancel, Chunk},
    server::{announce::Collection, services::is_disconnect},
    timeouts::{Stage, Timeouts},
};

/// The message the client ends a collection with.
///
/// A `cancel` is an ending the client asked for, not a fault, so the call ends
/// `OK` with nothing sent back. Keeping it out of the error leaves every
/// [`Status`] a fault.
pub enum Completion {
    /// The client sent `ack`.
    Acked,
    /// The client sent `cancel`.
    Cancelled,
}

/// Waits for the `ack` or `cancel` that ends a collection.
///
/// Any other message is ignored; the first one is logged.
///
/// # Errors
///
/// Returns `CANCELLED` if the stream ends first, and `ABORTED` if it fails.
pub async fn wait_for_completion<R: Ack + Cancel>(
    requests: &mut Streaming<R>,
) -> Result<Completion, Status> {
    let mut warned = false;

    loop {
        match requests.message().await {
            Ok(Some(request)) if request.is_ack() => return Ok(Completion::Acked),
            Ok(Some(request)) if request.is_cancel() => {
                return Ok(Completion::Cancelled);
            }
            Ok(Some(_)) if !warned => {
                warned = true;
                warn!("ignoring unexpected message on the request stream");
            }
            Ok(Some(_)) => {}
            Ok(None) => return Err(Status::cancelled("request stream closed before the ack")),
            Err(error) => {
                debug!(%error, "request stream failed");
                return Err(Status::aborted("request stream failed"));
            }
        }
    }
}

/// Streams the bundle from `stream` to the client, then waits for the `ack` or
/// `cancel` that ends the call.
///
/// `collection` holds the call's request stream, its response sender and the
/// [`CollectionGuard`](crate::server::announce::CollectionGuard) with the
/// permit for the message the call ends with, so the ending is reported even
/// when the client has filled the channel. The request stream is polled
/// alongside the transfer, since either message may arrive before the last
/// chunk; once the client has taken the last chunk,
/// [`Limits::idle`](crate::server::Limits::idle) bounds the wait for the
/// `ack`. Chunks are at most `max_chunk_size` bytes, the size the session
/// negotiated. The session ending, through `timeouts`, aborts the call.
///
/// Any ending other than the `ack` leaves the transfer where it stopped, and
/// the BPA re-reads the bundle to offer it again. Dropping this future ends the
/// call with `ABORTED`, through the guard.
///
/// # Errors
///
/// Returns [`Error::Disconnected`] if the session ended or one of its bounds
/// elapsed, and [`Error::StreamCancelled`] for every other failure; both make
/// the BPA keep the bundle. The status the call ends with is sent through the
/// reserved permit first.
pub async fn deliver<Rsp: Chunk + Send + 'static, Req: Ack + Cancel>(
    collection: Collection<Rsp, Req>,
    stream: &mut dyn Receiver<Segment>,
    timeouts: &Timeouts,
    max_chunk_size: MaxChunkSize,
) -> services::Result<()> {
    let Collection {
        mut requests,
        responses_tx,
        guard,
    } = collection;

    let mut sender = BoundedChunkSender::new(responses_tx, timeouts, stream, max_chunk_size);
    // `send_all` completes when the client takes the last chunk, which is the
    // chunk the `ack` acknowledges, so the send is polled first: otherwise an
    // `ack` arriving with it would count as one sent before the chunk.
    let transfer = tokio::select! {
        biased;
        _ = timeouts.cancelled() => Err(Status::unavailable("registration closed")),
        sent = sender.send_all() => sent,
        result = wait_for_completion(&mut requests) => match result {
            Ok(Completion::Acked) => Err(Status::invalid_argument("ack before the last chunk")),
            // A cancel is an ending the client asked for: the permit is dropped
            // unused and the stream ends `OK`.
            Ok(Completion::Cancelled) => {
                drop(guard.disarm());
                return Err(Error::StreamCancelled);
            }
            Err(status) => Err(status),
        },
    };

    let status = match transfer {
        Err(status) => status,
        Ok(()) => {
            let completion = timeouts
                .bound(Stage::Ack, wait_for_completion(&mut requests))
                .await;
            match completion {
                Ok(Completion::Acked) => {
                    drop(guard.disarm());
                    return Ok(());
                }
                Ok(Completion::Cancelled) => {
                    drop(guard.disarm());
                    return Err(Error::StreamCancelled);
                }
                Err(status) => status,
            }
        }
    };

    // The status is sent on the permit reserved before the transfer, so the

    // send does not wait on a client that left responses unread.
    let error = if is_disconnect(&status) {
        Error::Disconnected
    } else {
        Error::StreamCancelled
    };
    guard.disarm().send(Err(status));
    Err(error)
}

#[cfg(test)]
mod tests {
    use core::{
        pin::pin,
        task::{Context, Waker},
    };
    use std::sync::Arc;

    use hardy_async::CancellationToken;
    use hardy_bpa::Bytes;
    use hardy_bpv7::{bundle::Id as BundleId, creation_timestamp::CreationTimestamp};
    use http_body::Frame;
    use http_body_util::StreamBody;
    use tokio_stream::{StreamExt as _, pending};
    use tonic::{Code, codec::Codec as _};
    use tonic_prost::ProstCodec;

    use super::*;
    use crate::{
        application::{ReceiveRequest, ReceiveResponse},
        server::{Limits, announce::Announcements},
    };

    // A request stream that stays open and silent: a client that never acks.
    fn silent_requests() -> Streaming<ReceiveRequest> {
        Streaming::new_request(
            ProstCodec::<ReceiveRequest, ReceiveRequest>::default().decoder(),
            StreamBody::new(pending::<Result<Frame<Bytes>, Status>>()),
            None,
            None,
        )
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_that_takes_the_last_chunk_and_never_acks_stalls_at_the_ack_stage() {
        let timeouts = Arc::new(Timeouts::new(Limits::default(), CancellationToken::new()));
        let announcements = Announcements::<ReceiveResponse, ReceiveRequest>::default();
        let bundle_id = BundleId {
            source: "ipn:1.1".parse().unwrap(),
            timestamp: CreationTimestamp::now(),
            fragment_info: None,
        };
        let mut announce = pin!(announcements.announce(&timeouts, &bundle_id, async || Ok(())));
        assert!(
            announce
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending(),
            "the announcement must wait to be collected"
        );
        let mut responses = announcements
            .collect(&bundle_id, silent_requests())
            .expect("the bundle is announced");
        let collection = announce
            .await
            .expect("the collection must win the hand-over");

        let adu = Bytes::from_static(b"taken but never acked");
        let mut stream = adu.clone();
        let deliver = deliver(collection, &mut stream, &timeouts, MaxChunkSize::default());
        // The client reads every chunk as it is sent and never acks, so the
        // only bound that can elapse is the ack stage's.
        let reader = async {
            let mut chunks = Vec::new();
            let mut ending = None;
            while let Some(message) = responses.next().await {
                match message {
                    Ok(chunk) => chunks.push(chunk),
                    Err(status) => ending = Some(status),
                }
            }
            (chunks, ending)
        };
        let (result, (chunks, ending)) = tokio::join!(deliver, reader);

        assert!(
            matches!(result, Err(Error::Disconnected)),
            "a stall closes the session, so the BPA must keep the bundle"
        );
        assert_eq!(chunks, [ReceiveResponse::chunk(Segment::Final(adu))]);
        let ending = ending.expect("the stall must be told to the client");
        assert_eq!(ending.code(), Code::DeadlineExceeded);
        assert_eq!(
            timeouts.timed_out().await,
            Stage::Ack,
            "the stall must be recorded against the ack stage"
        );
    }
}
