use core::num::NonZeroU32;

use futures::{FutureExt, select_biased};
use hardy_async::{sync::spin::Mutex, time::sleep};
use hardy_bpv7::{
    ErrorReport,
    eid::{Eid, NodeId, NodeIdList},
};
use time::OffsetDateTime;

use super::{
    churn::{Level, PeerChurn, RECONNECT_WINDOW},
    *,
};

// CLA registry uses hardy_async::sync::spin::Mutex because:
// 1. All operations are O(1) HashMap lookups/inserts
// 2. No read-only access pattern (RwLock not needed)
// 3. No blocking/RNG/iteration while holding lock
// 4. Avoids OS mutex overhead on CLA lifecycle operations

pub struct Cla {
    pub cla: Arc<dyn cla::Cla>,
    pub policy: Arc<dyn policy::FlowControllerFactory>,
    // Snapshotted from the `ClaInit` declarations at registration.
    pub address_type: Option<ClaAddressType>,
    pub lane_count: Option<NonZeroU32>,

    name: Arc<str>,
    // Cancelled at unregistration; every in-flight stream of this
    // registration races it and fails immediately.
    cancel: hardy_async::CancellationToken,
    // sync::spin::Mutex for O(1) peer HashMap operations
    // Key: ClaAddress (primary key for a link-layer adjacency)
    // Value: (known EIDs for the peer, peer_id in PeerTable)
    // An empty EID vec means a Neighbour (EID not yet known; no RIB entry installed)
    peers: hardy_async::sync::spin::Mutex<HashMap<ClaAddress, (Vec<NodeId>, u32)>>,
}

impl Cla {
    pub fn name(&self) -> &str {
        &self.name
    }
}

impl PartialEq for Cla {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
    }
}

impl Eq for Cla {}

impl PartialOrd for Cla {
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Cla {
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        self.name.cmp(&other.name)
    }
}

impl core::hash::Hash for Cla {
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        self.name.hash(state);
    }
}

impl core::fmt::Debug for Cla {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Cla")
            .field("name", &self.name)
            .field("peers", &self.peers)
            .finish_non_exhaustive()
    }
}

impl Cla {
    // Whether `peer_id` is one of this CLA's peers — the ownership check for
    // deferred transfer outcomes.
    pub fn owns_peer(&self, peer_id: u32) -> bool {
        self.peers.lock().values().any(|(_, id)| *id == peer_id)
    }
}

type ClaMap = HashMap<String, Arc<Cla>>;

struct Sink {
    cla: Weak<Cla>,
    registry: Arc<ClaRegistry>,
    dispatcher: Arc<dispatcher::Dispatcher>,
}

#[async_trait]
impl cla::Sink for Sink {
    async fn unregister(&self) {
        if let Some(cla) = self.cla.upgrade() {
            self.registry.unregister(cla).await;
        }
    }

    async fn dispatch(
        &self,
        peer_node: Option<&hardy_bpv7::eid::NodeId>,
        peer_addr: Option<&ClaAddress>,
        stream: &mut dyn crate::stream::Receiver<Segment>,
    ) -> Result<cla::Acceptance> {
        let cla = self.cla.upgrade().ok_or(cla::Error::Disconnected)?;

        // A CLA that unregisters mid-stream must not land its bundle: the
        // registration's token races every pull, so teardown wakes this
        // stream immediately — even parked behind a stalled producer — and
        // the transfer surfaces as cancelled. Sink-side, so the dispatcher's
        // stream consumers stay registration-agnostic.
        let mut stream = crate::stream::CancellableReceiver {
            inner: stream,
            token: cla.cancel.clone(),
        };
        let verdict = self
            .dispatcher
            .receive_bundle(cla.name.clone(), peer_node, peer_addr, &mut stream)
            .await;

        // A refusal caused by that teardown is not a verdict on the bundle
        // — the registration died. Report the dead sink instead, so the CLA
        // does not mistake its own unregistration for a per-bundle refusal.
        if matches!(verdict, cla::Acceptance::Refused) && cla.cancel.is_cancelled() {
            return Err(cla::Error::Disconnected);
        }
        Ok(verdict)
    }

    async fn add_peer(&self, cla_addr: ClaAddress, node_ids: &[NodeId]) -> cla::Result<bool> {
        let cla = self.cla.upgrade().ok_or(cla::Error::Disconnected)?;
        Ok(self
            .registry
            .add_peer(cla, self.dispatcher.clone(), cla_addr, node_ids)
            .await)
    }

    async fn remove_peer(&self, cla_addr: &ClaAddress) -> cla::Result<bool> {
        Ok(self
            .registry
            .remove_peer(
                self.cla.upgrade().ok_or(cla::Error::Disconnected)?,
                cla_addr,
            )
            .await)
    }

    async fn transfer_outcome(
        &self,
        bundle_id: &hardy_bpv7::bundle::Id,
        outcome: cla::TransferOutcome,
    ) -> cla::Result<()> {
        let cla = self.cla.upgrade().ok_or(cla::Error::Disconnected)?;
        self.dispatcher
            .transfer_outcome(&cla, bundle_id, outcome)
            .await;
        Ok(())
    }
}

impl Drop for Sink {
    fn drop(&mut self) {
        if let Some(cla) = self.cla.upgrade() {
            let registry = self.registry.clone();
            hardy_async::spawn!(self.registry.tasks, "cla_drop_cleanup", async move {
                registry.unregister(cla).await;
            });
        }
    }
}

// A CLA awaiting registration, held by the building-phase registry.
struct PendingCla {
    cla: Arc<dyn cla::Cla>,
    policy: Option<Arc<dyn policy::FlowControllerFactory>>,
    init: ClaInit,
}

// CLA registry in the building phase — only insert() is available.
pub struct ClaRegistryBuilder {
    clas: HashMap<String, PendingCla>,
}

impl ClaRegistryBuilder {
    pub fn new() -> Self {
        Self {
            clas: Default::default(),
        }
    }

    pub fn insert(
        &mut self,
        name: String,
        cla: Arc<dyn cla::Cla>,
        policy: Option<Arc<dyn policy::FlowControllerFactory>>,
        init: ClaInit,
    ) -> cla::Result<()> {
        let hash_map::Entry::Vacant(e) = self.clas.entry(name.clone()) else {
            return Err(cla::Error::AlreadyExists(name));
        };
        debug!(cla = %name, "CLA configured");
        e.insert(PendingCla { cla, policy, init });
        Ok(())
    }

    // Transition to the running registry with the configured CLAs parked.
    // Activation happens in [`ClaRegistry::start`], after storage recovery:
    // `Cla::on_register` opens listeners (tcpclv4), and registrations must
    // not race the consistency check.
    pub fn build(
        self,
        node_ids: &Arc<node_ids::NodeIds>,
        poll_channel_depth: usize,
        rib: &Arc<routing::Rib>,
        store: &Arc<storage::store::Store>,
    ) -> Arc<ClaRegistry> {
        let peers = Arc::new(cla::peers::PeerTable::new());
        Arc::new(ClaRegistry {
            node_ids: node_ids.clone(),
            clas: hardy_async::sync::spin::Mutex::new(Default::default()),
            pending: hardy_async::sync::spin::Mutex::new(self.clas.into_iter().collect()),
            rib: rib.clone(),
            store: store.clone(),
            peers,
            poll_channel_depth,
            tasks: hardy_async::TaskPool::new(),
            churn: Default::default(),
        })
    }
}

// CLA registry in the running phase — full register/unregister available.
pub struct ClaRegistry {
    node_ids: Arc<node_ids::NodeIds>,
    clas: hardy_async::sync::spin::Mutex<ClaMap>,
    // Builder-configured CLAs, parked until `start` activates them after
    // storage recovery.
    pending: hardy_async::sync::spin::Mutex<Vec<(String, PendingCla)>>,
    rib: Arc<routing::Rib>,
    store: Arc<storage::store::Store>,
    peers: Arc<peers::PeerTable>,
    poll_channel_depth: usize,
    tasks: hardy_async::TaskPool,
    churn: Arc<Mutex<PeerChurn>>,
}

impl ClaRegistry {
    /// Activate the builder-configured CLAs, in configuration order.
    /// Called by `Bpa::start` once storage recovery has completed: a CLA
    /// going live earlier would race the consistency check.
    pub async fn start(self: &Arc<Self>, dispatcher: &Arc<dispatcher::Dispatcher>) {
        let pending = core::mem::take(&mut *self.pending.lock());
        for (name, pending) in pending {
            // The builder pre-checked duplicate names; a failure here is a
            // bug, not a config error.
            if let Err(e) = self
                .register(
                    name.clone(),
                    pending.cla,
                    dispatcher,
                    pending.policy,
                    pending.init,
                )
                .await
            {
                error!(cla = %name, error = %ErrorReport(&e), "configured CLA not registered");
            }
        }
    }

    // Err(bundle) deliberately hands ownership back to the caller; boxing
    // the bundle to shrink the Err variant would tax every call site.
    #[allow(clippy::result_large_err)]
    pub async fn forward(
        &self,
        peer_id: u32,
        next_hop: Eid,
        bundle: bundle::Bundle,
    ) -> core::result::Result<(), bundle::Bundle> {
        self.peers.forward(peer_id, next_hop, bundle).await
    }

    pub async fn shutdown(&self) {
        let clas = self.clas.lock().drain().map(|(_, v)| v).collect::<Vec<_>>();

        if !clas.is_empty() {
            metrics::gauge!("bpa.cla.registered").decrement(clas.len() as f64);
        }

        for cla in clas {
            self.unregister_cla(cla).await;
        }

        self.tasks.shutdown().await;
    }

    // Full registration in one step (for runtime dynamic registration via gRPC).
    pub async fn register(
        self: &Arc<Self>,
        name: String,
        cla: Arc<dyn cla::Cla>,
        dispatcher: &Arc<dispatcher::Dispatcher>,
        policy: Option<Arc<dyn policy::FlowControllerFactory>>,
        init: ClaInit,
    ) -> cla::Result<Vec<NodeId>> {
        // The effective cap: the BPA's configured max folded with whatever
        // limit the CLA declared at registration — the min of the caps
        // declared, or `None` when neither side has one.
        let max_bundle_size = match (dispatcher.max_bundle_size(), init.max_bundle_size) {
            (Some(bpa_cap), Some(cla_cap)) => Some(bpa_cap.min(cla_cap)),
            (bpa_cap, cla_cap) => bpa_cap.or(cla_cap),
        };

        let entry = {
            let mut clas = self.clas.lock();
            let hash_map::Entry::Vacant(e) = clas.entry(name.clone()) else {
                return Err(cla::Error::AlreadyExists(name));
            };
            e.insert(Arc::new(Cla {
                cancel: hardy_async::CancellationToken::new(),
                cla,
                address_type: init.address_type,
                lane_count: init.lane_count,
                peers: Default::default(),
                name: Arc::from(name.as_str()),
                policy: policy
                    .unwrap_or_else(|| Arc::new(policy::null_policy::FlowControllerFactory::new())),
            }))
            .clone()
        };

        // Register that the CLA is a handler for the address type
        if let Some(address_type) = entry.address_type {
            self.rib.add_address_type(address_type, entry.clone());
        }

        let node_ids: Vec<NodeId> = (&*self.node_ids).into();

        entry
            .cla
            .on_register(
                Box::new(Sink {
                    cla: Arc::downgrade(&entry),
                    registry: self.clone(),
                    dispatcher: dispatcher.clone(),
                }),
                &node_ids,
                max_bundle_size,
            )
            .await;

        metrics::gauge!("bpa.cla.registered").increment(1.0);
        info!(cla = %name, "CLA registered");

        Ok(node_ids)
    }

    async fn unregister(&self, cla: Arc<Cla>) {
        let cla = self.clas.lock().remove(&*cla.name);

        if let Some(cla) = cla {
            metrics::gauge!("bpa.cla.registered").decrement(1.0);
            self.unregister_cla(cla).await;
        }
    }

    async fn unregister_cla(&self, cla: Arc<Cla>) {
        // First: wake every in-flight stream of this registration.
        cla.cancel.cancel();

        cla.cla.on_unregister().await;

        if let Some(address_type) = cla.address_type {
            self.rib.remove_address_type(&address_type);
        }

        let peers = core::mem::take(&mut *cla.peers.lock());
        for (cla_addr, (node_ids, peer_id)) in peers {
            self.log_peer_removed(&cla.name, &cla_addr, &node_ids);
            // Close the peer's egress queues first, then withdraw its RIB
            // entries: the ForwardPending/ForwardAckPending sweeps inside
            // remove_forward must run once no new send can re-enter the
            // queue (mirrors remove_peer). A send that lands after the
            // close bounces and is parked back to Waiting by its caller.
            self.peers.remove(peer_id).await;
            for node_id in node_ids {
                self.rib.remove_forward(node_id, peer_id).await;
                metrics::gauge!("bpa.fib.entries", "cla" => cla.name.clone()).decrement(1.0);
            }
        }

        info!(cla = %cla.name, "CLA unregistered");
    }

    async fn add_peer(
        &self,
        cla: Arc<Cla>,
        dispatcher: Arc<dispatcher::Dispatcher>,
        cla_addr: ClaAddress,
        node_ids: &[NodeId],
    ) -> bool {
        // Mint the id without publishing anything (reserved against reuse),
        // then claim the address — the adjacency's natural key — so a
        // duplicate exits before any peer state exists.
        let reservation = self.peers.reserve();
        let peer_id = reservation.id();
        // `unregister_cla` cancels before it takes the peer map under this
        // lock, and nothing withdraws a claim made after the take.
        let claimed = {
            let mut peers = cla.peers.lock();
            match peers.entry(cla_addr.clone()) {
                hash_map::Entry::Vacant(e) if !cla.cancel.is_cancelled() => {
                    e.insert((node_ids.to_vec(), peer_id));
                    true
                }
                _ => false,
            }
        };
        if !claimed {
            return false;
        }

        let cla_name = cla.name.clone();

        let node = NodeIdList(node_ids).to_string();
        let key = churn_key(&cla_name, &cla_addr, &node);
        let level = self.churn.lock().add(&key, OffsetDateTime::now_utc());
        match level {
            Level::Info => {
                info!(cla = %cla_name, peer.addr = %cla_addr, peer.node = %node, "peer added")
            }
            Level::Debug(epoch) => {
                debug!(cla = %cla_name, peer.addr = %cla_addr, peer.node = %node, "peer added");
                self.settle_later(key, epoch, cla_name.clone(), cla_addr.clone(), node);
            }
        }

        // Construct the peer complete, then publish: the table only ever
        // holds working peers.
        let peer = peers::Peer::start(
            self.poll_channel_depth,
            cla.clone(),
            peer_id,
            cla_addr.clone(),
            self.store.clone(),
            dispatcher,
            &self.tasks,
        )
        .await;
        reservation.publish(peer);

        // Post-construction liveness re-check: a concurrent
        // remove_peer/unregister_cla during construction has already taken
        // the address entry — withdraw the published peer instead of
        // installing RIB entries nothing will ever clean up.
        let still_ours = matches!(cla.peers.lock().get(&cla_addr), Some((_, id)) if *id == peer_id);
        if !still_ours {
            self.peers.remove(peer_id).await;
            return false;
        }

        // Add RIB entry for each known EID.
        // Neighbours (empty node_ids) get no RIB entry; nothing yet supplies
        // their EIDs later.
        for node_id in node_ids {
            let _ = self.rib.add_forward(node_id.clone(), peer_id).await;
            metrics::gauge!("bpa.fib.entries", "cla" => cla_name.clone()).increment(1.0);
        }

        true
    }

    async fn remove_peer(&self, cla: Arc<Cla>, cla_addr: &ClaAddress) -> bool {
        let Some((node_ids, peer_id)) = cla.peers.lock().remove(cla_addr) else {
            return false;
        };

        self.log_peer_removed(&cla.name, cla_addr, &node_ids);
        self.peers.remove(peer_id).await;
        for node_id in node_ids {
            self.rib.remove_forward(node_id, peer_id).await;
            metrics::gauge!("bpa.fib.entries", "cla" => cla.name.clone()).decrement(1.0);
        }

        true
    }

    /// Logs a peer's removal at the level its reconnect state sets (L22).
    fn log_peer_removed(&self, cla_name: &str, cla_addr: &ClaAddress, node_ids: &[NodeId]) {
        let node = NodeIdList(node_ids).to_string();
        let level = self.churn.lock().remove(
            &churn_key(cla_name, cla_addr, &node),
            OffsetDateTime::now_utc(),
        );
        match level {
            Level::Info => {
                info!(cla = %cla_name, peer.addr = %cla_addr, peer.node = %node, "peer removed")
            }
            Level::Debug(_) => {
                debug!(cla = %cla_name, peer.addr = %cla_addr, peer.node = %node, "peer removed")
            }
        }
    }

    /// Logs the end of a reconnect loop at info once its reconnect `epoch`
    /// has had an adjacency for [`RECONNECT_WINDOW`].
    fn settle_later(
        &self,
        key: String,
        epoch: u64,
        cla_name: Arc<str>,
        cla_addr: ClaAddress,
        node: String,
    ) {
        let churn = self.churn.clone();
        let cancel = self.tasks.cancel_token().clone();
        hardy_async::spawn!(self.tasks, "peer_settle", async move {
            select_biased! {
                _ = cancel.cancelled().fuse() => return,
                _ = sleep(RECONNECT_WINDOW).fuse() => {}
            }
            let Some(reconnects) = churn.lock().settle(&key, epoch) else {
                return;
            };
            info!(
                cla = %cla_name,
                peer.addr = %cla_addr,
                peer.node = %node,
                peer.reconnects = reconnects,
                "peer added"
            );
        });
    }
}

/// The key of a peer in [`PeerChurn`]: its CLA and the node IDs it
/// presented, or its address if it presented none.
///
/// The address of a peer that dials in changes with every session, so it is
/// the key only of a peer with nothing else to identify it.
fn churn_key(cla_name: &str, cla_addr: &ClaAddress, node: &str) -> String {
    if node.is_empty() {
        format!("{cla_name} {cla_addr}")
    } else {
        format!("{cla_name} {node}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bpa::{Bpa, BpaRegistration};
    use hardy_async::sync::spin::Once;

    struct TestCla {
        sink: Once<Box<dyn cla::Sink>>,
    }

    impl TestCla {
        fn new() -> Self {
            Self { sink: Once::new() }
        }
    }

    #[async_trait]
    impl cla::Cla for TestCla {
        async fn on_register(
            &self,
            sink: Box<dyn cla::Sink>,
            _node_ids: &[hardy_bpv7::eid::NodeId],
            _max_bundle_size: Option<NonZeroU64>,
        ) {
            self.sink.call_once(|| sink);
        }
        async fn on_unregister(&self) {}
        async fn forward(
            &self,
            _lane: Option<u32>,
            _cla_addr: &ClaAddress,
            _bundle_id: &hardy_bpv7::bundle::Id,
            _total_len: u64,
            _stream: &mut dyn crate::stream::Receiver<Segment>,
        ) -> cla::Result<cla::ForwardBundleResult> {
            Ok(cla::ForwardBundleResult::Sent)
        }
    }

    // Registering a CLA with an already-in-use name should fail.
    #[tokio::test]
    async fn test_duplicate_registration() {
        let bpa = Bpa::builder().build().await.unwrap();
        bpa.start(false).await;

        let cla1 = Arc::new(TestCla::new());
        let result = bpa
            .register_cla("test-cla".to_string(), cla1, None, ClaInit::default())
            .await;
        assert!(result.is_ok(), "First CLA registration should succeed");

        let cla2 = Arc::new(TestCla::new());
        let result = bpa
            .register_cla("test-cla".to_string(), cla2, None, ClaInit::default())
            .await;
        assert!(
            matches!(result, Err(cla::Error::AlreadyExists(ref name)) if name == "test-cla"),
            "Duplicate CLA name should return AlreadyExists, got: {result:?}"
        );

        bpa.shutdown().await;
    }

    // Adding a peer installs a RIB entry; removing it withdraws it.
    #[tokio::test]
    async fn a_peer_of_an_unregistered_cla_no_longer_counts_as_up() {
        let bpa = Bpa::builder().build().await.unwrap();
        bpa.start(false).await;

        let cla = Arc::new(TestCla::new());
        bpa.register_cla(
            "churn-cla".to_string(),
            cla.clone(),
            None,
            ClaInit::default(),
        )
        .await
        .unwrap();
        let sink = cla.sink.get().expect("Sink should be set after register");
        let peer_addr = ClaAddress::Private("peer1".as_bytes().into());
        let peer_node = hardy_bpv7::eid::NodeId::Ipn(hardy_bpv7::eid::IpnNodeId {
            allocator_id: 0,
            node_number: 10,
        });
        sink.add_peer(peer_addr.clone(), core::slice::from_ref(&peer_node))
            .await
            .unwrap();

        sink.unregister().await;

        // The peer comes back at once: a quick return, not a second adjacency.
        let key = churn_key("churn-cla", &peer_addr, "ipn:10.0");
        let level = bpa
            .cla_registry()
            .churn
            .lock()
            .add(&key, OffsetDateTime::now_utc());
        assert_eq!(level, Level::Debug(1));

        bpa.shutdown().await;
    }

    #[tokio::test]
    async fn test_peer_lifecycle() {
        let bpa = Bpa::builder().build().await.unwrap();
        bpa.start(false).await;

        let cla = Arc::new(TestCla::new());
        bpa.register_cla(
            "lifecycle-cla".to_string(),
            cla.clone(),
            None,
            ClaInit::default(),
        )
        .await
        .unwrap();

        let sink = cla.sink.get().expect("Sink should be set after register");
        let peer_addr = ClaAddress::Private("peer1".as_bytes().into());
        let peer_node = hardy_bpv7::eid::NodeId::Ipn(hardy_bpv7::eid::IpnNodeId {
            allocator_id: 0,
            node_number: 10,
        });

        // Add peer
        let added = sink
            .add_peer(peer_addr.clone(), core::slice::from_ref(&peer_node))
            .await
            .unwrap();
        assert!(added, "First add_peer should succeed");

        // Remove peer
        let removed = sink.remove_peer(&peer_addr).await.unwrap();
        assert!(removed, "remove_peer should succeed");

        // Removing again should return false
        let removed = sink.remove_peer(&peer_addr).await.unwrap();
        assert!(!removed, "Double remove_peer should return false");

        bpa.shutdown().await;
    }

    // Unregistering a CLA should remove all its peers.
    #[tokio::test]
    async fn test_cascading_cleanup() {
        let bpa = Bpa::builder().build().await.unwrap();
        bpa.start(false).await;

        let cla = Arc::new(TestCla::new());
        bpa.register_cla(
            "cascade-cla".to_string(),
            cla.clone(),
            None,
            ClaInit::default(),
        )
        .await
        .unwrap();

        let sink = cla.sink.get().expect("Sink should be set");

        // Add two peers
        let addr1 = ClaAddress::Private("p1".as_bytes().into());
        let addr2 = ClaAddress::Private("p2".as_bytes().into());
        let node1 = hardy_bpv7::eid::NodeId::Ipn(hardy_bpv7::eid::IpnNodeId {
            allocator_id: 0,
            node_number: 20,
        });
        let node2 = hardy_bpv7::eid::NodeId::Ipn(hardy_bpv7::eid::IpnNodeId {
            allocator_id: 0,
            node_number: 21,
        });

        sink.add_peer(addr1, &[node1]).await.unwrap();
        sink.add_peer(addr2, &[node2]).await.unwrap();

        // Unregister the CLA — should cascade-remove both peers
        sink.unregister().await;

        // Re-registering with same name should now succeed (name freed)
        let cla2 = Arc::new(TestCla::new());
        let result = bpa
            .register_cla("cascade-cla".to_string(), cla2, None, ClaInit::default())
            .await;
        assert!(
            result.is_ok(),
            "Re-registration after unregister should succeed, got: {result:?}"
        );

        bpa.shutdown().await;
    }
}
