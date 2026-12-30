use std::{
    collections::{HashMap, hash_map::Entry},
    net::SocketAddr,
    num::NonZeroUsize,
    pin::pin,
    slice::from_ref,
    sync::{Arc, Mutex},
};

use hardy_bpa::{
    Bytes,
    cla::{ClaAddress, Sink, TransferOutcome},
};
use hardy_bpv7::eid::NodeId;
use rand::seq::IteratorRandom as _;
// The crate uses tokio directly as its network runtime. Its `Mutex` is held
// across `.await`, and is aliased beside std's.
use tokio::{
    sync::{Mutex as TokioMutex, Notify, Semaphore, mpsc, oneshot},
    task::yield_now,
};
use trace_err::*;
#[cfg(feature = "instrument")]
use tracing::instrument;
use tracing::{debug, info, warn};

use crate::tls::node_id::Authentication;

pub mod connect;
pub mod context;
pub mod listen;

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

/// The sender of a session's transfers, and the only way a bundle reaches the
/// session, so no transfer longer than the session's Transfer MTU is sent.
#[derive(Clone)]
pub struct ConnectionTx {
    tx: mpsc::Sender<(Bytes, oneshot::Sender<TransferOutcome>)>,
    /// The session's Transfer MTU (RFC 9174 Section 4.7): the Transfer MRU the
    /// peer announced in its SESS_INIT (Section 4.6).
    transfer_mtu: u64,
}

/// The reason [`ConnectionTx::send`] returned no transfer outcome.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum SendError {
    /// The bundle is longer than the session's Transfer MTU, so it was not
    /// offered to the session (RFC 9174 Section 4.6).
    #[error("the bundle is longer than the session's Transfer MTU")]
    TooLarge,
    /// The session has ended.
    #[error("the session has ended")]
    Closed,
}

impl ConnectionTx {
    pub fn new(
        tx: mpsc::Sender<(Bytes, oneshot::Sender<TransferOutcome>)>,
        transfer_mtu: u64,
    ) -> Self {
        Self { tx, transfer_mtu }
    }

    pub fn transfer_mtu(&self) -> u64 {
        self.transfer_mtu
    }

    /// Refuses a bundle longer than the session's Transfer MTU without
    /// offering it to the session.
    pub async fn send(&self, bundle: Bytes) -> Result<TransferOutcome, SendError> {
        if bundle.len() as u64 > self.transfer_mtu {
            return Err(SendError::TooLarge);
        }
        let (tx, rx) = oneshot::channel();
        self.tx
            .send((bundle, tx))
            .await
            .map_err(|_| SendError::Closed)?;
        rx.await.map_err(|_| SendError::Closed)
    }
}

pub struct Connection {
    pub tx: ConnectionTx,
    pub local_addr: SocketAddr,
}

struct ConnectionPoolInner {
    active: HashMap<SocketAddr, ConnectionTx>,
    idle: Vec<Connection>,
    /// True once a dialled session has joined the pool.
    dialable: bool,
    /// The first node ID a session in the pool announced.
    ///
    /// A later session naming another node joins the pool without an adjacency
    /// of its own.
    node: Option<NodeId>,
    /// The node ID authentication outcome of the session that named `node`
    /// (RFC 9174 Section 4.4.4.3), `None` if the policy checked nothing.
    authentication: Option<Authentication>,
    /// Changed only under the registry's membership lock.
    advertised: bool,
}

struct ConnectionPool {
    inner: Mutex<ConnectionPoolInner>,
    sink: Arc<dyn Sink>,
    max_idle: usize,
    remote_addr: ClaAddress,
}

impl ConnectionPool {
    fn new(
        conn: Connection,
        origin: Origin,
        sink: Arc<dyn Sink>,
        remote_addr: SocketAddr,
        max_idle: usize,
    ) -> Self {
        metrics::gauge!("tcpclv4.pool.idle").increment(1.0);
        Self {
            inner: Mutex::new(ConnectionPoolInner {
                active: HashMap::new(),
                idle: vec![conn],
                dialable: origin == Origin::Dialled,
                node: None,
                authentication: None,
                advertised: false,
            }),
            sink,
            max_idle,
            remote_addr: ClaAddress::Tcp(remote_addr),
        }
    }

    /// The smallest Transfer MTU of the pool's sessions, so a bundle no longer
    /// than it fits whichever session carries it.
    ///
    /// `None` while the pool holds no session.
    fn transfer_mtu(&self) -> Option<u64> {
        let inner = self.inner.lock().trace_expect("Failed to lock mutex");
        inner
            .idle
            .iter()
            .map(|conn| &conn.tx)
            .chain(inner.active.values())
            .map(ConnectionTx::transfer_mtu)
            .min()
    }

    fn idle_count(&self) -> usize {
        self.inner
            .lock()
            .trace_expect("Failed to lock mutex")
            .idle
            .len()
    }

    fn add(&self, conn: Connection, origin: Origin) {
        let mut inner = self.inner.lock().trace_expect("Failed to lock mutex");
        inner.idle.push(conn);
        inner.dialable |= origin == Origin::Dialled;
        metrics::gauge!("tcpclv4.pool.idle").increment(1.0);
    }

    fn name_node(
        &self,
        node_id: Option<NodeId>,
        authentication: Option<Authentication>,
    ) -> Option<NodeId> {
        let mut inner = self.inner.lock().trace_expect("Failed to lock mutex");
        match (&inner.node, node_id) {
            (None, node_id) => {
                inner.authentication = node_id.as_ref().and(authentication);
                inner.node = node_id;
            }
            (Some(node), Some(node_id)) if *node != node_id => {
                warn!(
                    "A session at {} names {node_id}, but its pool's adjacency names {node}",
                    self.remote_addr
                );
            }
            _ => {}
        }
        inner.node.clone()
    }

    /// The pool's node, whether it can be dialled, and whether the BPA holds
    /// its adjacency.
    fn adjacency(&self) -> (Option<NodeId>, bool, bool) {
        let inner = self.inner.lock().trace_expect("Failed to lock mutex");
        (inner.node.clone(), inner.dialable, inner.advertised)
    }

    /// Returns `true` if the BPA added the adjacency.
    ///
    /// A refusal or an error leaves the pool not advertised. Called under the
    /// registry's membership lock.
    #[cfg_attr(feature = "instrument", instrument(skip(self), fields(addr = %self.remote_addr)))]
    async fn advertise(&self, node: &NodeId) -> bool {
        let held = match self
            .sink
            .add_peer(self.remote_addr.clone(), from_ref(node))
            .await
        {
            Ok(true) => {
                let authentication = self
                    .inner
                    .lock()
                    .trace_expect("Failed to lock mutex")
                    .authentication;
                debug!(
                    peer.node = %node,
                    peer.addr = %self.remote_addr,
                    peer.authentication = authentication.map(display),
                    "adjacency added"
                );
                true
            }
            Ok(false) => {
                warn!(
                    "The BPA refused the adjacency for {node} at {}",
                    self.remote_addr
                );
                false
            }
            Err(e) => {
                warn!(
                    "Failed to add the adjacency for {node} at {}: {e}",
                    self.remote_addr
                );
                false
            }
        };
        self.inner
            .lock()
            .trace_expect("Failed to lock mutex")
            .advertised = held;
        held
    }

    /// The pool counts as advertised until the BPA has answered.
    ///
    /// A withdrawal that fails for a pool still in the registry is tried again
    /// at the node's next membership change; a departing pool gets no second
    /// attempt, as with both production sinks its withdrawal fails only once
    /// the CLA's registration is gone. Called under the membership lock.
    #[cfg_attr(feature = "instrument", instrument(skip(self), fields(addr = %self.remote_addr)))]
    async fn withdraw(&self, node: &NodeId) {
        let withdrawn = match self.sink.remove_peer(&self.remote_addr).await {
            Ok(true) => true,
            Ok(false) => {
                debug!(
                    "The BPA held no adjacency for {node} at {} to withdraw",
                    self.remote_addr
                );
                true
            }
            Err(e) => {
                warn!(
                    "Failed to withdraw the adjacency for {node} at {}: {e}",
                    self.remote_addr
                );
                false
            }
        };
        self.inner
            .lock()
            .trace_expect("Failed to lock mutex")
            .advertised = !withdrawn;
    }

    /// Returns `true` if the pool is now empty.
    fn remove(&self, local_addr: &SocketAddr) -> bool {
        let mut inner = self.inner.lock().trace_expect("Failed to lock mutex");
        inner.active.remove(local_addr);
        let before = inner.idle.len();
        inner.idle.retain(|c| &c.local_addr != local_addr);
        let count = before - inner.idle.len();
        if count > 0 {
            metrics::gauge!("tcpclv4.pool.idle").decrement(count as f64);
        }
        inner.active.is_empty() && inner.idle.is_empty()
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self, bundle)))]
    async fn try_send(&self, bundle: Bytes, on_busy: OnBusy) -> Result<TransferOutcome, Bytes> {
        // The pool can change at every await, so the search repeats; the cap
        // stops a peer whose sessions accept and then fail from wedging the
        // forward.
        const MAX_RETRIES: usize = 3;
        let mut retries = 0;
        loop {
            if let Some(r) = self.send_on_idle(&bundle).await {
                return Ok(r);
            }

            // Concurrent forwards may overshoot the bound; the idle-return
            // check sheds the excess.
            if on_busy == OnBusy::Dial && {
                let inner = self.inner.lock().trace_expect("Failed to lock mutex");
                inner.dialable
                    && (self.max_idle == 0 || inner.active.len() + inner.idle.len() < self.max_idle)
            } {
                return Err(bundle);
            }

            if let Some(r) = self.send_on_active(&bundle).await {
                return Ok(r);
            }

            // Yield so the tasks that manage the pool get a chance to run.
            retries += 1;
            if retries >= MAX_RETRIES {
                return Err(bundle);
            }
            yield_now().await;
        }
    }

    /// Offers `bundle` to idle sessions until one returns a transfer outcome,
    /// dropping each that has ended.
    async fn send_on_idle(&self, bundle: &Bytes) -> Option<TransferOutcome> {
        while let Some(conn) = {
            let mut inner = self.inner.lock().trace_expect("Failed to lock mutex");
            let conn = inner.idle.pop();
            if let Some(conn) = &conn {
                inner.active.insert(conn.local_addr, conn.tx.clone());
                metrics::gauge!("tcpclv4.pool.idle").decrement(1.0);
                metrics::counter!("tcpclv4.pool.reused").increment(1);
            }
            conn
        } {
            let r = match conn.tx.send(bundle.clone()).await {
                Ok(r) => r,
                // The session can carry other bundles.
                Err(SendError::TooLarge) => self.too_large(bundle, &conn.tx),
                Err(SendError::Closed) => {
                    debug!("Connection failed to transfer bundle");
                    self.inner
                        .lock()
                        .trace_expect("Failed to lock mutex")
                        .active
                        .remove(&conn.local_addr);
                    continue;
                }
            };
            let mut inner = self.inner.lock().trace_expect("Failed to lock mutex");
            inner.active.remove(&conn.local_addr);
            if inner.idle.len() + inner.active.len() < self.max_idle {
                inner.idle.push(conn);
                metrics::gauge!("tcpclv4.pool.idle").increment(1.0);
            }
            return Some(r);
        }
        None
    }

    /// Offers `bundle` to busy sessions, chosen at random, until one returns a
    /// transfer outcome, dropping each that has ended.
    async fn send_on_active(&self, bundle: &Bytes) -> Option<TransferOutcome> {
        while let Some((local_addr, conn_tx)) = {
            self.inner
                .lock()
                .trace_expect("Failed to lock mutex")
                .active
                .iter()
                .choose(&mut rand::rng())
                .map(|(l, c)| (*l, c.clone()))
        } {
            match conn_tx.send(bundle.clone()).await {
                Ok(r) => return Some(r),
                Err(SendError::TooLarge) => return Some(self.too_large(bundle, &conn_tx)),
                Err(SendError::Closed) => {
                    debug!("Connection failed to transfer bundle");
                    self.inner
                        .lock()
                        .trace_expect("Failed to lock mutex")
                        .active
                        .remove(&local_addr);
                }
            }
        }
        None
    }

    /// The outcome of a transfer [`ConnectionTx::send`] refused as too large.
    ///
    /// `Failed` without offering the bundle to another session, as the pool's
    /// sessions all reach one peer.
    fn too_large(&self, bundle: &Bytes, conn_tx: &ConnectionTx) -> TransferOutcome {
        debug!(
            "Bundle of {} bytes exceeds the Transfer MTU of {} bytes of a session at {}",
            bundle.len(),
            conn_tx.transfer_mtu(),
            self.remote_addr
        );
        TransferOutcome::Failed
    }
}

/// The adjacency a node's pools hold once
/// [`reconcile`](ConnectionRegistry::reconcile) has run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NodeAdjacency {
    /// No pool in the registry names the node.
    NoPool,
    /// A pool holds the node's adjacency.
    Held,
    /// Pools name the node, but every advertise failed or was refused.
    NotHeld,
}

pub struct ConnectionRegistry {
    pools: Mutex<HashMap<SocketAddr, Arc<ConnectionPool>>>,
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

impl ConnectionRegistry {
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

    pub fn has_sessions(&self, remote_addr: &SocketAddr) -> bool {
        self.pools
            .lock()
            .trace_expect("Failed to lock mutex")
            .get(remote_addr)
            .is_some_and(|pool| {
                let inner = pool.inner.lock().trace_expect("Failed to lock mutex");
                !inner.active.is_empty() || !inner.idle.is_empty()
            })
    }

    pub async fn sessions_closed(&self, remote_addr: &SocketAddr) {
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

    /// `None` while no session is registered at the address.
    ///
    /// Only for a refusal before a bundle is accepted: [`ConnectionTx::send`]
    /// refuses a bundle longer than its own session's Transfer MTU whatever this
    /// returned.
    pub fn transfer_mtu(&self, remote_addr: &SocketAddr) -> Option<u64> {
        self.pools
            .lock()
            .trace_expect("Failed to lock mutex")
            .get(remote_addr)
            .and_then(|pool| pool.transfer_mtu())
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

    #[cfg_attr(feature = "instrument", instrument(skip(self, sink, conn)))]
    pub async fn register_session(
        &self,
        sink: Arc<dyn Sink>,
        conn: Connection,
        remote_addr: SocketAddr,
        origin: Origin,
        node_id: Option<NodeId>,
        authentication: Option<Authentication>,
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
                pool.add(conn, origin);
                pool.clone()
            }
            Entry::Vacant(e) => e
                .insert(Arc::new(ConnectionPool::new(
                    conn,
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

        let Some(node) = pool.name_node(node_id, authentication) else {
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
    pub async fn unregister_session(&self, local_addr: &SocketAddr, remote_addr: &SocketAddr) {
        let _membership = self.membership.lock().await;

        let pool = {
            let mut pools = self.pools.lock().trace_expect("Failed to lock mutex");
            let Some(pool) = pools.get(remote_addr).cloned() else {
                return;
            };
            if !pool.remove(local_addr) {
                return;
            }
            pools.remove(remote_addr);
            pool
        };
        self.pool_closed.notify_waiters();

        // The map tracks peer churn instead of growing; in-flight transfers
        // keep the semaphore alive through their own `Arc`s.
        self.transfer_permits
            .lock()
            .trace_expect("Failed to lock mutex")
            .remove(remote_addr);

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
        remote_addr: &SocketAddr,
        mut bundle: Bytes,
        on_busy: OnBusy,
    ) -> Result<TransferOutcome, Bytes> {
        let pool = self
            .pools
            .lock()
            .trace_expect("Failed to lock mutex")
            .get(remote_addr)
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
mod tests {
    use core::{fmt::Debug, mem::take};
    use std::{
        sync::OnceLock,
        thread::{ThreadId, current},
    };

    use futures::poll;
    use hardy_bpa::{
        async_trait,
        cla::{self, Acceptance, Segment},
        stream::Receiver,
    };
    use hardy_bpv7::{bundle::Id, eid::IpnNodeId};
    use tokio::spawn;
    use tokio::{
        sync::{TryAcquireError, mpsc::error::TryRecvError},
        time::{Duration, timeout},
    };
    // `Id` is the bundle ID; tracing's span ID is aliased.
    use tracing::{
        Event, Level, Metadata, Subscriber,
        callsite::rebuild_interest_cache,
        field::{Field, Visit},
        span::{Attributes, Id as SpanId, Record},
        subscriber::set_global_default,
    };

    use super::*;

    type ConnectionRx = mpsc::Receiver<(Bytes, oneshot::Sender<TransferOutcome>)>;

    struct MockSink;

    #[async_trait]
    impl Sink for MockSink {
        async fn unregister(&self) {}

        async fn dispatch(
            &self,
            _peer_node: Option<&NodeId>,
            _peer_addr: Option<&ClaAddress>,
            _stream: &mut dyn Receiver<Segment>,
        ) -> cla::Result<Acceptance> {
            Ok(Acceptance::Accepted)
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

    fn addr(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    fn node(n: u32) -> NodeId {
        NodeId::Ipn(IpnNodeId {
            allocator_id: 0,
            node_number: n,
        })
    }

    fn tcp(port: u16) -> ClaAddress {
        ClaAddress::Tcp(addr(port))
    }

    fn registry() -> ConnectionRegistry {
        ConnectionRegistry::new(6, NonZeroUsize::new(16).unwrap())
    }

    fn conn(port: u16) -> (Connection, ConnectionRx) {
        conn_with_mtu(port, u64::MAX)
    }

    fn conn_with_mtu(port: u16, transfer_mtu: u64) -> (Connection, ConnectionRx) {
        let (tx, rx) = mpsc::channel(1);
        (
            Connection {
                tx: ConnectionTx::new(tx, transfer_mtu),
                local_addr: addr(port),
            },
            rx,
        )
    }

    fn serve_completed(mut rx: ConnectionRx) {
        spawn(async move {
            while let Some((_bundle, result)) = rx.recv().await {
                _ = result.send(TransferOutcome::Completed);
            }
        });
    }

    fn make_busy(pool: &ConnectionPool) {
        let mut inner = pool.inner.lock().unwrap();
        let conn = inner.idle.pop().unwrap();
        inner.active.insert(conn.local_addr, conn.tx);
    }

    #[tokio::test]
    async fn dials_when_under_capacity_and_all_sessions_busy() {
        let (conn, _rx) = conn(1);
        let pool = ConnectionPool::new(conn, Origin::Dialled, Arc::new(MockSink), addr(4556), 6);
        make_busy(&pool);

        // The timeout only bounds a regression.
        let r = timeout(
            Duration::from_secs(5),
            pool.try_send(Bytes::from_static(b"bundle"), OnBusy::Dial),
        )
        .await
        .expect("try_send queued on a busy session instead of signalling a dial");
        assert_eq!(r, Err(Bytes::from_static(b"bundle")));
    }

    // An inclusive comparison would keep signalling dials past the bound.
    #[tokio::test]
    async fn queues_on_busy_session_at_capacity() {
        let (conn1, rx1) = conn(1);
        let (conn2, rx2) = conn(2);
        serve_completed(rx1);
        serve_completed(rx2);

        let pool = ConnectionPool::new(conn1, Origin::Dialled, Arc::new(MockSink), addr(4556), 2);
        make_busy(&pool);
        pool.inner
            .lock()
            .unwrap()
            .active
            .insert(conn2.local_addr, conn2.tx);

        let r = pool
            .try_send(Bytes::from_static(b"bundle"), OnBusy::Dial)
            .await;
        assert_eq!(r, Ok(TransferOutcome::Completed));
    }

    #[tokio::test]
    async fn queues_on_busy_session_over_capacity() {
        let (conn1, rx1) = conn(1);
        let (conn2, rx2) = conn(2);
        serve_completed(rx1);
        serve_completed(rx2);

        // Two busy connections against a max_idle of 1: over capacity.
        let pool = ConnectionPool::new(conn1, Origin::Dialled, Arc::new(MockSink), addr(4556), 1);
        make_busy(&pool);
        pool.inner
            .lock()
            .unwrap()
            .active
            .insert(conn2.local_addr, conn2.tx);

        let r = pool
            .try_send(Bytes::from_static(b"bundle"), OnBusy::Dial)
            .await;
        assert_eq!(r, Ok(TransferOutcome::Completed));
    }

    #[tokio::test]
    async fn excess_connection_is_shed_on_return() {
        let (conn1, rx1) = conn(1);
        let (conn2, _rx2) = conn(2);
        serve_completed(rx1);

        let pool = ConnectionPool::new(conn1, Origin::Dialled, Arc::new(MockSink), addr(4556), 1);
        pool.inner
            .lock()
            .unwrap()
            .active
            .insert(conn2.local_addr, conn2.tx);

        let r = pool
            .try_send(Bytes::from_static(b"bundle"), OnBusy::Dial)
            .await;
        assert_eq!(r, Ok(TransferOutcome::Completed));

        let inner = pool.inner.lock().unwrap();
        assert!(
            inner.idle.is_empty(),
            "the excess connection must be shed, not returned to idle"
        );
        assert_eq!(inner.active.len(), 1);
    }

    #[tokio::test]
    async fn try_send_gives_up_after_bounded_retries() {
        let (conn, _rx) = conn(1);
        let pool = ConnectionPool::new(conn, Origin::Dialled, Arc::new(MockSink), addr(4556), 6);
        pool.inner.lock().unwrap().idle.clear();

        // The timeout only bounds a regression.
        let r = timeout(
            Duration::from_secs(5),
            pool.try_send(Bytes::from_static(b"bundle"), OnBusy::Queue),
        )
        .await
        .expect("try_send must give up after bounded retries");
        assert_eq!(r, Err(Bytes::from_static(b"bundle")));
    }

    #[tokio::test]
    async fn no_dial_forward_queues_on_busy_session() {
        let (conn, rx) = conn(1);
        serve_completed(rx);

        let pool = ConnectionPool::new(conn, Origin::Dialled, Arc::new(MockSink), addr(4556), 6);
        make_busy(&pool);

        let r = pool
            .try_send(Bytes::from_static(b"bundle"), OnBusy::Queue)
            .await;
        assert_eq!(r, Ok(TransferOutcome::Completed));
    }

    #[tokio::test]
    async fn busy_pool_of_accepted_sessions_queues_instead_of_dialling() {
        let (conn, rx) = conn(1);
        serve_completed(rx);

        let pool = ConnectionPool::new(conn, Origin::Accepted, Arc::new(MockSink), addr(50000), 6);
        make_busy(&pool);

        let r = pool
            .try_send(Bytes::from_static(b"bundle"), OnBusy::Dial)
            .await;
        assert_eq!(r, Ok(TransferOutcome::Completed));
    }

    #[tokio::test]
    async fn dialled_session_makes_its_pool_dialable() {
        let (conn1, _rx1) = conn(1);
        let (conn2, _rx2) = conn(2);
        let pool = ConnectionPool::new(conn1, Origin::Accepted, Arc::new(MockSink), addr(4556), 6);
        pool.add(conn2, Origin::Dialled);
        make_busy(&pool);
        make_busy(&pool);

        // The timeout only bounds a regression.
        let r = timeout(
            Duration::from_secs(5),
            pool.try_send(Bytes::from_static(b"bundle"), OnBusy::Dial),
        )
        .await
        .expect("try_send queued on a busy session instead of signalling a dial");
        assert_eq!(r, Err(Bytes::from_static(b"bundle")));
    }

    // The outcome belongs to the node ID it authenticated, so a later
    // session leaves it alone.
    #[tokio::test]
    async fn a_pool_keeps_the_authentication_of_the_session_naming_its_node() {
        let registry = registry();
        for (local, authentication) in [
            (1, Some(Authentication::Success)),
            (2, Some(Authentication::Absent)),
        ] {
            let (conn, _rx) = conn(local);
            registry
                .register_session(
                    Arc::new(MockSink),
                    conn,
                    addr(4556),
                    Origin::Dialled,
                    Some(node(2)),
                    authentication,
                )
                .await;
        }
        let (unnamed, _rx) = conn(3);
        registry
            .register_session(
                Arc::new(MockSink),
                unnamed,
                addr(50000),
                Origin::Accepted,
                None,
                Some(Authentication::Absent),
            )
            .await;

        let authentication = |remote| {
            registry.pools.lock().unwrap()[&remote]
                .inner
                .lock()
                .unwrap()
                .authentication
        };
        assert_eq!(authentication(addr(4556)), Some(Authentication::Success));
        assert_eq!(authentication(addr(50000)), None);
    }

    #[tokio::test]
    async fn only_dialled_addresses_get_a_dial_lock() {
        let registry = registry();
        let (accepted, _rx1) = conn(1);
        let (dialled, _rx2) = conn(2);

        registry
            .register_session(
                Arc::new(MockSink),
                accepted,
                addr(50000),
                Origin::Accepted,
                None,
                None,
            )
            .await;
        registry
            .register_session(
                Arc::new(MockSink),
                dialled,
                addr(4556),
                Origin::Dialled,
                None,
                None,
            )
            .await;
        registry.unregister_session(&addr(1), &addr(50000)).await;
        registry.unregister_session(&addr(2), &addr(4556)).await;

        assert!(registry.dial_lock(addr(50000)).is_none());
        assert!(registry.dial_lock(addr(4556)).is_some());
    }

    // RFC 9174 Section 4.6: each session's peer announces its own Transfer MRU.
    #[tokio::test]
    async fn pool_transfer_mtu_is_the_smallest_of_its_sessions() {
        let registry = registry();
        assert_eq!(registry.transfer_mtu(&addr(4556)), None);

        for (port, transfer_mtu) in [(1, 100), (2, 50), (3, 80)] {
            let (conn, _rx) = conn_with_mtu(port, transfer_mtu);
            registry
                .register_session(
                    Arc::new(MockSink),
                    conn,
                    addr(4556),
                    Origin::Dialled,
                    None,
                    None,
                )
                .await;
        }
        assert_eq!(registry.transfer_mtu(&addr(4556)), Some(50));

        // A busy session counts as much as an idle one.
        make_busy(&registry.pools.lock().unwrap()[&addr(4556)]);
        assert_eq!(registry.transfer_mtu(&addr(4556)), Some(50));

        registry.unregister_session(&addr(2), &addr(4556)).await;
        assert_eq!(registry.transfer_mtu(&addr(4556)), Some(80));
    }

    // RFC 9174 Section 4.6.
    #[tokio::test]
    async fn connection_tx_refuses_a_bundle_over_its_transfer_mtu() {
        let (conn, mut rx) = conn_with_mtu(1, 8);

        // A generous regression bound: a bundle offered to the session would
        // wait for an outcome no one sends.
        let r = timeout(
            Duration::from_secs(10),
            conn.tx.send(Bytes::from_static(b"123456789")),
        )
        .await
        .expect("the bundle was offered to the session");

        assert_eq!(r, Err(SendError::TooLarge));
        assert_eq!(rx.try_recv().err(), Some(TryRecvError::Empty));
    }

    #[tokio::test]
    async fn connection_tx_reports_a_session_that_ended() {
        let (conn, rx) = conn(1);
        drop(rx);

        let r = conn.tx.send(Bytes::from_static(b"bundle")).await;

        assert_eq!(r, Err(SendError::Closed));
    }

    // RFC 9174 Section 4.6: the session stays in the pool for the bundles it
    // can carry, the next of exactly its Transfer MTU.
    #[tokio::test]
    async fn forward_fails_a_bundle_over_the_sessions_transfer_mtu() {
        let registry = registry();
        let (conn, mut rx) = conn_with_mtu(1, 8);
        registry
            .register_session(
                Arc::new(MockSink),
                conn,
                addr(4556),
                Origin::Dialled,
                None,
                None,
            )
            .await;

        // A generous regression bound: a bundle offered to the session would
        // wait for an outcome no one sends.
        let r = timeout(
            Duration::from_secs(10),
            registry.forward(&addr(4556), Bytes::from_static(b"123456789"), OnBusy::Dial),
        )
        .await
        .expect("the bundle was offered to the session");
        assert_eq!(r, Ok(TransferOutcome::Failed));
        assert_eq!(rx.try_recv().err(), Some(TryRecvError::Empty));

        serve_completed(rx);
        let r = registry
            .forward(&addr(4556), Bytes::from_static(b"12345678"), OnBusy::Dial)
            .await;
        assert_eq!(r, Ok(TransferOutcome::Completed));
    }

    // RFC 9174 Section 4.6, on a session already carrying another transfer.
    #[tokio::test]
    async fn queued_bundle_over_the_sessions_transfer_mtu_fails() {
        let (conn, _rx) = conn_with_mtu(1, 8);
        let pool = ConnectionPool::new(conn, Origin::Accepted, Arc::new(MockSink), addr(4556), 6);
        make_busy(&pool);

        // A generous regression bound: a bundle offered to the session would
        // wait for an outcome no one sends.
        let r = timeout(
            Duration::from_secs(10),
            pool.try_send(Bytes::from_static(b"123456789"), OnBusy::Queue),
        )
        .await
        .expect("the bundle was offered to the session");

        assert_eq!(r, Ok(TransferOutcome::Failed));
    }

    // `add` is the path the constructor's check does not cover.
    #[tokio::test]
    async fn accepted_sessions_never_make_a_pool_dialable() {
        let registry = registry();
        let (first, rx1) = conn(1);
        let (second, rx2) = conn(2);
        serve_completed(rx1);
        serve_completed(rx2);
        for session in [first, second] {
            registry
                .register_session(
                    Arc::new(MockSink),
                    session,
                    addr(50000),
                    Origin::Accepted,
                    None,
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
        let (first, _rx1) = conn(1);
        let (second, _rx2) = conn(2);

        registry
            .register_session(
                sink.clone(),
                first,
                addr(50000),
                Origin::Accepted,
                Some(node(2)),
                None,
            )
            .await;
        assert_eq!(sink.claims(), HashMap::from([(tcp(50000), vec![node(2)])]));

        // Teardown parks inside the BPA's `remove_peer`.
        let release_remove = sink.hold_next_remove();
        let (local, remote) = (addr(1), addr(50000));
        let mut teardown = pin!(registry.unregister_session(&local, &remote));
        assert!(poll!(teardown.as_mut()).is_pending());

        let mut registration = pin!(registry.register_session(
            sink.clone(),
            second,
            addr(50000),
            Origin::Accepted,
            Some(node(2)),
            None,
        ));
        assert!(poll!(registration.as_mut()).is_pending());

        _ = release_remove.send(());
        teardown.await;
        registration.await;

        assert!(registry.has_sessions(&addr(50000)));
        assert_eq!(sink.claims(), HashMap::from([(tcp(50000), vec![node(2)])]));

        registry.unregister_session(&addr(2), &addr(50000)).await;
        assert!(sink.claims().is_empty());
    }

    async fn register(
        registry: &ConnectionRegistry,
        sink: &Arc<ClaimingSink>,
        local: u16,
        port: u16,
        origin: Origin,
        node_id: NodeId,
    ) -> ConnectionRx {
        let (conn, rx) = conn(local);
        registry
            .register_session(sink.clone(), conn, addr(port), origin, Some(node_id), None)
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

        registry.unregister_session(&addr(1), &addr(4556)).await;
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
            .forward(&addr(50000), Bytes::from_static(b"bundle"), OnBusy::Dial)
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

        registry.unregister_session(&addr(1), &addr(4556)).await;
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

        registry.unregister_session(&addr(1), &addr(4556)).await;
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
        registry.unregister_session(&addr(1), &addr(4556)).await;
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
        let mut sessions_closed = pin!(registry.sessions_closed(&remote));
        assert!(poll!(sessions_closed.as_mut()).is_pending());

        registry.unregister_session(&addr(1), &remote).await;
        assert!(poll!(sessions_closed.as_mut()).is_pending());

        registry.unregister_session(&addr(2), &remote).await;
        assert!(poll!(sessions_closed.as_mut()).is_ready());

        assert!(poll!(pin!(registry.sessions_closed(&remote))).is_ready());
    }

    #[tokio::test]
    async fn idle_session_is_used_and_returned() {
        let (conn, rx) = conn(1);
        serve_completed(rx);

        let pool = ConnectionPool::new(conn, Origin::Dialled, Arc::new(MockSink), addr(4556), 6);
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

        registry.unregister_session(&addr(2), &addr(4556)).await;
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

        registry.unregister_session(&addr(3), &addr(50001)).await;
        assert_eq!(logs.take(), vec![]);

        sink.fail_next_add(tcp(50000));
        registry.unregister_session(&addr(4), &addr(4557)).await;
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

        registry.unregister_session(&addr(1), &addr(4556)).await;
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
        let mut teardown = pin!(registry.unregister_session(&local, &remote));
        assert!(poll!(teardown.as_mut()).is_pending());

        let (other, _rx) = conn(2);
        let mut registration = pin!(registry.register_session(
            sink.clone(),
            other,
            addr(50001),
            Origin::Accepted,
            Some(node(3)),
            None,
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
        let mut forward = pin!(registry.forward(&remote, bundle, OnBusy::Queue));
        assert!(poll!(forward.as_mut()).is_pending());
        let (_bundle, outcome) = rx.recv().await.unwrap();
        {
            let pool = registry.pools.lock().unwrap()[&remote].clone();
            let inner = pool.inner.lock().unwrap();
            assert!(inner.idle.is_empty());
            assert_eq!(inner.active.keys().collect::<Vec<_>>(), vec![&addr(1)]);
        }
        assert!(registry.has_sessions(&remote));

        registry.unregister_session(&addr(1), &remote).await;
        assert!(!registry.has_sessions(&remote));
        assert!(sink.claims().is_empty());

        _ = outcome.send(TransferOutcome::Completed);
        assert_eq!(forward.await, Ok(TransferOutcome::Completed));
    }

    #[test]
    fn transfer_permits_are_bounded_per_peer() {
        let registry = ConnectionRegistry::new(6, NonZeroUsize::new(2).unwrap());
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

        registry.unregister_session(&addr(1), &addr(4556)).await;
        let after = registry.transfer_permits(addr(4556));
        assert!(!Arc::ptr_eq(&before, &after));
        assert_eq!(after.available_permits(), 16);
        assert_eq!(before.available_permits(), 15);
    }
}
