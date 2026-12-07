use std::{
    collections::{HashMap, hash_map::Entry},
    net::SocketAddr,
    num::NonZeroUsize,
    pin::pin,
    sync::{Arc, Mutex},
};

use hardy_bpa::{
    Bytes,
    cla::{Sink, TransferOutcome},
};
use hardy_bpv7::eid::NodeId;
// The crate uses tokio directly as its network runtime. Its `Mutex` is held
// across `.await`, and is aliased beside std's.
use tokio::sync::{Mutex as TokioMutex, Notify, Semaphore, mpsc, oneshot};
use trace_err::*;
#[cfg(feature = "instrument")]
use tracing::instrument;
use tracing::{debug, info, warn};

use self::pool::SessionPool;

mod pool;

/// A pool's address can be dialled only once a dialled session has reached
/// it, as an accepted session's address is the peer's source port.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    Dialled,
    Accepted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnBusy {
    Dial,
    /// Queue on a busy session, for peers that cannot accept another
    /// connection.
    Queue,
}

/// The sending half of a session's bundle queue.
pub type SessionTx = mpsc::Sender<(Bytes, oneshot::Sender<TransferOutcome>)>;

/// The receiving half of a session's bundle queue.
pub type SessionRx = mpsc::Receiver<(Bytes, oneshot::Sender<TransferOutcome>)>;

pub struct SessionHandle {
    pub tx: SessionTx,
    pub local_addr: SocketAddr,
}

/// The adjacency a node's pools hold once
/// [`reconcile`](SessionRegistry::reconcile) has run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NodeAdjacency {
    /// No pool in the registry names the node.
    NoPool,
    /// A pool holds the node's adjacency.
    Held,
    /// Pools name the node, but every advertise failed or was refused.
    NotHeld,
}

pub struct SessionRegistry {
    pools: Mutex<HashMap<SocketAddr, Arc<SessionPool>>>,
    /// Serializes membership changes with the BPA's `add_peer` and
    /// `remove_peer`.
    ///
    /// A registration at an address whose pool is being torn down waits for
    /// the teardown, an adjacency is never withdrawn while it is still being
    /// added, and a forward over an existing session never takes the lock.
    membership: TokioMutex<()>,
    pool_closed: Notify,
    /// Concurrent forwards that find a pool busy coalesce on its lock instead
    /// of racing dials past the capacity bound.
    ///
    /// An entry is created when the first dialled session registers and never
    /// removed, so the map is bounded by the addresses this entity has
    /// dialled. A forward never dials an address without one: no dialled
    /// session has reached it, so it is an accepted pool's or has no pool at
    /// all. [`Tcpclv4::connect`] dials without consulting the map.
    dial_locks: Mutex<HashMap<SocketAddr, Arc<TokioMutex<()>>>>,
    /// A forward holds a permit from acceptance until its outcome is reported,
    /// so an exhausted semaphore withholds further verdicts: the flow control
    /// back to the BPA's per-peer egress poller.
    ///
    /// Per peer, so one unreachable peer's stalled dials cannot starve the
    /// others; an in-flight transfer's `Arc` keeps its semaphore alive after
    /// the entry is evicted.
    transfer_permits: Mutex<HashMap<SocketAddr, Arc<Semaphore>>>,
    max_idle: usize,
    max_outstanding_transfers: NonZeroUsize,
}

impl SessionRegistry {
    pub fn new(max_idle: usize, max_outstanding_transfers: NonZeroUsize) -> Self {
        Self {
            pools: Mutex::new(HashMap::new()),
            membership: TokioMutex::new(()),
            pool_closed: Notify::new(),
            dial_locks: Mutex::new(HashMap::new()),
            transfer_permits: Mutex::new(HashMap::new()),
            max_idle,
            max_outstanding_transfers,
        }
    }

    pub fn has_sessions(&self, remote_addr: SocketAddr) -> bool {
        self.pools
            .lock()
            .trace_expect("Failed to lock mutex")
            .get(&remote_addr)
            .is_some_and(|pool| {
                let inner = pool.inner.lock().trace_expect("Failed to lock mutex");
                !inner.active.is_empty() || !inner.idle.is_empty()
            })
    }

    pub async fn sessions_closed(&self, remote_addr: SocketAddr) {
        loop {
            // Enabled before the check, so a pool closing in between still
            // wakes this waiter.
            let notified = self.pool_closed.notified();
            let mut notified = pin!(notified);
            notified.as_mut().enable();
            if !self.has_sessions(remote_addr) {
                return;
            }
            notified.await;
        }
    }

    /// `None` for an address no dialled session has reached.
    ///
    /// Callers re-check the pool once they hold the lock: the previous holder's
    /// session may already be registered.
    pub fn dial_lock(&self, remote_addr: SocketAddr) -> Option<Arc<TokioMutex<()>>> {
        self.dial_locks
            .lock()
            .trace_expect("Failed to lock mutex")
            .get(&remote_addr)
            .cloned()
    }

    pub fn transfer_permits(&self, remote_addr: SocketAddr) -> Arc<Semaphore> {
        self.transfer_permits
            .lock()
            .trace_expect("Failed to lock mutex")
            .entry(remote_addr)
            .or_insert_with(|| Arc::new(Semaphore::new(self.max_outstanding_transfers.get())))
            .clone()
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self)))]
    pub fn shutdown(&self) {
        let mut pools = self.pools.lock().trace_expect("Failed to lock mutex");

        let idle: usize = pools.values().map(|pool| pool.idle_count()).sum();
        if idle > 0 {
            metrics::gauge!("tcpclv4.pool.idle").decrement(idle as f64);
        }

        pools.clear();
        self.pool_closed.notify_waiters();

        self.transfer_permits
            .lock()
            .trace_expect("Failed to lock mutex")
            .clear();
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self, sink, session)))]
    pub async fn register_session(
        &self,
        sink: Arc<dyn Sink>,
        session: SessionHandle,
        remote_addr: SocketAddr,
        origin: Origin,
        node_id: Option<NodeId>,
    ) {
        let _membership = self.membership.lock().await;

        let pool = match self
            .pools
            .lock()
            .trace_expect("Failed to lock mutex")
            .entry(remote_addr)
        {
            Entry::Occupied(e) => {
                let pool = e.get();
                pool.add(session, origin);
                pool.clone()
            }
            Entry::Vacant(e) => e
                .insert(Arc::new(SessionPool::new(
                    session,
                    origin,
                    sink,
                    remote_addr,
                    self.max_idle,
                )))
                .clone(),
        };

        if origin == Origin::Dialled {
            self.dial_locks
                .lock()
                .trace_expect("Failed to lock mutex")
                .entry(remote_addr)
                .or_default();
        }

        let Some(node) = pool.name_node(node_id) else {
            return;
        };
        let held = self.reconcile(&node).await;
        let (_, dialable, advertised) = pool.adjacency();
        if !dialable && !advertised && held == NodeAdjacency::Held {
            info!(
                "Withholding {} for {node}: another pool holds the adjacency",
                pool.remote_addr
            );
        }
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self)))]
    pub async fn unregister_session(&self, local_addr: SocketAddr, remote_addr: SocketAddr) {
        let _membership = self.membership.lock().await;

        let pool = {
            let mut pools = self.pools.lock().trace_expect("Failed to lock mutex");
            let Some(pool) = pools.get(&remote_addr).cloned() else {
                return;
            };
            if !pool.remove(&local_addr) {
                return;
            }
            pools.remove(&remote_addr);
            pool
        };
        self.pool_closed.notify_waiters();

        // The map tracks peer churn instead of growing; in-flight transfers
        // keep the semaphore alive through their own `Arc`s.
        self.transfer_permits
            .lock()
            .trace_expect("Failed to lock mutex")
            .remove(&remote_addr);

        let (node, _, advertised) = pool.adjacency();
        let Some(node) = node else {
            return;
        };
        // Reconciled before this pool is withdrawn, so an accepted pool takes
        // the node over without a gap.
        let held = self.reconcile(&node).await;
        if advertised {
            match held {
                NodeAdjacency::Held => info!(
                    "The last session at {} ended; another pool holds the adjacency for {node}",
                    pool.remote_addr
                ),
                NodeAdjacency::NotHeld => warn!(
                    "No pool took over the adjacency for {node} from {}: the node is unreachable until its next session",
                    pool.remote_addr
                ),
                NodeAdjacency::NoPool => {}
            }
        }
        // Withdrawn even if never advertised: a refused advertise may have met
        // an adjacency already at this address, and nothing else would withdraw
        // it.
        pool.withdraw(&node).await;
    }

    /// Advertises every dialable pool naming `node`, and a pool of accepted
    /// sessions only while no dialable pool's adjacency is held (see Peer
    /// identity in the design document).
    ///
    /// Returns what the node's pools are left holding. Called under the
    /// membership lock.
    #[cfg_attr(feature = "instrument", instrument(skip(self)))]
    async fn reconcile(&self, node: &NodeId) -> NodeAdjacency {
        let (dialable, accepted): (Vec<_>, Vec<_>) = self
            .pools
            .lock()
            .trace_expect("Failed to lock mutex")
            .values()
            .filter_map(|pool| {
                let inner = pool.inner.lock().trace_expect("Failed to lock mutex");
                (inner.node.as_ref() == Some(node))
                    .then(|| (pool.clone(), inner.dialable, inner.advertised))
            })
            .partition(|(_, dialable, _)| *dialable);

        // New adjacencies go in before old ones come out, so the node stays
        // routable. A failed advertise leaves `dialable_held` false, so the accepted
        // pools stay advertised.
        let mut dialable_held = false;
        for (pool, _, advertised) in &dialable {
            dialable_held |= *advertised || pool.advertise(node).await;
        }

        if dialable.is_empty() && accepted.is_empty() {
            return NodeAdjacency::NoPool;
        }
        let mut held = dialable_held;
        for (pool, _, advertised) in &accepted {
            match (dialable_held, *advertised) {
                (false, false) => {
                    if pool.advertise(node).await {
                        debug!(
                            "Advertising {} for {node}: no dialled pool holds the adjacency",
                            pool.remote_addr
                        );
                        held = true;
                    }
                }
                (false, true) => held = true,
                (true, true) => {
                    info!(
                        "Withholding {} for {node}: a dialled pool holds the adjacency",
                        pool.remote_addr
                    );
                    pool.withdraw(node).await;
                }
                (true, false) => {}
            }
        }
        if held {
            NodeAdjacency::Held
        } else {
            NodeAdjacency::NotHeld
        }
    }

    /// With [`OnBusy::Dial`], `Err(bundle)` asks the caller to dial a pool that
    /// has capacity and no free session.
    ///
    /// A busy pool of accepted sessions queues instead.
    #[cfg_attr(feature = "instrument", instrument(skip(self, bundle)))]
    pub async fn forward(
        &self,
        remote_addr: SocketAddr,
        mut bundle: Bytes,
        on_busy: OnBusy,
    ) -> Result<TransferOutcome, Bytes> {
        let pool = self
            .pools
            .lock()
            .trace_expect("Failed to lock mutex")
            .get(&remote_addr)
            .cloned();

        if let Some(pool) = pool {
            match pool.try_send(bundle, on_busy).await {
                Ok(r) => return Ok(r),
                Err(b) => {
                    bundle = b;
                }
            }
        }
        Err(bundle)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use core::{fmt::Debug, mem::take};
    use std::{
        sync::OnceLock,
        thread::{ThreadId, current},
    };

    use futures::poll;
    use hardy_bpa::{
        async_trait,
        cla::{self, Acceptance, ClaAddress, Segment},
        stream::Receiver,
    };
    use hardy_bpv7::{bundle::Id, eid::IpnNodeId};
    use tokio::{spawn, sync::TryAcquireError};
    // `Id` is the bundle ID; tracing's span ID is aliased.
    use tracing::{
        Event, Level, Metadata, Subscriber,
        callsite::rebuild_interest_cache,
        field::{Field, Visit},
        span::{Attributes, Id as SpanId, Record},
        subscriber::set_global_default,
    };

    use super::*;
    use crate::session::tests::MockSink;

    pub(super) fn addr(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    pub(super) fn node(n: u32) -> NodeId {
        NodeId::Ipn(IpnNodeId {
            allocator_id: 0,
            node_number: n,
        })
    }

    pub(super) fn tcp(port: u16) -> ClaAddress {
        ClaAddress::Tcp(addr(port))
    }

    pub(super) fn handle(port: u16) -> (SessionHandle, SessionRx) {
        let (tx, rx) = mpsc::channel(1);
        (
            SessionHandle {
                tx,
                local_addr: addr(port),
            },
            rx,
        )
    }

    pub(super) fn serve_completed(mut rx: SessionRx) {
        spawn(async move {
            while let Some((_bundle, result)) = rx.recv().await {
                _ = result.send(TransferOutcome::Completed);
            }
        });
    }

    pub(super) fn make_busy(pool: &SessionPool) {
        let mut inner = pool.inner.lock().unwrap();
        let handle = inner.idle.pop().unwrap();
        inner.active.insert(handle.local_addr, handle.tx);
    }

    fn registry() -> SessionRegistry {
        SessionRegistry::new(6, NonZeroUsize::new(16).unwrap())
    }

    // One claim per address, as `ClaRegistry::add_peer` keeps. `hold_remove`
    // parks the next `remove_peer` before it releases the claim, as over gRPC;
    // `fail_add` and `fail_remove` fail one call with `Internal`.
    #[derive(Default)]
    struct ClaimingSink {
        claims: Mutex<HashMap<ClaAddress, Vec<NodeId>>>,
        hold_remove: Mutex<Option<oneshot::Receiver<()>>>,
        fail_add: Mutex<Option<ClaAddress>>,
        fail_remove: Mutex<Option<ClaAddress>>,
        calls: Mutex<Vec<Call>>,
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Call {
        Add(ClaAddress),
        Remove(ClaAddress),
    }

    impl ClaimingSink {
        fn hold_next_remove(&self) -> oneshot::Sender<()> {
            let (release_remove, held) = oneshot::channel();
            *self.hold_remove.lock().unwrap() = Some(held);
            release_remove
        }

        fn fail_next_add(&self, cla_addr: ClaAddress) {
            *self.fail_add.lock().unwrap() = Some(cla_addr);
        }

        fn fail_next_remove(&self, cla_addr: ClaAddress) {
            *self.fail_remove.lock().unwrap() = Some(cla_addr);
        }

        fn claims(&self) -> HashMap<ClaAddress, Vec<NodeId>> {
            self.claims.lock().unwrap().clone()
        }

        fn take_calls(&self) -> Vec<Call> {
            take(&mut *self.calls.lock().unwrap())
        }
    }

    #[async_trait]
    impl Sink for ClaimingSink {
        async fn unregister(&self) {}

        async fn dispatch(
            &self,
            _peer_node: Option<&NodeId>,
            _peer_addr: Option<&ClaAddress>,
            _stream: &mut dyn Receiver<Segment>,
        ) -> cla::Result<Acceptance> {
            Ok(Acceptance::Accepted)
        }

        async fn add_peer(&self, cla_addr: ClaAddress, node_ids: &[NodeId]) -> cla::Result<bool> {
            if self
                .fail_add
                .lock()
                .unwrap()
                .take_if(|a| *a == cla_addr)
                .is_some()
            {
                return Err(cla::Error::Internal("armed to fail".into()));
            }
            Ok(match self.claims.lock().unwrap().entry(cla_addr.clone()) {
                Entry::Occupied(_) => false,
                Entry::Vacant(e) => {
                    e.insert(node_ids.to_vec());
                    self.calls.lock().unwrap().push(Call::Add(cla_addr));
                    true
                }
            })
        }

        async fn remove_peer(&self, cla_addr: &ClaAddress) -> cla::Result<bool> {
            let held = self.hold_remove.lock().unwrap().take();
            if let Some(held) = held {
                _ = held.await;
            }
            if self
                .fail_remove
                .lock()
                .unwrap()
                .take_if(|a| a == cla_addr)
                .is_some()
            {
                return Err(cla::Error::Internal("armed to fail".into()));
            }
            let claim = self.claims.lock().unwrap().remove(cla_addr);
            if claim.is_some() {
                self.calls
                    .lock()
                    .unwrap()
                    .push(Call::Remove(cla_addr.clone()));
            }
            Ok(claim.is_some())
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
    async fn only_dialled_addresses_get_a_dial_lock() {
        let registry = registry();
        let (accepted, _rx1) = handle(1);
        let (dialled, _rx2) = handle(2);

        registry
            .register_session(
                Arc::new(MockSink::new(false, None)),
                accepted,
                addr(50000),
                Origin::Accepted,
                None,
            )
            .await;
        registry
            .register_session(
                Arc::new(MockSink::new(false, None)),
                dialled,
                addr(4556),
                Origin::Dialled,
                None,
            )
            .await;
        registry.unregister_session(addr(1), addr(50000)).await;
        registry.unregister_session(addr(2), addr(4556)).await;

        assert!(registry.dial_lock(addr(50000)).is_none());
        assert!(registry.dial_lock(addr(4556)).is_some());
    }

    // `add` is the path the constructor's check does not cover.
    #[tokio::test]
    async fn accepted_sessions_never_make_a_pool_dialable() {
        let registry = registry();
        let (first, rx1) = handle(1);
        let (second, rx2) = handle(2);
        serve_completed(rx1);
        serve_completed(rx2);
        for session in [first, second] {
            registry
                .register_session(
                    Arc::new(MockSink::new(false, None)),
                    session,
                    addr(50000),
                    Origin::Accepted,
                    None,
                )
                .await;
        }
        assert!(registry.dial_lock(addr(50000)).is_none());

        let pool = registry.pools.lock().unwrap()[&addr(50000)].clone();
        make_busy(&pool);
        make_busy(&pool);
        let r = pool
            .try_send(Bytes::from_static(b"bundle"), OnBusy::Dial)
            .await;
        assert_eq!(r, Ok(TransferOutcome::Completed));
    }

    #[tokio::test]
    async fn registration_waits_for_a_teardown_in_flight_at_its_address() {
        let sink = Arc::new(ClaimingSink::default());
        let registry = registry();
        let (first, _rx1) = handle(1);
        let (second, _rx2) = handle(2);

        registry
            .register_session(
                sink.clone(),
                first,
                addr(50000),
                Origin::Accepted,
                Some(node(2)),
            )
            .await;
        assert_eq!(sink.claims(), HashMap::from([(tcp(50000), vec![node(2)])]));

        // Teardown parks inside the BPA's `remove_peer`.
        let release_remove = sink.hold_next_remove();
        let (local, remote) = (addr(1), addr(50000));
        let mut teardown = pin!(registry.unregister_session(local, remote));
        assert!(poll!(teardown.as_mut()).is_pending());

        let mut registration = pin!(registry.register_session(
            sink.clone(),
            second,
            addr(50000),
            Origin::Accepted,
            Some(node(2)),
        ));
        assert!(poll!(registration.as_mut()).is_pending());

        _ = release_remove.send(());
        teardown.await;
        registration.await;

        assert!(registry.has_sessions(addr(50000)));
        assert_eq!(sink.claims(), HashMap::from([(tcp(50000), vec![node(2)])]));

        registry.unregister_session(addr(2), addr(50000)).await;
        assert!(sink.claims().is_empty());
    }

    async fn register(
        registry: &SessionRegistry,
        sink: &Arc<ClaimingSink>,
        local: u16,
        port: u16,
        origin: Origin,
        node_id: NodeId,
    ) -> SessionRx {
        let (handle, rx) = handle(local);
        registry
            .register_session(sink.clone(), handle, addr(port), origin, Some(node_id))
            .await;
        rx
    }

    #[tokio::test]
    async fn accepted_pool_withholds_its_adjacency_while_a_dialled_pool_holds_one() {
        let sink = Arc::new(ClaimingSink::default());
        let registry = registry();
        let _d = register(&registry, &sink, 1, 4556, Origin::Dialled, node(2)).await;
        let _a = register(&registry, &sink, 2, 50000, Origin::Accepted, node(2)).await;
        let _o = register(&registry, &sink, 3, 50001, Origin::Accepted, node(3)).await;

        assert_eq!(
            sink.claims(),
            HashMap::from([(tcp(4556), vec![node(2)]), (tcp(50001), vec![node(3)])])
        );
    }

    #[tokio::test]
    async fn dialled_pool_takes_the_adjacency_from_an_accepted_pool() {
        let sink = Arc::new(ClaimingSink::default());
        let registry = registry();
        let _a = register(&registry, &sink, 2, 50000, Origin::Accepted, node(2)).await;
        assert_eq!(sink.take_calls(), vec![Call::Add(tcp(50000))]);

        let _d = register(&registry, &sink, 1, 4556, Origin::Dialled, node(2)).await;
        assert_eq!(
            sink.take_calls(),
            vec![Call::Add(tcp(4556)), Call::Remove(tcp(50000))]
        );
        assert_eq!(sink.claims(), HashMap::from([(tcp(4556), vec![node(2)])]));
    }

    #[tokio::test]
    async fn accepted_pool_takes_over_when_the_last_dialled_pool_goes() {
        let sink = Arc::new(ClaimingSink::default());
        let registry = registry();
        let _d = register(&registry, &sink, 1, 4556, Origin::Dialled, node(2)).await;
        let _a = register(&registry, &sink, 2, 50000, Origin::Accepted, node(2)).await;
        sink.take_calls();

        registry.unregister_session(addr(1), addr(4556)).await;
        assert_eq!(
            sink.take_calls(),
            vec![Call::Add(tcp(50000)), Call::Remove(tcp(4556))]
        );
        assert_eq!(sink.claims(), HashMap::from([(tcp(50000), vec![node(2)])]));
    }

    #[tokio::test]
    async fn a_failed_withdrawal_is_tried_again() {
        let sink = Arc::new(ClaimingSink::default());
        let registry = registry();
        let _a = register(&registry, &sink, 2, 50000, Origin::Accepted, node(2)).await;
        sink.take_calls();

        sink.fail_next_remove(tcp(50000));
        let _d = register(&registry, &sink, 1, 4556, Origin::Dialled, node(2)).await;
        assert_eq!(sink.take_calls(), vec![Call::Add(tcp(4556))]);

        let _e = register(&registry, &sink, 3, 4557, Origin::Dialled, node(2)).await;
        assert_eq!(
            sink.take_calls(),
            vec![Call::Add(tcp(4557)), Call::Remove(tcp(50000))]
        );
        assert_eq!(
            sink.claims(),
            HashMap::from([(tcp(4556), vec![node(2)]), (tcp(4557), vec![node(2)])])
        );
    }

    #[tokio::test]
    async fn a_failed_dialled_advertise_leaves_the_accepted_pool_advertised() {
        let sink = Arc::new(ClaimingSink::default());
        let registry = registry();
        let _a = register(&registry, &sink, 2, 50000, Origin::Accepted, node(2)).await;
        sink.take_calls();

        sink.fail_next_add(tcp(4556));
        let _d = register(&registry, &sink, 1, 4556, Origin::Dialled, node(2)).await;
        assert_eq!(sink.take_calls(), vec![]);
        assert_eq!(sink.claims(), HashMap::from([(tcp(50000), vec![node(2)])]));
    }

    #[tokio::test]
    async fn withheld_pool_still_carries_transfers() {
        let sink = Arc::new(ClaimingSink::default());
        let registry = registry();
        let _d = register(&registry, &sink, 1, 4556, Origin::Dialled, node(2)).await;
        let rx = register(&registry, &sink, 2, 50000, Origin::Accepted, node(2)).await;
        serve_completed(rx);
        assert_eq!(sink.claims(), HashMap::from([(tcp(4556), vec![node(2)])]));

        let r = registry
            .forward(addr(50000), Bytes::from_static(b"bundle"), OnBusy::Dial)
            .await;
        assert_eq!(r, Ok(TransferOutcome::Completed));
    }

    #[tokio::test]
    async fn a_dialled_pool_leaving_leaves_the_nodes_other_dialled_pool() {
        let sink = Arc::new(ClaimingSink::default());
        let registry = registry();
        let _d = register(&registry, &sink, 1, 4556, Origin::Dialled, node(2)).await;
        let _e = register(&registry, &sink, 2, 4557, Origin::Dialled, node(2)).await;
        let _a = register(&registry, &sink, 3, 50000, Origin::Accepted, node(2)).await;
        sink.take_calls();

        registry.unregister_session(addr(1), addr(4556)).await;
        assert_eq!(sink.take_calls(), vec![Call::Remove(tcp(4556))]);
        assert_eq!(sink.claims(), HashMap::from([(tcp(4557), vec![node(2)])]));
    }

    // The BPA already holds an adjacency at the address, so the advertise is
    // refused.
    #[tokio::test]
    async fn an_emptied_pool_is_withdrawn_even_if_its_advertise_was_refused() {
        let sink = Arc::new(ClaimingSink::default());
        sink.claims.lock().unwrap().insert(tcp(4556), vec![node(9)]);
        let registry = registry();
        let _d = register(&registry, &sink, 1, 4556, Origin::Dialled, node(2)).await;
        assert!(sink.take_calls().is_empty());
        assert!(!registry.pools.lock().unwrap()[&addr(4556)].adjacency().2);

        registry.unregister_session(addr(1), addr(4556)).await;
        assert_eq!(sink.take_calls(), vec![Call::Remove(tcp(4556))]);
        assert!(sink.claims().is_empty());
    }

    #[tokio::test]
    async fn a_pool_keeps_the_first_node_its_sessions_name() {
        let sink = Arc::new(ClaimingSink::default());
        let registry = registry();
        let _d = register(&registry, &sink, 1, 4556, Origin::Dialled, node(2)).await;
        let _e = register(&registry, &sink, 2, 4556, Origin::Dialled, node(3)).await;

        assert_eq!(sink.take_calls(), vec![Call::Add(tcp(4556))]);
        assert_eq!(sink.claims(), HashMap::from([(tcp(4556), vec![node(2)])]));
        let pool = registry.pools.lock().unwrap()[&addr(4556)].clone();
        assert_eq!(pool.adjacency().0, Some(node(2)));
    }

    #[tokio::test]
    async fn a_refused_takeover_is_tried_again_at_the_next_membership_change() {
        let sink = Arc::new(ClaimingSink::default());
        let registry = registry();
        let _d = register(&registry, &sink, 1, 4556, Origin::Dialled, node(2)).await;
        let _a = register(&registry, &sink, 2, 50000, Origin::Accepted, node(2)).await;
        sink.take_calls();

        sink.fail_next_add(tcp(50000));
        registry.unregister_session(addr(1), addr(4556)).await;
        assert_eq!(sink.take_calls(), vec![Call::Remove(tcp(4556))]);
        assert!(sink.claims().is_empty());

        let _b = register(&registry, &sink, 3, 50001, Origin::Accepted, node(2)).await;
        assert_eq!(
            sink.claims(),
            HashMap::from([(tcp(50000), vec![node(2)]), (tcp(50001), vec![node(2)])])
        );
    }

    #[tokio::test]
    async fn sessions_closed_waits_for_the_last_session() {
        let sink = Arc::new(ClaimingSink::default());
        let registry = registry();
        let _a = register(&registry, &sink, 1, 4556, Origin::Dialled, node(2)).await;
        let _b = register(&registry, &sink, 2, 4556, Origin::Dialled, node(2)).await;

        let remote = addr(4556);
        let mut sessions_closed = pin!(registry.sessions_closed(remote));
        assert!(poll!(sessions_closed.as_mut()).is_pending());

        registry.unregister_session(addr(1), remote).await;
        assert!(poll!(sessions_closed.as_mut()).is_pending());

        registry.unregister_session(addr(2), remote).await;
        assert!(poll!(sessions_closed.as_mut()).is_ready());

        assert!(poll!(pin!(registry.sessions_closed(remote))).is_ready());
    }

    #[tokio::test]
    async fn idle_session_is_used_and_returned() {
        let (handle, rx) = handle(1);
        serve_completed(rx);

        let pool = SessionPool::new(
            handle,
            Origin::Dialled,
            Arc::new(MockSink::new(false, None)),
            addr(4556),
            6,
        );
        let r = pool
            .try_send(Bytes::from_static(b"bundle"), OnBusy::Dial)
            .await;
        assert_eq!(r, Ok(TransferOutcome::Completed));

        let inner = pool.inner.lock().unwrap();
        assert_eq!(inner.idle.len(), 1);
        assert!(inner.active.is_empty());
    }

    // A thread-scoped subscriber misses events whose callsite another test
    // thread registered while it was being installed.
    #[derive(Default)]
    struct LogCapture(Mutex<Vec<(ThreadId, Level, String)>>);

    impl LogCapture {
        fn installed() -> &'static Arc<LogCapture> {
            static CAPTURE: OnceLock<Arc<LogCapture>> = OnceLock::new();
            CAPTURE.get_or_init(|| {
                let capture = Arc::new(LogCapture::default());
                set_global_default(capture.clone())
                    .expect("no other test installs a global subscriber");
                rebuild_interest_cache();
                capture
            })
        }

        fn take(&self) -> Vec<(Level, String)> {
            let thread = current().id();
            let mut lines = self.0.lock().unwrap();
            let (mine, others) = lines.drain(..).partition(|(t, ..)| *t == thread);
            *lines = others;
            mine.into_iter()
                .filter(|(_, level, _)| *level <= Level::INFO)
                .map(|(_, level, message)| (level, message))
                .collect()
        }
    }

    struct MessageVisitor(String);

    impl Visit for MessageVisitor {
        fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
            if field.name() == "message" {
                self.0 = format!("{value:?}");
            }
        }
    }

    impl Subscriber for LogCapture {
        fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, _span: &Attributes<'_>) -> SpanId {
            SpanId::from_u64(1)
        }

        fn record(&self, _span: &SpanId, _values: &Record<'_>) {}

        fn record_follows_from(&self, _span: &SpanId, _follows: &SpanId) {}

        fn event(&self, event: &Event<'_>) {
            let mut message = MessageVisitor(String::new());
            event.record(&mut message);
            let line = (current().id(), *event.metadata().level(), message.0);
            self.0.lock().unwrap().push(line);
        }

        fn enter(&self, _span: &SpanId) {}

        fn exit(&self, _span: &SpanId) {}
    }

    fn info(message: String) -> (Level, String) {
        (Level::INFO, message)
    }

    fn withheld_for_dialled(port: u16, node: &NodeId) -> (Level, String) {
        info(format!(
            "Withholding {} for {node}: a dialled pool holds the adjacency",
            tcp(port)
        ))
    }

    // Debug lines are not asserted.
    #[tokio::test]
    async fn adjacency_changes_are_logged() {
        let logs = LogCapture::installed();
        let sink = Arc::new(ClaimingSink::default());
        let registry = registry();
        let n = node(2);

        let _a = register(&registry, &sink, 1, 50000, Origin::Accepted, n.clone()).await;
        let _d = register(&registry, &sink, 2, 4556, Origin::Dialled, n.clone()).await;
        assert_eq!(logs.take(), vec![withheld_for_dialled(50000, &n)]);

        let _b = register(&registry, &sink, 3, 50001, Origin::Accepted, n.clone()).await;
        let other_holder = format!(
            "Withholding {} for {n}: another pool holds the adjacency",
            tcp(50001)
        );
        assert_eq!(logs.take(), vec![info(other_holder)]);

        registry.unregister_session(addr(2), addr(4556)).await;
        let handover = format!(
            "The last session at {} ended; another pool holds the adjacency for {n}",
            tcp(4556)
        );
        assert_eq!(logs.take(), vec![info(handover)]);

        let _e = register(&registry, &sink, 4, 4557, Origin::Dialled, n.clone()).await;
        let mut lines = logs.take();
        lines.sort();
        assert_eq!(
            lines,
            vec![
                withheld_for_dialled(50000, &n),
                withheld_for_dialled(50001, &n)
            ]
        );

        registry.unregister_session(addr(3), addr(50001)).await;
        assert_eq!(logs.take(), vec![]);

        sink.fail_next_add(tcp(50000));
        registry.unregister_session(addr(4), addr(4557)).await;
        let error = cla::Error::Internal("armed to fail".into());
        let add_failure = format!(
            "Failed to add the adjacency for {n} at {}: {error}",
            tcp(50000)
        );
        let outage = format!(
            "No pool took over the adjacency for {n} from {}: the node is unreachable until its next session",
            tcp(4557)
        );
        assert_eq!(
            logs.take(),
            vec![(Level::WARN, add_failure), (Level::WARN, outage)]
        );
    }

    #[tokio::test]
    async fn a_withheld_accepted_pool_is_advertised_again_when_the_dialled_pool_goes() {
        let sink = Arc::new(ClaimingSink::default());
        let registry = registry();
        let _a = register(&registry, &sink, 2, 50000, Origin::Accepted, node(2)).await;
        let _d = register(&registry, &sink, 1, 4556, Origin::Dialled, node(2)).await;
        assert_eq!(
            sink.take_calls(),
            vec![
                Call::Add(tcp(50000)),
                Call::Add(tcp(4556)),
                Call::Remove(tcp(50000))
            ]
        );

        registry.unregister_session(addr(1), addr(4556)).await;
        assert_eq!(
            sink.take_calls(),
            vec![Call::Add(tcp(50000)), Call::Remove(tcp(4556))]
        );
        assert_eq!(sink.claims(), HashMap::from([(tcp(50000), vec![node(2)])]));
    }

    #[tokio::test]
    async fn registration_at_another_address_waits_for_a_teardown_in_flight() {
        let sink = Arc::new(ClaimingSink::default());
        let registry = registry();
        let _a = register(&registry, &sink, 1, 50000, Origin::Accepted, node(2)).await;

        let release_remove = sink.hold_next_remove();
        let (local, remote) = (addr(1), addr(50000));
        let mut teardown = pin!(registry.unregister_session(local, remote));
        assert!(poll!(teardown.as_mut()).is_pending());

        let (other, _rx) = handle(2);
        let mut registration = pin!(registry.register_session(
            sink.clone(),
            other,
            addr(50001),
            Origin::Accepted,
            Some(node(3)),
        ));
        assert!(poll!(registration.as_mut()).is_pending());

        _ = release_remove.send(());
        teardown.await;
        registration.await;
        assert_eq!(sink.claims(), HashMap::from([(tcp(50001), vec![node(3)])]));
    }

    #[tokio::test]
    async fn a_session_busy_with_a_transfer_counts_until_it_unregisters() {
        let sink = Arc::new(ClaimingSink::default());
        let registry = registry();
        let mut rx = register(&registry, &sink, 1, 4556, Origin::Dialled, node(2)).await;
        let remote = addr(4556);

        let bundle = Bytes::from_static(b"bundle");
        let mut forward = pin!(registry.forward(remote, bundle, OnBusy::Queue));
        assert!(poll!(forward.as_mut()).is_pending());
        let (_bundle, outcome) = rx.recv().await.unwrap();
        {
            let pool = registry.pools.lock().unwrap()[&remote].clone();
            let inner = pool.inner.lock().unwrap();
            assert!(inner.idle.is_empty());
            assert_eq!(inner.active.keys().collect::<Vec<_>>(), vec![&addr(1)]);
        }
        assert!(registry.has_sessions(remote));

        registry.unregister_session(addr(1), remote).await;
        assert!(!registry.has_sessions(remote));
        assert!(sink.claims().is_empty());

        _ = outcome.send(TransferOutcome::Completed);
        assert_eq!(forward.await, Ok(TransferOutcome::Completed));
    }

    #[test]
    fn transfer_permits_are_bounded_per_peer() {
        let registry = SessionRegistry::new(6, NonZeroUsize::new(2).unwrap());
        let peer = registry.transfer_permits(addr(4556));
        let _held = [
            peer.clone().try_acquire_owned().unwrap(),
            peer.clone().try_acquire_owned().unwrap(),
        ];

        let again = registry.transfer_permits(addr(4556)).try_acquire_owned();
        assert!(matches!(again, Err(TryAcquireError::NoPermits)));
        let other = registry.transfer_permits(addr(4557));
        assert_eq!(other.available_permits(), 2);
    }

    #[tokio::test]
    async fn a_peers_transfer_permits_go_with_its_last_session() {
        let sink = Arc::new(ClaimingSink::default());
        let registry = registry();
        let _rx = register(&registry, &sink, 1, 4556, Origin::Dialled, node(2)).await;
        let before = registry.transfer_permits(addr(4556));
        let _in_flight = before.clone().try_acquire_owned().unwrap();

        registry.unregister_session(addr(1), addr(4556)).await;
        let after = registry.transfer_permits(addr(4556));
        assert!(!Arc::ptr_eq(&before, &after));
        assert_eq!(after.available_permits(), 16);
        assert_eq!(before.available_permits(), 15);
    }
}
