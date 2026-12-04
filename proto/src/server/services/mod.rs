//! The four APIs, and what they share: the session handshake and the waits on
//! a request stream.

pub mod cla;
pub mod endpoint;
pub mod routing;

use core::time::Duration;

use hardy_async::CancellationToken;
use hardy_bpv7::eid::{DtnNodeId, Service};
use tokio::{
    sync::{
        Semaphore, SemaphorePermit,
        mpsc::{Receiver, WeakSender},
    },
    time::sleep,
};
use tokio_stream::{Once, StreamExt as _, adapters::Chain, once, wrappers::ReceiverStream};
use tonic::{Code, Status, Streaming};
use tracing::{debug, warn};

use crate::{
    grammar::{Register, Unregister},
    timeouts::{Stage, Timeouts},
};

/// The longest name, in bytes, a client may register a component under.
///
/// The BPA holds the name for the life of the session and the server logs it.
const MAX_NAME_LEN: usize = 256;

/// Returns `name` if it is one a client may register a component under.
///
/// The BPA takes the name as a registry key without checking it.
///
/// # Errors
///
/// Returns `INVALID_ARGUMENT` if `name` is empty, longer than [`MAX_NAME_LEN`]
/// bytes, or holds a control character, which would let a client shape a log
/// line. `field` names the field in the status; no string the client sent is
/// echoed.
fn registered_name(field: &str, name: String) -> Result<String, Status> {
    if name.is_empty() {
        return Err(Status::invalid_argument(format!(
            "{field} must not be empty"
        )));
    }
    if name.len() > MAX_NAME_LEN {
        return Err(Status::invalid_argument(format!(
            "{field} exceeds the maximum of {MAX_NAME_LEN} bytes"
        )));
    }
    if name.chars().any(char::is_control) {
        return Err(Status::invalid_argument(format!(
            "{field} must not carry control characters"
        )));
    }
    Ok(name)
}

/// Returns the service id for the `dtn` demux `name`.
///
/// The BPA copies the demux into the node's endpoint id without checking it.
///
/// # Errors
///
/// Returns `INVALID_ARGUMENT` if `name` is empty, which would name the node
/// itself, longer than [`MAX_NAME_LEN`] bytes, or not a `dtn` service name.
fn dtn_service_id(name: String) -> Result<Service, Status> {
    let name = registered_name("Register.dtn", name)?;
    if !DtnNodeId::is_valid_service_name(&name) {
        return Err(Status::invalid_argument(
            "Register.dtn is not a valid dtn service name",
        ));
    }
    Ok(Service::Dtn(name.into()))
}

/// The response stream of a `Subscribe` call: the `Registration` event, then
/// the session's events.
pub type EventStream<T> = Chain<Once<Result<T, Status>>, ReceiverStream<Result<T, Status>>>;

/// Returns an [`EventStream`] that yields `first` before anything on
/// `events_rx`.
///
/// The `Registration` event cannot be sent on the channel first: the BPA may
/// announce parked bundles from inside its `register_*` call, so the channel
/// may hold deliveries before the registration exists, and the client must not
/// read them before the token that lets it collect them.
pub fn prepend<T>(first: T, events_rx: Receiver<Result<T, Status>>) -> EventStream<T> {
    once(Ok(first)).chain(ReceiverStream::new(events_rx))
}

/// Reads the `Register` that must open a `Subscribe` stream.
///
/// # Errors
///
/// Returns `UNAVAILABLE` if `cancel` fires first, `DEADLINE_EXCEEDED` if
/// `handshake` elapses first, the stream's own status if it fails, and
/// `INVALID_ARGUMENT` if the stream ends or yields any other message first.
pub async fn expect_register<R: Register>(
    requests: &mut Streaming<R>,
    cancel: &CancellationToken,
    handshake: Duration,
) -> Result<R::Registration, Status> {
    let first = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(Status::unavailable("server shutting down")),
        message = requests.message() => message,
        _ = sleep(handshake) => {
            // A peer that has not registered can repeat this at will, so it is
            // logged at `debug`.
            debug!("subscription handshake timed out");
            return Err(Status::deadline_exceeded("timed out waiting for Register"));
        }
    };
    first?
        .and_then(Register::into_register)
        .ok_or_else(|| Status::invalid_argument("the first message must be Register"))
}

/// Reads the message that must open a data-plane call, under the `handshake`
/// bound.
///
/// `metadata` names the expected message in the statuses, as `SendMetadata`.
///
/// # Errors
///
/// Returns `UNAVAILABLE` if `cancel` fires first, `DEADLINE_EXCEEDED` if
/// `handshake` elapses first, the stream's own status if it fails, and
/// `INVALID_ARGUMENT` if the stream ends first.
pub async fn expect_first<M>(
    requests: &mut Streaming<M>,
    cancel: &CancellationToken,
    handshake: Duration,
    metadata: &str,
) -> Result<M, Status> {
    let first = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(Status::unavailable("server shutting down")),
        message = requests.message() => message?,
        _ = sleep(handshake) => {
            debug!(expected = metadata, "handshake timed out");
            return Err(Status::deadline_exceeded(format!("timed out waiting for {metadata}")));
        }
    };
    first.ok_or_else(|| Status::invalid_argument(format!("the first message must be {metadata}")))
}

/// Waits for the client to end its registration, by `Unregister` or by closing
/// its request stream.
///
/// Any other message is ignored; the first one is logged.
///
/// # Errors
///
/// Returns `ABORTED` if the stream fails.
pub async fn wait_for_unregister<R: Unregister>(requests: &mut Streaming<R>) -> Result<(), Status> {
    let mut warned = false;

    loop {
        match requests.message().await {
            Ok(Some(request)) if request.is_unregister() => return Ok(()),
            Ok(Some(_)) if !warned => {
                warned = true;
                warn!("ignoring unexpected message on the session stream");
            }
            Ok(Some(_)) => {}
            Ok(None) => return Ok(()),
            Err(error) => {
                debug!(%error, "subscription stream failed");
                return Err(Status::aborted("request stream failed"));
            }
        }
    }
}

/// Acquires a permit from `transfers`, the semaphore bounding the inbound
/// transfers a session has open, waiting at most the idle bound.
///
/// A call waiting here holds only its metadata, and the client is the one
/// waiting, so the wait is not one of the session's [`Stage`]s: it fails this
/// call alone.
///
/// # Errors
///
/// Returns `UNAVAILABLE` if the session ends first, and `RESOURCE_EXHAUSTED`
/// if no transfer ends within [`Limits::idle`](crate::server::Limits::idle).
pub async fn transfer_permit<'a>(
    transfers: &'a Semaphore,
    timeouts: &Timeouts,
) -> Result<SemaphorePermit<'a>, Status> {
    tokio::select! {
        biased;
        _ = timeouts.cancelled() => Err(Status::unavailable("registration closed")),
        permit = transfers.acquire() => {
            permit.map_err(|_| Status::unavailable("registration closed"))
        }
        () = sleep(timeouts.limits().idle) => {
            Err(Status::resource_exhausted("too many transfers open on this session"))
        }
    }
}

/// Returns `true` if `status` ends the session rather than one exchange on it.
///
/// A stall and a closed registration both end the session; any other status
/// ends one exchange. The client SDK applies the same test, plus
/// `UNAUTHENTICATED`, which a server sends only before a session is found.
pub fn is_disconnect(status: &Status) -> bool {
    matches!(status.code(), Code::DeadlineExceeded | Code::Unavailable)
}

/// Sends `event` on a session's event stream.
///
/// # Errors
///
/// Returns `UNAVAILABLE` if the session has ended or the event channel is
/// closed, and `DEADLINE_EXCEEDED` at [`Stage::Event`] if the channel stays
/// full for the idle bound.
pub async fn send_event<T>(
    events_tx: &WeakSender<Result<T, Status>>,
    timeouts: &Timeouts,
    event: T,
) -> Result<(), Status> {
    let Some(events_tx) = events_tx.upgrade() else {
        return Err(Status::unavailable("registration closed"));
    };
    let permit = timeouts
        .bound(Stage::Event, async {
            events_tx
                .reserve()
                .await
                .map_err(|_| Status::unavailable("registration closed"))
        })
        .await?;
    permit.send(Ok(event));
    Ok(())
}

/// Returns the subject of a session token: the API and the service id, or
/// `dynamic` when the BPA chooses the service number.
fn token_subject(api: &str, service: Option<&Service>) -> String {
    match service {
        Some(Service::Ipn(n)) => format!("{api}:ipn:{n}"),
        Some(Service::Dtn(name)) => format!("{api}:dtn:{name}"),
        None => format!("{api}:dynamic"),
    }
}

#[cfg(test)]
pub mod tests {
    use core::{future::Future, time::Duration};
    use std::{net::SocketAddr, sync::Arc};

    use hardy_bpa::{bpa::Bpa, node_ids::NodeIds};
    use hardy_bpv7::eid::{IpnNodeId, NodeId};
    use tokio::{net::TcpListener, spawn};
    use tonic::transport::server::{Router, TcpIncoming};

    // The timeout only bounds a regression; correct code completes at once.
    // `tokio::time::timeout` is qualified because this helper takes its name.
    pub async fn timeout<F: Future>(future: F) -> F::Output {
        tokio::time::timeout(Duration::from_secs(10), future)
            .await
            .expect("test timed out")
    }

    pub fn ipn1() -> NodeIds {
        NodeIds::try_from(
            [NodeId::Ipn(IpnNodeId {
                allocator_id: 0,
                node_number: 1,
            })]
            .as_slice(),
        )
        .unwrap()
    }

    pub async fn build_bpa(node_ids: NodeIds, status_reports: bool) -> Arc<Bpa> {
        let bpa = Arc::new(
            Bpa::builder()
                .node_ids(node_ids)
                .status_reports(status_reports)
                // The RFC 9171 validity checks are policy, not the contract
                // under test, so none sits between the wire and the assertions.
                .primary_block_integrity(false)
                .bundle_age_required(false)
                .build()
                .await
                .unwrap(),
        );
        bpa.start(false).await;
        bpa
    }

    pub async fn serve(router: Router) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let incoming = TcpIncoming::from(listener).with_nodelay(Some(true));
        spawn(router.serve_with_incoming(incoming));
        address
    }
}
