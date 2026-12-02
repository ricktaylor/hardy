//! [`Tcpclv4`]: the TCPCL entity — the CLA that registers with a BPA.

use std::{
    fmt::{self, Debug, Formatter},
    mem::take,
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
use tokio_util::sync::CancellationToken;
use trace_err::*;
#[cfg(feature = "instrument")]
use tracing::instrument;
use tracing::{debug, error, info, warn};

use crate::{
    ContactTimeout, KeepaliveInterval,
    builder::Tcpclv4Builder,
    connection::{
        ConnectionRegistry, OnBusy, connect::Connector, context::ConnectionContext,
        listen::Listener,
    },
    error, session,
    tls::Tls,
};

/// Registration-time state from BPA.
struct Inner {
    sink: Arc<dyn Sink>,
    node_ids: Arc<[NodeId]>,
    // The configured transfer MRU, clamped to the BPA's bundle size cap, so the
    // advertised value never exceeds what the BPA accepts.
    transfer_mru: NonZeroU64,
    // Clamped to `transfer_mru`: a segment larger than any completable
    // transfer could only be answered with XFER_REFUSE.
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
    // The listeners' bound addresses, kept for `Debug`: the sockets
    // themselves move to their tasks when the entity starts.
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
        tls: Option<Arc<Tls>>,
    ) -> Self {
        // A listener that cannot report its address is left out of the
        // `Debug` list rather than failing construction.
        let listen_addresses = listeners
            .iter()
            .filter_map(|listener| listener.local_addr().ok())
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

    /// Unregisters this CLA from the BPA.
    pub async fn unregister(&self) {
        if let Some(inner) = self.inner.get() {
            inner.sink.unregister().await;
        }
    }

    /// Initiates a TCP connection to a remote peer (RFC 9174 Section 3).
    ///
    /// Retries up to 5 times on timeout before returning an error.
    pub async fn connect(&self, remote_addr: &SocketAddr) -> cla::Result<()> {
        let context = self.connection_context().ok_or_else(|| {
            error!("connect called before on_register!");
            cla::Error::Disconnected
        })?;

        for _ in 0..5 {
            let connector = Connector {
                tasks: self.tasks.clone(),
                context: context.clone(),
            };
            match connector.connect(remote_addr).await {
                Ok(()) => return Ok(()),
                Err(session::Error::PeerTimeout) => {}
                Err(e) => {
                    return Err(cla::Error::Internal(error::Error::from(e).into()));
                }
            }
        }
        Err(cla::Error::Internal(
            error::Error::from(session::Error::PeerTimeout).into(),
        ))
    }

    /// Creates a ConnectionContext for use in connect/forward operations.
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
                context,
            };
            self.tasks
                .spawn(acceptor.listen(self.tasks.clone(), listener));
        }
    }
}

// `Debug` shows only whether TLS is required, because the material holds key
// bytes.
impl Debug for Tcpclv4 {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("Tcpclv4")
            .field("listen_addresses", &self.listen_addresses)
            .field("segment_mru", &self.segment_mru)
            .field("transfer_mru", &self.transfer_mru)
            .field("max_idle_connections", &self.max_idle_connections)
            .field("max_outstanding_transfers", &self.max_outstanding_transfers)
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
        // `max_bundle_size` already folds in the MRU declared by `cla_init`.
        // The min guards against a registrar that ignored the declaration.
        let transfer_mru =
            max_bundle_size.map_or(self.transfer_mru, |cap| self.transfer_mru.min(cap));
        if transfer_mru < self.transfer_mru {
            info!(
                "Transfer MRU clamped from {} to the BPA's max bundle size {transfer_mru}",
                self.transfer_mru
            );
        }

        let segment_mru = self.segment_mru.min(transfer_mru);

        // Registration takes the `Once` that holds the sink and the bound
        // listener sockets, and succeeds exactly once.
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
            warn!("Registration refused: {}", error::Error::AlreadyRegistered);
            return;
        }

        self.start_listeners();
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self)))]
    async fn on_unregister(&self) {
        // Sessions are cancelled before the registry drops their channels. They
        // complete at once rather than at their next read.
        self.session_cancel_token.cancel();
        self.registry.shutdown();
        self.tasks.shutdown().await;
    }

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

        // The bundle is buffered whole because a spawned task retries it across
        // pooled connections (bpa/docs/streaming_pipeline_design.md).
        let bundle = buffer_stream(stream, total_len).await?;

        debug!("Forwarding bundle to TCPCLv4 peer at {remote_addr}");

        // An exhausted permit semaphore keeps `forward` pending; that is the
        // flow control back to the BPA (docs/design.md, Deferred forward
        // outcomes).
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

// Peers can close at any time. A transfer is retried this many times before a
// last try on a busy session.
const DIAL_ATTEMPTS: usize = 5;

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

        // The pool is re-checked under the dial lock because the previous
        // holder's session may already be registered.
        let dial_lock = context.registry.dial_lock(remote_addr);
        let _dialing = dial_lock.lock().await;
        bundle = match context
            .registry
            .forward(&remote_addr, bundle, OnBusy::Dial)
            .await
        {
            Ok(r) => return r,
            Err(bundle) => bundle,
        };

        let connector = Connector {
            tasks: tasks.clone(),
            context: context.clone(),
        };
        match connector.connect(&remote_addr).await {
            Ok(()) => {}
            Err(session::Error::PeerTimeout) if !context.registry.has_sessions(&remote_addr) => {}
            Err(e) => {
                // A peer with asymmetric reachability (RFC 9174 Section 3.3)
                // can hold a session open without accepting another. A failed
                // dial queues on a busy session rather than leaving the forward
                // pending.
                debug!("Dial to {remote_addr} failed: {e:?}; falling back to a busy session");
                return context
                    .registry
                    .forward(&remote_addr, bundle, OnBusy::Queue)
                    .await
                    .unwrap_or(TransferOutcome::Failed);
            }
        }
    }

    context
        .registry
        .forward(&remote_addr, bundle, OnBusy::Queue)
        .await
        .unwrap_or(TransferOutcome::Failed)
}

#[cfg(test)]
mod tests {
    use super::*;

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

    // An entity may support zero or more passive listening elements, each bound
    // during build() (RFC 9174 Section 2.1).
    #[test]
    fn listen_adds_bound_passive_listening_elements() {
        let cla = Tcpclv4::builder()
            .build()
            .expect("a dial-only plaintext build cannot fail");
        assert!(cla.listeners.lock().unwrap().is_empty());
        assert!(cla.tls.is_none());

        let cla = Tcpclv4::builder()
            .listen("[::1]:0".parse().unwrap())
            .listen("[::1]:0".parse().unwrap())
            .build()
            .unwrap();
        let listeners = cla.listeners.lock().unwrap();
        assert_eq!(listeners.len(), 2);
        for listener in listeners.iter() {
            assert_ne!(listener.local_addr().unwrap().port(), 0);
        }
    }

    #[test]
    fn bind_failures_surface_at_build() {
        let occupied = TcpListener::bind("[::1]:0").unwrap();
        let address = occupied.local_addr().unwrap();
        let Err(err) = Tcpclv4::builder().listen(address).build() else {
            panic!("binding an occupied port must fail");
        };
        assert!(matches!(err, error::Error::BindListener { .. }));
    }

    // A listener under required TLS has nothing to serve without an identity.
    #[test]
    fn required_tls_listeners_need_an_identity() {
        let Err(err) = Tcpclv4::builder()
            .listen("[::1]:0".parse().unwrap())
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
        assert!(matches!(err, error::Error::RequiredTlsWithoutIdentity));
    }

    #[test]
    fn no_keepalive_disables_keepalives() {
        let cla = Tcpclv4::builder().no_keepalive().build().unwrap();
        assert!(cla.keepalive_interval.is_disabled());
    }

    // The negotiated keepalive is the minimum of the two proposals, and
    // disabled from either side wins (RFC 9174 Section 4.7).
    #[test]
    fn keepalive_negotiation_is_a_minimum_where_disabled_wins() {
        assert_eq!(KeepaliveInterval::new(30).negotiate(60).get(), 30);
        assert_eq!(KeepaliveInterval::new(60).negotiate(30).get(), 30);
        assert_eq!(KeepaliveInterval::new(45).negotiate(45).get(), 45);
        assert!(KeepaliveInterval::DISABLED.negotiate(60).is_disabled());
        assert!(KeepaliveInterval::new(60).negotiate(0).is_disabled());
    }

    // The insecure stage needs no files, which makes the Required policy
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
}
