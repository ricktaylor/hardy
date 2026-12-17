//! [`Tcpclv4`]: the TCPCL entity — the CLA that registers with a BPA.

use core::mem::take;
use std::{
    fmt::{self, Debug, Formatter},
    net::{SocketAddr, TcpListener},
    num::{NonZeroU32, NonZeroU64, NonZeroUsize},
    sync::{Arc, Mutex},
};

use hardy_async::{TaskPool, sync::spin::Once};
use hardy_bpa::{
    Bytes, async_trait,
    cla::{
        self, Cla, ClaAddress, ClaAddressType, ClaInit, ForwardBundleResult, Sink, TransferOutcome,
    },
    stream::{Receiver, buffer_stream},
};
use hardy_bpv7::{bundle::Id, eid::NodeId};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use trace_err::*;
#[cfg(feature = "instrument")]
use tracing::instrument;
use tracing::{debug, error, info, warn};

use crate::{
    ContactTimeout, Error, KeepaliveInterval,
    builder::Tcpclv4Builder,
    connection::{
        ConnectionRegistry, OnBusy, connect::Connector, context::ConnectionContext,
        listen::Listener,
    },
    session,
    tls::Tls,
};

/// Registration-time state from BPA.
struct Inner {
    sink: Arc<dyn Sink>,
    node_ids: Arc<[NodeId]>,
    // The advertised transfer MRU: the configured value clamped to the
    // BPA's dispatch size cap, so a peer is never invited to send a
    // transfer the BPA would deterministically refuse.
    transfer_mru: NonZeroU64,
    // The advertised segment MRU, clamped to the transfer MRU above: a
    // single segment larger than any completable transfer would be an
    // invitation the session could only answer with XFER_REFUSE.
    segment_mru: NonZeroU64,
}

/// TCPCLv4 Convergence Layer Adapter (RFC 9174).
///
/// Manages TCP connections to peer nodes, including listener and connector
/// roles, optional TLS, keepalive, and transfer segmentation. Implements
/// the BPA CLA trait so it can be registered with a BPA instance.
pub struct Tcpclv4 {
    contact_timeout: ContactTimeout,
    keepalive_interval: KeepaliveInterval,
    listeners: Mutex<Vec<TcpListener>>,
    connection_rate_limit: NonZeroU32,
    segment_mru: NonZeroU64,
    transfer_mru: NonZeroU64,
    max_idle_connections: usize,
    max_outstanding_transfers: NonZeroUsize,
    max_accepted_connections: NonZeroUsize,
    /// One permit per accepted connection, held for the length of its
    /// session, across every listener.
    connection_permits: Arc<Semaphore>,
    /// The listeners' bound addresses, read when the entity is built: the
    /// sockets themselves move to their accept tasks at registration.
    listen_addresses: Vec<SocketAddr>,

    tls: Option<Arc<Tls>>,
    registry: Arc<ConnectionRegistry>,
    session_cancel_token: CancellationToken,

    inner: Once<Inner>,

    tasks: Arc<TaskPool>,
}

impl Tcpclv4 {
    /// Starts building a [`Tcpclv4`] with the defaults documented on the builder's methods.
    pub fn builder() -> Tcpclv4Builder {
        Tcpclv4Builder::new()
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        contact_timeout: ContactTimeout,
        keepalive_interval: KeepaliveInterval,
        listeners: Vec<TcpListener>,
        connection_rate_limit: NonZeroU32,
        segment_mru: NonZeroU64,
        transfer_mru: NonZeroU64,
        max_idle_connections: usize,
        max_outstanding_transfers: NonZeroUsize,
        max_accepted_connections: NonZeroUsize,
        tls: Option<Arc<Tls>>,
    ) -> Self {
        let listen_addresses = listeners
            .iter()
            .map(|listener| {
                listener
                    .local_addr()
                    .trace_expect("A bound listener has a local address")
            })
            .collect();
        Self {
            contact_timeout,
            keepalive_interval,
            listeners: Mutex::new(listeners),
            connection_rate_limit,
            segment_mru,
            transfer_mru,
            max_idle_connections,
            max_outstanding_transfers,
            max_accepted_connections,
            // `Semaphore::new` panics above `MAX_PERMITS`, and a limit that
            // high never binds.
            connection_permits: Arc::new(Semaphore::new(
                max_accepted_connections.get().min(Semaphore::MAX_PERMITS),
            )),
            listen_addresses,
            tls,
            registry: Arc::new(ConnectionRegistry::new(
                max_idle_connections,
                max_outstanding_transfers,
            )),
            session_cancel_token: CancellationToken::new(),
            inner: Once::new(),
            tasks: Arc::new(TaskPool::new()),
        }
    }

    /// The entity's set-once registration declarations, for the embedder
    /// to pass to `register_cla`: a TCP address type and the configured
    /// transfer MRU as the declared receive limit, which the BPA folds
    /// into the effective `max_bundle_size` reported back at
    /// registration. The MRU here is the pre-registration declaration:
    /// once registered, sessions advertise the effective (possibly
    /// smaller) clamped MRU.
    pub fn cla_init(&self) -> ClaInit {
        ClaInit {
            address_type: Some(ClaAddressType::Tcp),
            lane_count: None,
            max_bundle_size: Some(self.transfer_mru),
        }
    }

    /// The addresses this entity's listeners are bound to, in the order they were added to the builder.
    ///
    /// A listener added on port 0 reports the port the system assigned it. The addresses are fixed when the entity is built, so they read the same before and after registration.
    pub fn listen_addresses(&self) -> &[SocketAddr] {
        &self.listen_addresses
    }

    /// Unregisters this CLA from the BPA.
    pub async fn unregister(&self) {
        if let Some(inner) = self.inner.get() {
            inner.sink.unregister().await;
        }
    }

    /// Initiates a TCP connection to a remote peer (RFC 9174 Section 3).
    ///
    /// Makes up to 5 attempts, trying again only after an attempt times out. A dial started before registration, or after the entity has unregistered, is refused with [`cla::Error::Disconnected`]. The check is made once, as the dial starts: a dial already under way when the entity unregisters runs on, and can return `Ok` for a session that ends as soon as it starts.
    ///
    /// Dropping the returned future abandons the dial. A session it had already negotiated stays up, registered like any other, and [`sessions_closed`](Self::sessions_closed) waits for it.
    pub async fn connect(&self, remote_addr: &SocketAddr) -> cla::Result<()> {
        let context = self.connection_context().ok_or_else(|| {
            error!("connect called before on_register!");
            cla::Error::Disconnected
        })?;
        if self.session_cancel_token.is_cancelled() {
            return Err(cla::Error::Disconnected);
        }

        for _ in 0..5 {
            let conn = Connector {
                tasks: self.tasks.clone(),
                context: context.clone(),
            };
            match conn.connect(remote_addr).await {
                Ok(()) => return Ok(()),
                Err(session::Error::PeerTimeout) => {}
                Err(e) => {
                    return Err(cla::Error::Internal(Error::from(e).into()));
                }
            }
        }
        Err(cla::Error::Internal(
            Error::from(session::Error::PeerTimeout).into(),
        ))
    }

    /// Waits until this entity holds no session to `remote_addr`, dialled or accepted.
    ///
    /// Returns at once when there is none. An embedder that keeps a peer connected waits on this after [`connect`](Self::connect) succeeds, then dials again.
    ///
    /// `remote_addr` names an address, not a peer: pass the one given to `connect`. Sessions the peer opens to this entity arrive from other addresses and are not counted.
    pub async fn sessions_closed(&self, remote_addr: SocketAddr) {
        self.registry.sessions_closed(&remote_addr).await
    }

    fn connection_context(&self) -> Option<ConnectionContext> {
        let inner = self.inner.get()?;

        Some(ConnectionContext {
            contact_timeout: self.contact_timeout,
            keepalive_interval: self.keepalive_interval,
            segment_mru: inner.segment_mru,
            transfer_mru: inner.transfer_mru,
            node_ids: inner.node_ids.clone(),
            sink: inner.sink.clone(),
            registry: self.registry.clone(),
            tls: self.tls.clone(),
            session_cancel_token: self.session_cancel_token.clone(),
            task_cancel_token: self.tasks.cancel_token().clone(),
        })
    }

    fn start_listeners(&self) {
        let listeners = take(
            &mut *self
                .listeners
                .lock()
                .trace_expect("listener mutex poisoned"),
        );
        for listener in listeners {
            let context = self
                .connection_context()
                .trace_expect("start_listeners called before registration");

            let acceptor = Listener {
                connection_rate_limit: self.connection_rate_limit,
                connection_permits: self.connection_permits.clone(),
                context,
            };
            self.tasks
                .spawn(acceptor.listen(self.tasks.clone(), listener));
        }
    }
}

// Every builder input and whether the entity is registered; the runtime
// state (sessions, the BPA sink) has no useful text form. TLS shows only
// whether it is required: the material holds key bytes.
impl Debug for Tcpclv4 {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("Tcpclv4")
            .field("listen_addresses", &self.listen_addresses)
            .field("segment_mru", &self.segment_mru)
            .field("transfer_mru", &self.transfer_mru)
            .field("max_idle_connections", &self.max_idle_connections)
            .field("max_outstanding_transfers", &self.max_outstanding_transfers)
            .field("max_accepted_connections", &self.max_accepted_connections)
            .field("connection_rate_limit", &self.connection_rate_limit)
            .field("contact_timeout", &self.contact_timeout)
            .field("keepalive_interval", &self.keepalive_interval)
            .field(
                "tls_required",
                &self.tls.as_ref().map(|tls| tls.is_required()),
            )
            .field("registered", &self.inner.get().is_some())
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl Cla for Tcpclv4 {
    #[cfg_attr(feature = "instrument", instrument(skip(self, sink)))]
    async fn on_register(
        &self,
        sink: Box<dyn Sink>,
        node_ids: &[NodeId],
        max_bundle_size: Option<NonZeroU64>,
    ) {
        // The effective cap already folds this entity's declared transfer
        // MRU (`Tcpclv4::cla_init`) with the BPA's own; the min is kept
        // as a cheap guard against a registrar that ignored the declaration.
        // No negotiated cap leaves the configured MRU alone.
        let transfer_mru =
            max_bundle_size.map_or(self.transfer_mru, |cap| self.transfer_mru.min(cap));
        if transfer_mru < self.transfer_mru {
            info!(
                "Transfer MRU clamped from {} to the BPA's max bundle size {transfer_mru}",
                self.transfer_mru
            );
        }

        // A single segment can never usefully exceed the transfer it
        // belongs to, so the advertised segment MRU folds the same way.
        let segment_mru = self.segment_mru.min(transfer_mru);

        // Registration consumes the entity's sink slot and its bound
        // listener sockets, so it succeeds exactly once
        let mut first_registration = false;
        self.inner.call_once(|| {
            first_registration = true;
            Inner {
                sink: sink.into(),
                node_ids: node_ids.into(),
                transfer_mru,
                segment_mru,
            }
        });
        if !first_registration {
            warn!("Registration refused: {}", Error::AlreadyRegistered);
            return;
        }

        self.start_listeners();
        if let Some(tls) = &self.tls {
            tls.watch_crls(&self.tasks);
        }
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self)))]
    async fn on_unregister(&self) {
        // Cancel sessions first so they exit promptly when channels close
        self.session_cancel_token.cancel();

        self.registry.shutdown();

        self.tasks.shutdown().await;
    }

    // INTERIM BUFFERING: the transfer is resolved out-of-band by a spawned
    // task that retries across pooled connections, so the whole bundle is
    // assembled in memory via `stream::buffer_stream` before the offer is
    // answered. This is a deliberate stepping stone toward the full
    // streaming pipeline (a native implementation would stream segments
    // straight into XFER_SEGMENT frames, sized from `total_len`); see
    // bpa/docs/streaming_pipeline_design.md.
    #[cfg_attr(feature = "instrument", instrument(skip(self, stream)))]
    async fn forward(
        &self,
        _lane: Option<u32>,
        cla_addr: &ClaAddress,
        bundle_id: &Id,
        total_len: u64,
        stream: &mut dyn Receiver<cla::Segment>,
    ) -> cla::Result<ForwardBundleResult> {
        let context = self.connection_context().ok_or_else(|| {
            error!("forward called before on_register!");
            cla::Error::Disconnected
        })?;

        let ClaAddress::Tcp(remote_addr) = cla_addr else {
            return Ok(ForwardBundleResult::NoNeighbour);
        };

        // RFC 9174 Section 4.6: a per-bundle error, as BIBE's for the BPA's
        // cap, never `NoNeighbour`. With no session yet the bundle is accepted,
        // and the transfer fails at the session's `ConnectionTx` instead.
        if let Some(transfer_mtu) = context.registry.transfer_mtu(remote_addr)
            && total_len > transfer_mtu
        {
            return Err(cla::Error::PayloadTooLarge {
                size: total_len,
                max: transfer_mtu,
            });
        }

        let bundle = buffer_stream(stream, total_len).await?;

        debug!("Forwarding bundle to TCPCLv4 peer at {remote_addr}");

        // Take ownership of the transfer and resolve it out-of-band: the
        // session-side transmit-and-acknowledge cycle costs at least one
        // round trip, and answering the offer first keeps the BPA's egress
        // flowing while transfers overlap across pooled connections. The
        // permit bounds accepted-but-unresolved transfers per peer; awaiting
        // it withholds the verdict, which is the flow control back to the
        // BPA.
        let permits = context.registry.transfer_permits(*remote_addr);
        let permit = permits
            .acquire_owned()
            .await
            .trace_expect("Transfer permit semaphore closed");

        let tasks = self.tasks.clone();
        let bundle_id = bundle_id.clone();
        let remote_addr = *remote_addr;
        self.tasks.spawn(async move {
            let _permit = permit;

            let outcome = transmit(tasks, &context, remote_addr, bundle).await;
            if let Err(e) = context.sink.transfer_outcome(&bundle_id, outcome).await {
                debug!("Failed to report transfer outcome: {e}");
            }
        });

        Ok(ForwardBundleResult::Accepted)
    }
}

// Peers can close at random times, so a transfer is retried this many
// times before falling back to a last try on a busy session.
const DIAL_ATTEMPTS: usize = 5;

/// Returns the transfer's terminal outcome: `Completed` only once the peer
/// has acknowledged all of it.
async fn transmit(
    tasks: Arc<TaskPool>,
    context: &ConnectionContext,
    remote_addr: SocketAddr,
    mut bundle: Bytes,
) -> TransferOutcome {
    for _ in 0..DIAL_ATTEMPTS {
        bundle = match context
            .registry
            .forward(&remote_addr, bundle, OnBusy::Dial)
            .await
        {
            Ok(r) => {
                debug!("Bundle forwarded successfully using existing connection");
                return r;
            }
            Err(bundle) => {
                debug!("No free connections, will attempt to create new one");
                bundle
            }
        };

        // No dial lock means no dialled session has reached this address, an
        // accepted pool's or one with no pool: queue, never dial.
        let Some(dial_lock) = context.registry.dial_lock(remote_addr) else {
            return context
                .registry
                .forward(&remote_addr, bundle, OnBusy::Queue)
                .await
                .unwrap_or(TransferOutcome::Failed);
        };

        let _dialing = dial_lock.lock().await;
        // Checked again under the lock: the previous holder's dial may have
        // registered a session this forward can use.
        bundle = match context
            .registry
            .forward(&remote_addr, bundle, OnBusy::Dial)
            .await
        {
            Ok(r) => return r,
            Err(bundle) => bundle,
        };

        let conn = Connector {
            tasks: tasks.clone(),
            context: context.clone(),
        };
        match conn.connect(&remote_addr).await {
            Ok(()) => {}
            Err(session::Error::PeerTimeout) if !context.registry.has_sessions(&remote_addr) => {
                // Nothing to fall back to: keep dialing
            }
            Err(e) => {
                // The dial failed but a session may be up: fall back to
                // queueing on it rather than stalling the forward behind
                // further dial attempts. Silently dropped SYNs (dial
                // timeout) are the norm for firewalled peers with
                // asymmetric reachability that hold a session open without
                // being able to accept another.
                debug!("Dial to {remote_addr} failed: {e:?}; falling back to a busy session");
                return context
                    .registry
                    .forward(&remote_addr, bundle, OnBusy::Queue)
                    .await
                    .unwrap_or(TransferOutcome::Failed);
            }
        }
    }

    // Repeated dial timeouts: last try on a busy session before
    // giving up on the transfer
    context
        .registry
        .forward(&remote_addr, bundle, OnBusy::Queue)
        .await
        .unwrap_or(TransferOutcome::Failed)
}

#[cfg(test)]
mod tests {
    use core::{future::pending, iter::from_fn};
    use std::{collections::HashMap, fs, io::ErrorKind, net::Ipv6Addr};

    use hardy_bpa::{
        Bytes,
        cla::{Acceptance, Segment},
        stream::concat_stream,
    };
    use hardy_bpv7::eid::IpnNodeId;
    use rustls::CertificateError;
    use tempfile::tempdir;
    use time::OffsetDateTime;
    use tokio::{
        io::{AsyncReadExt as _, AsyncWriteExt as _},
        net::TcpStream,
        sync::{
            mpsc::{self, UnboundedReceiver, UnboundedSender, unbounded_channel},
            oneshot,
        },
        time::{Duration, timeout},
    };

    use super::*;
    use crate::{
        connection::{Connection, ConnectionTx, Origin},
        tls::tests::{Pki, SERVER_NAME, handshake_errors},
    };

    struct MockSink;

    #[async_trait]
    impl Sink for MockSink {
        async fn unregister(&self) {}

        async fn dispatch(
            &self,
            _peer_node: Option<&NodeId>,
            _peer_addr: Option<&ClaAddress>,
            _stream: &mut dyn Receiver<cla::Segment>,
        ) -> cla::Result<cla::Acceptance> {
            Ok(cla::Acceptance::Accepted)
        }

        async fn add_peer(&self, _cla_addr: ClaAddress, _node_ids: &[NodeId]) -> cla::Result<bool> {
            Ok(true)
        }

        async fn remove_peer(&self, _cla_addr: &ClaAddress) -> cla::Result<bool> {
            Ok(true)
        }

        async fn transfer_outcome(
            &self,
            _bundle_id: &Id,
            _outcome: TransferOutcome,
        ) -> cla::Result<()> {
            Ok(())
        }
    }

    // What a `RecordingSink` saw, in order.
    #[derive(Debug, PartialEq, Eq)]
    enum Event {
        Add(ClaAddress),
        Remove(ClaAddress),
        Dispatch(Option<ClaAddress>, Bytes),
    }

    // Keeps the BPA's one claim per address and reports each claim change
    // and delivered bundle, in order. `hold_next_add` parks the next
    // `add_peer` before it claims, as a BPA over gRPC that has not answered.
    struct RecordingSink {
        claims: Mutex<HashMap<ClaAddress, Vec<NodeId>>>,
        events: UnboundedSender<Event>,
        held_add: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
    }

    impl RecordingSink {
        fn new() -> (Self, UnboundedReceiver<Event>) {
            let (events, rx) = unbounded_channel();
            (
                Self {
                    claims: Mutex::new(HashMap::new()),
                    events,
                    held_add: Mutex::new(None),
                },
                rx,
            )
        }

        // Parks the next `add_peer`: the receiver resolves once that call
        // has started, and the call goes on when the sender fires.
        fn hold_next_add(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
            let (started_tx, started_rx) = oneshot::channel();
            let (release_tx, release_rx) = oneshot::channel();
            *self.held_add.lock().unwrap() = Some((started_tx, release_rx));
            (started_rx, release_tx)
        }
    }

    #[async_trait]
    impl Sink for RecordingSink {
        async fn unregister(&self) {}

        async fn dispatch(
            &self,
            _peer_node: Option<&NodeId>,
            peer_addr: Option<&ClaAddress>,
            stream: &mut dyn Receiver<Segment>,
        ) -> cla::Result<Acceptance> {
            let bundle = concat_stream(stream, usize::MAX).await.unwrap();
            _ = self
                .events
                .send(Event::Dispatch(peer_addr.cloned(), bundle));
            Ok(Acceptance::Accepted)
        }

        async fn add_peer(&self, cla_addr: ClaAddress, node_ids: &[NodeId]) -> cla::Result<bool> {
            let held = self.held_add.lock().unwrap().take();
            if let Some((started, release)) = held {
                _ = started.send(());
                _ = release.await;
            }
            let mut claims = self.claims.lock().unwrap();
            if claims.contains_key(&cla_addr) {
                return Ok(false);
            }
            claims.insert(cla_addr.clone(), node_ids.to_vec());
            _ = self.events.send(Event::Add(cla_addr));
            Ok(true)
        }

        async fn remove_peer(&self, cla_addr: &ClaAddress) -> cla::Result<bool> {
            let removed = self.claims.lock().unwrap().remove(cla_addr).is_some();
            if removed {
                _ = self.events.send(Event::Remove(cla_addr.clone()));
            }
            Ok(removed)
        }

        async fn transfer_outcome(
            &self,
            _bundle_id: &Id,
            _outcome: TransferOutcome,
        ) -> cla::Result<()> {
            Ok(())
        }
    }

    fn ipn(node_number: u32) -> NodeId {
        NodeId::Ipn(IpnNodeId {
            allocator_id: 0,
            node_number,
        })
    }

    // A registered entity, with its sink's claims, its event stream and its
    // listen address.
    type Entity = (
        Tcpclv4,
        Arc<RecordingSink>,
        UnboundedReceiver<Event>,
        SocketAddr,
    );

    // An entity for `node` listening on an ephemeral loopback port.
    async fn entity(node: u32) -> Entity {
        register(Tcpclv4::builder(), node).await
    }

    // An `entity` announcing a Transfer MRU of 8 bytes and a Segment MRU of 4,
    // so a bundle that fits takes two segments and the two SESS_INIT fields
    // cannot be mistaken for each other.
    async fn entity_with_small_mrus(node: u32) -> Entity {
        let builder = Tcpclv4::builder()
            .transfer_mru(NonZeroU64::new(8).unwrap())
            .segment_mru(NonZeroU64::new(4).unwrap());
        register(builder, node).await
    }

    async fn register(builder: Tcpclv4Builder, node: u32) -> Entity {
        let cla = builder
            .listen("127.0.0.1:0".parse().unwrap())
            .build()
            .unwrap();
        let listen = cla.listen_addresses()[0];
        let (sink, events) = RecordingSink::new();
        let sink = Arc::new(sink);
        cla.on_register(Box::new(ArcSink(sink.clone())), &[ipn(node)], None)
            .await;
        (cla, sink, events, listen)
    }

    // Shares a `RecordingSink` between the entity and the test.
    struct ArcSink(Arc<RecordingSink>);

    #[async_trait]
    impl Sink for ArcSink {
        async fn unregister(&self) {}

        async fn dispatch(
            &self,
            peer_node: Option<&NodeId>,
            peer_addr: Option<&ClaAddress>,
            stream: &mut dyn Receiver<Segment>,
        ) -> cla::Result<Acceptance> {
            self.0.dispatch(peer_node, peer_addr, stream).await
        }

        async fn add_peer(&self, cla_addr: ClaAddress, node_ids: &[NodeId]) -> cla::Result<bool> {
            self.0.add_peer(cla_addr, node_ids).await
        }

        async fn remove_peer(&self, cla_addr: &ClaAddress) -> cla::Result<bool> {
            self.0.remove_peer(cla_addr).await
        }

        async fn transfer_outcome(
            &self,
            bundle_id: &Id,
            outcome: TransferOutcome,
        ) -> cla::Result<()> {
            self.0.transfer_outcome(bundle_id, outcome).await
        }
    }

    async fn next_event(events: &mut UnboundedReceiver<Event>) -> Event {
        // The timeout only bounds a regression; the event follows at once.
        timeout(Duration::from_secs(10), events.recv())
            .await
            .expect("no sink event")
            .expect("sink dropped")
    }

    // Forwards `payload` from `cla` to `to` and waits for the peer's sink to
    // deliver it, returning the ingress address the peer recorded.
    async fn deliver(
        cla: &Tcpclv4,
        to: SocketAddr,
        payload: &'static [u8],
        peer_events: &mut UnboundedReceiver<Event>,
    ) -> Option<ClaAddress> {
        let mut bundle = Bytes::from_static(payload);
        let result = cla
            .forward(
                None,
                &ClaAddress::Tcp(to),
                &Id::default(),
                payload.len() as u64,
                &mut bundle,
            )
            .await
            .unwrap();
        assert!(matches!(result, ForwardBundleResult::Accepted));
        match next_event(peer_events).await {
            Event::Dispatch(peer_addr, bundle) if bundle == payload => peer_addr,
            e => panic!("expected the delivery of {payload:?}, got {e:?}"),
        }
    }

    // The peer dials first, so A's inbound pool holds the adjacency until A's
    // own dial takes it over. The inbound session still delivers what B sends.
    #[tokio::test]
    async fn own_dial_takes_the_adjacency_from_the_peers_session() {
        let (a, a_sink, mut a_events, a_listen) = entity(1).await;
        let (b, _b_sink, mut b_events, b_listen) = entity(2).await;

        b.connect(&a_listen).await.unwrap();
        let Event::Add(ClaAddress::Tcp(inbound)) = next_event(&mut a_events).await else {
            panic!("expected an adjacency for B's session");
        };
        assert_ne!(inbound, b_listen);
        assert_eq!(
            next_event(&mut b_events).await,
            Event::Add(ClaAddress::Tcp(a_listen))
        );

        a.connect(&b_listen).await.unwrap();
        assert_eq!(
            next_event(&mut a_events).await,
            Event::Add(ClaAddress::Tcp(b_listen))
        );
        assert_eq!(
            next_event(&mut a_events).await,
            Event::Remove(ClaAddress::Tcp(inbound))
        );
        assert_eq!(
            *a_sink.claims.lock().unwrap(),
            HashMap::from([(ClaAddress::Tcp(b_listen), vec![ipn(2)])])
        );

        // B's bundles still arrive over the session B dialled.
        assert_eq!(
            deliver(&b, a_listen, b"from B", &mut a_events).await,
            Some(ClaAddress::Tcp(inbound))
        );

        a.on_unregister().await;
        b.on_unregister().await;
    }

    // This entity dials first; the withheld session still delivers what the
    // peer sends.
    #[tokio::test]
    async fn peers_session_is_withheld_while_the_own_dial_holds_the_adjacency() {
        let (a, a_sink, mut a_events, a_listen) = entity(1).await;
        let (b, _b_sink, mut b_events, b_listen) = entity(2).await;

        a.connect(&b_listen).await.unwrap();
        assert_eq!(
            next_event(&mut a_events).await,
            Event::Add(ClaAddress::Tcp(b_listen))
        );
        // B advertises A's session until B's own dial takes over.
        let Event::Add(ClaAddress::Tcp(at_b)) = next_event(&mut b_events).await else {
            panic!("expected an adjacency for A's session at B");
        };

        b.connect(&a_listen).await.unwrap();
        assert_eq!(
            next_event(&mut b_events).await,
            Event::Add(ClaAddress::Tcp(a_listen))
        );
        assert_eq!(
            next_event(&mut b_events).await,
            Event::Remove(ClaAddress::Tcp(at_b))
        );

        // The delivery is the barrier: B's session registered at A before
        // its first bundle reached A's sink, with no claim change between.
        let Some(ClaAddress::Tcp(inbound)) = deliver(&b, a_listen, b"from B", &mut a_events).await
        else {
            panic!("expected B's session's address");
        };
        assert_ne!(inbound, b_listen);
        assert_eq!(
            *a_sink.claims.lock().unwrap(),
            HashMap::from([(ClaAddress::Tcp(b_listen), vec![ipn(2)])])
        );

        a.on_unregister().await;
        b.on_unregister().await;
    }

    async fn forward_9_bytes(cla: &Tcpclv4, to: SocketAddr) -> cla::Result<ForwardBundleResult> {
        cla.forward(
            None,
            &ClaAddress::Tcp(to),
            &Id::default(),
            9,
            &mut Bytes::from_static(b"123456789"),
        )
        .await
    }

    // RFC 9174 Section 4.6, over a session A dialled to B.
    #[tokio::test]
    async fn forward_refuses_a_bundle_over_the_peers_transfer_mru() {
        let (a, _a_sink, _a_events, _) = entity(1).await;
        let (b, _b_sink, mut b_events, b_listen) = entity_with_small_mrus(2).await;

        a.connect(&b_listen).await.unwrap();
        let Event::Add(_) = next_event(&mut b_events).await else {
            panic!("expected an adjacency for A's session");
        };

        deliver(&a, b_listen, b"12345678", &mut b_events).await;
        let r = forward_9_bytes(&a, b_listen).await.map(drop);
        assert!(
            matches!(r, Err(cla::Error::PayloadTooLarge { size: 9, max: 8 })),
            "{r:?}"
        );

        a.on_unregister().await;
        b.on_unregister().await;
    }

    // RFC 9174 Section 4.6, over a session A dialled to B, forwarding from B.
    #[tokio::test]
    async fn forward_refuses_a_bundle_over_the_transfer_mru_of_a_peer_that_dialled() {
        let (a, _a_sink, mut a_events, _) = entity_with_small_mrus(1).await;
        let (b, _b_sink, mut b_events, b_listen) = entity(2).await;

        a.connect(&b_listen).await.unwrap();
        assert_eq!(
            next_event(&mut a_events).await,
            Event::Add(ClaAddress::Tcp(b_listen))
        );
        let Event::Add(ClaAddress::Tcp(at_b)) = next_event(&mut b_events).await else {
            panic!("expected an adjacency for A's session at B");
        };

        deliver(&b, at_b, b"12345678", &mut a_events).await;
        let r = forward_9_bytes(&b, at_b).await.map(drop);
        assert!(
            matches!(r, Err(cla::Error::PayloadTooLarge { size: 9, max: 8 })),
            "{r:?}"
        );

        a.on_unregister().await;
        b.on_unregister().await;
    }

    // RFC 9174 Section 4.6. The dialled session that left its dial lock has
    // ended, so `forward` finds no pool and accepts the bundle: the transfer
    // dials, then fails at the new session without a segment sent, and the
    // session stays up for the BPA's next forward.
    #[tokio::test]
    async fn transmit_fails_a_bundle_over_the_transfer_mru_of_the_session_it_dialled() {
        let (a, _a_sink, _a_events, _) = entity(1).await;
        let (b, _b_sink, mut b_events, b_listen) = entity_with_small_mrus(2).await;
        let context = a.connection_context().unwrap();
        let (tx, _rx) = mpsc::channel(1);
        let local_addr = SocketAddr::from(([127, 0, 0, 1], 1));
        context
            .registry
            .register_session(
                Arc::new(MockSink),
                Connection {
                    tx: ConnectionTx::new(tx, u64::MAX),
                    local_addr,
                },
                b_listen,
                Origin::Dialled,
                None,
                None,
            )
            .await;
        context
            .registry
            .unregister_session(&local_addr, &b_listen)
            .await;

        let outcome = transmit(
            a.tasks.clone(),
            &context,
            b_listen,
            Bytes::from_static(b"123456789"),
        )
        .await;
        assert_eq!(outcome, TransferOutcome::Failed);
        let Event::Add(_) = next_event(&mut b_events).await else {
            panic!("expected an adjacency for A's session");
        };

        let r = forward_9_bytes(&a, b_listen).await.map(drop);
        assert!(
            matches!(r, Err(cla::Error::PayloadTooLarge { size: 9, max: 8 })),
            "{r:?}"
        );
        // The first bundle B delivers is this one, not the refused one.
        deliver(&a, b_listen, b"12345678", &mut b_events).await;

        a.on_unregister().await;
        b.on_unregister().await;
    }

    // The sink parks the registration's `add_peer`, by which point the session
    // is already in its pool.
    #[tokio::test]
    async fn dial_abandoned_while_registering_leaves_no_orphaned_pool() {
        let (a, a_sink, _a_events, _a_listen) = entity(1).await;
        let (b, _b_sink, _b_events, b_listen) = entity(2).await;

        let (registering, release) = a_sink.hold_next_add();
        let mut dial = Box::pin(a.connect(&b_listen));
        tokio::select! {
            r = &mut dial => panic!("connect returned {r:?} before its session registered"),
            // The timeout only bounds a regression; the dial follows at once.
            r = timeout(Duration::from_secs(10), registering) => {
                r.expect("the dial never reached registration")
                    .expect("the sink dropped the held call");
            }
        }
        drop(dial);
        _ = release.send(());

        b.on_unregister().await;
        // The timeout only bounds a regression; the session ends at once.
        timeout(Duration::from_secs(10), a.sessions_closed(b_listen))
            .await
            .expect("the abandoned dial's session was never unregistered");

        // Unregistration waits for the session's task, which withdraws the
        // adjacency its registration claimed.
        a.on_unregister().await;
        assert!(a_sink.claims.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn connect_before_registration_is_refused() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let cla = Tcpclv4::builder().build().unwrap();

        let r = cla.connect(&listener.local_addr().unwrap()).await;
        assert!(matches!(r, Err(cla::Error::Disconnected)), "{r:?}");
        assert_eq!(
            listener.accept().map_err(|e| e.kind()).err(),
            Some(ErrorKind::WouldBlock),
            "an unregistered entity dialled"
        );
    }

    // A smaller negotiated cap clamps it; a larger or absent one leaves it
    // alone.
    #[tokio::test]
    async fn registration_folds_transfer_mru_with_negotiated_cap() {
        let configured = NonZeroU64::new(1024 * 1024).unwrap();
        let smaller = NonZeroU64::new(configured.get() / 2).unwrap();
        let larger = NonZeroU64::new(configured.get() * 2).unwrap();

        let cla = Tcpclv4::builder().transfer_mru(configured).build().unwrap();
        cla.on_register(Box::new(MockSink), &[], Some(smaller))
            .await;
        assert_eq!(cla.inner.get().unwrap().transfer_mru, smaller);

        let cla = Tcpclv4::builder().transfer_mru(configured).build().unwrap();
        cla.on_register(Box::new(MockSink), &[], Some(larger)).await;
        assert_eq!(cla.inner.get().unwrap().transfer_mru, configured);

        let cla = Tcpclv4::builder().transfer_mru(configured).build().unwrap();
        cla.on_register(Box::new(MockSink), &[], None).await;
        assert_eq!(cla.inner.get().unwrap().transfer_mru, configured);
    }

    #[tokio::test]
    async fn registration_clamps_segment_mru_to_folded_transfer_mru() {
        let segment = NonZeroU64::new(16 * 1024).unwrap();
        let transfer = NonZeroU64::new(1024 * 1024).unwrap();
        let below_segment = NonZeroU64::new(segment.get() / 2).unwrap();

        let cla = Tcpclv4::builder()
            .segment_mru(segment)
            .transfer_mru(transfer)
            .build()
            .unwrap();
        cla.on_register(Box::new(MockSink), &[], Some(below_segment))
            .await;
        let inner = cla.inner.get().unwrap();
        assert_eq!(inner.transfer_mru, below_segment);
        assert_eq!(inner.segment_mru, below_segment);

        let cla = Tcpclv4::builder()
            .segment_mru(segment)
            .transfer_mru(transfer)
            .build()
            .unwrap();
        cla.on_register(Box::new(MockSink), &[], None).await;
        assert_eq!(cla.inner.get().unwrap().segment_mru, segment);
    }

    // A listener stands in for the peer's source port, and `transmit`
    // returning is the barrier after which a dial would be in its accept queue.
    #[tokio::test]
    async fn transmit_never_dials_an_address_no_dialled_session_reached() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();

        let cla = Tcpclv4::builder()
            .contact_timeout(ContactTimeout::new(1).unwrap())
            .build()
            .unwrap();
        cla.on_register(Box::new(MockSink), &[], None).await;
        let context = cla.connection_context().unwrap();

        let outcome = transmit(
            cla.tasks.clone(),
            &context,
            address,
            Bytes::from_static(b"bundle"),
        )
        .await;
        assert_eq!(outcome, TransferOutcome::Failed);
        assert_eq!(
            listener.accept().map_err(|e| e.kind()).err(),
            Some(ErrorKind::WouldBlock),
            "transmit dialled an address no dialled session had reached"
        );
    }

    // The accepted pool is gone by the time of the forward, as when the peer's
    // own session ends: a dial lock left at its address would send the dial to
    // the peer's source port.
    #[tokio::test]
    async fn transmit_never_dials_an_address_only_accepted_sessions_reached() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();

        let cla = Tcpclv4::builder()
            .contact_timeout(ContactTimeout::new(1).unwrap())
            .build()
            .unwrap();
        cla.on_register(Box::new(MockSink), &[], None).await;
        let context = cla.connection_context().unwrap();

        let (tx, _rx) = mpsc::channel(1);
        let local_addr = SocketAddr::from(([127, 0, 0, 1], 1));
        context
            .registry
            .register_session(
                Arc::new(MockSink),
                Connection {
                    tx: ConnectionTx::new(tx, u64::MAX),
                    local_addr,
                },
                address,
                Origin::Accepted,
                None,
                None,
            )
            .await;
        context
            .registry
            .unregister_session(&local_addr, &address)
            .await;

        let outcome = transmit(
            cla.tasks.clone(),
            &context,
            address,
            Bytes::from_static(b"bundle"),
        )
        .await;
        assert_eq!(outcome, TransferOutcome::Failed);
        assert_eq!(
            listener.accept().map_err(|e| e.kind()).err(),
            Some(ErrorKind::WouldBlock),
            "transmit dialled an address only accepted sessions had reached"
        );
    }

    // RFC 9174 Section 2.1: an entity may support zero or more passive
    // listening elements, each bound during build().
    #[test]
    fn listen_adds_bound_passive_listening_elements() {
        let cla = Tcpclv4::builder()
            .build()
            .expect("a dial-only plaintext build cannot fail");
        assert!(cla.listeners.lock().unwrap().is_empty());
        assert!(cla.listen_addresses().is_empty());
        assert!(cla.tls.is_none());

        let cla = Tcpclv4::builder()
            .listen("127.0.0.1:0".parse().unwrap())
            .listen("127.0.0.1:0".parse().unwrap())
            .build()
            .unwrap();
        let listeners = cla.listeners.lock().unwrap();
        assert_eq!(listeners.len(), 2);
        for listener in listeners.iter() {
            assert_ne!(listener.local_addr().unwrap().port(), 0);
        }
        let bound: Vec<_> = listeners
            .iter()
            .map(|listener| listener.local_addr().unwrap())
            .collect();
        assert_eq!(cla.listen_addresses(), bound);
    }

    #[test]
    fn bind_failures_surface_at_build() {
        let occupied = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = occupied.local_addr().unwrap();
        let Err(err) = Tcpclv4::builder().listen(address).build() else {
            panic!("binding an occupied port must fail");
        };
        assert!(matches!(err, Error::BindListener { .. }));
    }

    #[test]
    fn required_tls_listeners_need_an_identity() {
        let Err(err) = Tcpclv4::builder()
            .listen("127.0.0.1:0".parse().unwrap())
            .tls(
                Tls::builder()
                    .dangerous()
                    .insecure_skip_verify()
                    .required(true),
            )
            .build()
        else {
            panic!("listeners under identity-less required TLS must fail");
        };
        assert!(matches!(err, Error::RequiredTlsWithoutIdentity));
    }

    #[test]
    fn no_keepalive_disables_keepalives() {
        let cla = Tcpclv4::builder().no_keepalive().build().unwrap();
        assert!(cla.keepalive_interval.is_disabled());
    }

    // RFC 9174 Section 4.7: the negotiated keepalive is the minimum of
    // the two proposals; disabled from either side wins.
    #[test]
    fn keepalive_negotiation_is_a_minimum_where_disabled_wins() {
        assert_eq!(KeepaliveInterval::new(30).negotiate(60).get(), 30);
        assert_eq!(KeepaliveInterval::new(60).negotiate(30).get(), 30);
        assert_eq!(KeepaliveInterval::new(45).negotiate(45).get(), 45);
        assert!(KeepaliveInterval::DISABLED.negotiate(60).is_disabled());
        assert!(KeepaliveInterval::new(60).negotiate(0).is_disabled());
    }

    // The insecure stage needs no files, so the Required policy is
    // observable without touching disk.
    #[test]
    fn required_material_lands_as_the_required_policy() {
        let cla = Tcpclv4::builder()
            .tls(
                Tls::builder()
                    .dangerous()
                    .insecure_skip_verify()
                    .required(true),
            )
            .build()
            .unwrap();
        let tls = cla.tls.as_ref().expect("TLS material must be present");
        assert!(tls.is_required());
    }

    // A peer that never answers the contact header times every attempt out.
    // The paused clock stands in for the five contact timeouts, and each
    // attempt's TCP connection waits in the listener's backlog to be counted.
    #[tokio::test(start_paused = true)]
    async fn connect_gives_up_after_five_attempts() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let cla = Tcpclv4::builder().build().unwrap();
        cla.on_register(Box::new(MockSink), &[], None).await;

        let Err(cla::Error::Internal(e)) = cla.connect(&listener.local_addr().unwrap()).await
        else {
            panic!("a dial to a peer that never answers must fail");
        };
        assert!(matches!(
            e.downcast_ref::<Error>(),
            Some(Error::Session(session::Error::PeerTimeout))
        ));

        listener.set_nonblocking(true).unwrap();
        assert_eq!(from_fn(|| listener.accept().ok()).count(), 5);
    }

    // RFC 9174 Section 4.2: `dtn!`, version 4, CAN_TLS clear.
    const CONTACT_HEADER: [u8; 6] = [b'd', b't', b'n', b'!', 4, 0];

    // The same with CAN_TLS set.
    const CONTACT_HEADER_CAN_TLS: [u8; 6] = [b'd', b't', b'n', b'!', 4, 1];

    // A completed exchange proves the session task started, so its permit
    // is held.
    async fn exchange_contact_header(address: SocketAddr) -> TcpStream {
        let mut stream = TcpStream::connect(address).await.unwrap();
        stream.write_all(&CONTACT_HEADER).await.unwrap();
        assert_eq!(read_contact_header(&mut stream).await, CONTACT_HEADER);
        stream
    }

    async fn read_contact_header(stream: &mut TcpStream) -> [u8; 6] {
        let mut header = [0u8; 6];
        // A generous regression bound: the answer follows the peer's header
        // at once.
        timeout(Duration::from_secs(10), stream.read_exact(&mut header))
            .await
            .expect("no contact header")
            .expect("connection closed");
        header
    }

    // A permit is held for the length of a session.
    #[tokio::test]
    async fn max_accepted_connections_bounds_the_peers_a_listener_answers() {
        let cla = Tcpclv4::builder()
            .listen("127.0.0.1:0".parse().unwrap())
            .max_accepted_connections(NonZeroUsize::new(2).unwrap())
            .build()
            .unwrap();
        let address = cla.listen_addresses()[0];
        cla.on_register(Box::new(MockSink), &[ipn(1)], None).await;

        let first_peer = exchange_contact_header(address).await;
        let _second_peer = exchange_contact_header(address).await;
        assert_eq!(cla.connection_permits.available_permits(), 0);

        let mut third_peer = TcpStream::connect(address).await.unwrap();
        third_peer.write_all(&CONTACT_HEADER).await.unwrap();
        drop(first_peer);
        assert_eq!(read_contact_header(&mut third_peer).await, CONTACT_HEADER);
    }

    // Taken before the accept, the single permit here would be parked by
    // one listener and starve the other.
    #[tokio::test]
    async fn a_listener_takes_no_permit_before_it_accepts() {
        let cla = Tcpclv4::builder()
            .listen("127.0.0.1:0".parse().unwrap())
            .listen("127.0.0.1:0".parse().unwrap())
            .max_accepted_connections(NonZeroUsize::new(1).unwrap())
            .build()
            .unwrap();
        let addresses = cla.listen_addresses();
        let (first_address, second_address) = (addresses[0], addresses[1]);
        cla.on_register(Box::new(MockSink), &[ipn(1)], None).await;

        // The second listener first: the first starts first, so it is the
        // one that would have parked the permit.
        drop(exchange_contact_header(second_address).await);
        drop(exchange_contact_header(first_address).await);
    }

    // A peer that offers TLS and never answers the ClientHello times every
    // attempt out, like one that never sends a contact header. The paused
    // clock stands in for the five contact timeouts.
    #[tokio::test(start_paused = true)]
    async fn dialled_tls_handshake_is_bounded_by_the_contact_timeout() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (hellos_tx, mut hellos) = unbounded_channel();
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let hellos_tx = hellos_tx.clone();
                tokio::spawn(async move {
                    stream.write_all(&CONTACT_HEADER_CAN_TLS).await.unwrap();
                    let mut header = [0u8; 6];
                    stream.read_exact(&mut header).await.unwrap();
                    // The first octet of a TLS record: handshake.
                    let mut record_type = [0u8; 1];
                    stream.read_exact(&mut record_type).await.unwrap();
                    _ = hellos_tx.send(record_type[0]);
                    pending::<()>().await;
                });
            }
        });

        let cla = Tcpclv4::builder()
            .tls(Tls::builder().dangerous().insecure_skip_verify())
            .build()
            .unwrap();
        cla.on_register(Box::new(MockSink), &[], None).await;

        // A generous regression bound: the five attempts end after 75 s on
        // the paused clock.
        let Err(cla::Error::Internal(e)) = timeout(Duration::from_secs(600), cla.connect(&address))
            .await
            .expect("the dial was not given up on")
        else {
            panic!("a dial to a peer that stalls the handshake must fail");
        };
        assert!(matches!(
            e.downcast_ref::<Error>(),
            Some(Error::Session(session::Error::PeerTimeout))
        ));
        assert_eq!(
            from_fn(|| hellos.try_recv().ok()).collect::<Vec<_>>(),
            [0x16; 5]
        );
    }

    // A peer that offers TLS and then sends no ClientHello is closed after
    // the contact timeout, which frees its connection permit. The paused
    // clock stands in for the timeout.
    #[tokio::test(start_paused = true)]
    async fn accepted_tls_handshake_is_bounded_by_the_contact_timeout() {
        let pki = Pki::new("p");
        let (cert, key) = pki.identity("server", "peer.dtn.example.com");
        let cla = Tcpclv4::builder()
            .listen("127.0.0.1:0".parse().unwrap())
            .max_accepted_connections(NonZeroUsize::new(1).unwrap())
            .tls(
                Tls::builder()
                    .ca_certs(pki.ca_certs("p"))
                    .identity(cert, key),
            )
            .build()
            .unwrap();
        let address = cla.listen_addresses()[0];
        cla.on_register(Box::new(MockSink), &[ipn(1)], None).await;

        let mut stalled = TcpStream::connect(address).await.unwrap();
        stalled.write_all(&CONTACT_HEADER_CAN_TLS).await.unwrap();
        assert_eq!(
            read_contact_header(&mut stalled).await,
            CONTACT_HEADER_CAN_TLS
        );
        assert_eq!(cla.connection_permits.available_permits(), 0);

        // A generous regression bound: the handshake ends after the 15 s
        // contact timeout on the paused clock.
        let read = timeout(Duration::from_secs(600), stalled.read(&mut [0u8; 1]))
            .await
            .expect("the handshake was not given up on")
            .unwrap();
        assert_eq!(read, 0);
        assert_eq!(cla.connection_permits.available_permits(), 1);
    }

    // The CRL directory is watched from registration, so a CRL written into
    // it reaches the next handshake without a restart.
    #[tokio::test]
    async fn registration_watches_the_crl_directory() {
        let pki = Pki::new("p");
        let (cert, key) = pki.identity("server", SERVER_NAME);
        let crls = tempdir().unwrap();
        let next_update = OffsetDateTime::now_utc() + time::Duration::days(1);
        pki.crl(&crls.path().join("ca.crl"), &[], next_update);
        let cla = Tcpclv4::builder()
            .tls(
                Tls::builder()
                    .ca_certs(pki.ca_certs("p"))
                    .crls(crls.path().to_path_buf()),
            )
            .build()
            .unwrap();
        cla.on_register(Box::new(MockSink), &[ipn(1)], None).await;
        let tls = cla.tls.as_ref().unwrap();
        let mut reloads = tls.crl_reloads();

        // Written beside the directory and renamed into it, so the load
        // reads the file whole.
        let staged = tempdir().unwrap();
        pki.crl(&staged.path().join("ca.crl"), &[&cert], next_update);
        fs::rename(staged.path().join("ca.crl"), crls.path().join("ca.crl")).unwrap();

        // A generous regression bound: the reload follows the rename by
        // about a second.
        timeout(Duration::from_secs(30), reloads.changed())
            .await
            .expect("the CRLs were not reloaded")
            .unwrap();
        let server = Tls::builder()
            .ca_certs(pki.ca_certs("p"))
            .identity(cert, key)
            .build()
            .unwrap();
        assert_eq!(
            handshake_errors(&server, tls).await.1,
            Some(rustls::Error::InvalidCertificate(CertificateError::Revoked))
        );
        cla.on_unregister().await;
    }

    // The shipped default listens on `[::]`. Skipped on a host without IPv6
    // loopback.
    #[tokio::test]
    async fn a_session_runs_over_ipv6_loopback() {
        if TcpListener::bind("[::1]:0").is_err() {
            eprintln!("skipped: this host has no IPv6 loopback");
            return;
        }
        let b = Tcpclv4::builder()
            .listen("[::1]:0".parse().unwrap())
            .build()
            .unwrap();
        let b_listen = b.listen_addresses()[0];
        assert_eq!(b_listen.ip(), Ipv6Addr::LOCALHOST);
        let (b_sink, mut b_events) = RecordingSink::new();
        b.on_register(Box::new(ArcSink(Arc::new(b_sink))), &[ipn(2)], None)
            .await;
        let (a, _a_sink, mut a_events, _) = entity(1).await;

        a.connect(&b_listen).await.unwrap();
        assert_eq!(
            next_event(&mut a_events).await,
            Event::Add(ClaAddress::Tcp(b_listen))
        );
        let Event::Add(ClaAddress::Tcp(inbound)) = next_event(&mut b_events).await else {
            panic!("expected an adjacency for A's session");
        };
        assert_eq!(inbound.ip(), Ipv6Addr::LOCALHOST);
    }
}
