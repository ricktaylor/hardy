use alloc::sync::{Arc, Weak};
use core::{
    cmp::Ordering,
    fmt,
    hash::{Hash, Hasher},
    mem::take,
    num::NonZeroU32,
};

use hardy_async::{CancellationToken, TaskPool, sync::spin::Mutex};
use hardy_bpv7::{
    bundle::Id,
    eid::{Eid, NodeId},
};
use tracing::{debug, error, info};

use super::*;
use crate::{
    HashMap,
    bundle::Bundle,
    cla,
    dispatcher::Dispatcher,
    hash_map::Entry,
    node_ids::NodeIds,
    policy::{self, null_policy},
    routing::Rib,
    storage::store::Store,
    stream::{CancellableReceiver, Receiver},
};

// Spin locks suffice: every operation is an O(1) `HashMap` access with no
// await under the lock.
pub struct Cla {
    pub cla: Arc<dyn cla::Cla>,
    pub policy: Arc<dyn policy::FlowControllerFactory>,
    // Snapshotted from the `ClaInit` declarations at registration.
    pub address_type: Option<ClaAddressType>,
    pub lane_count: Option<NonZeroU32>,

    name: Arc<str>,
    // Cancelled at unregistration; every in-flight stream of this
    // registration races it and fails immediately.
    cancel: CancellationToken,
    // Keyed by the adjacency's address: the peer's known EIDs (empty for a
    // neighbour, which gets no RIB entry) and its id in the `PeerTable`.
    peers: Mutex<HashMap<ClaAddress, (Vec<NodeId>, u32)>>,
}

impl PartialEq for Cla {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
    }
}

impl Eq for Cla {}

impl PartialOrd for Cla {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Cla {
    fn cmp(&self, other: &Self) -> Ordering {
        self.name.cmp(&other.name)
    }
}

impl Hash for Cla {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.name.hash(state);
    }
}

impl fmt::Debug for Cla {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Cla")
            .field("name", &self.name)
            .field("peers", &self.peers)
            .finish_non_exhaustive()
    }
}

impl Cla {
    /// Returns `true` if `peer_id` is one of this CLA's peers: the ownership
    /// check for deferred transfer outcomes.
    pub fn owns_peer(&self, peer_id: u32) -> bool {
        self.peers.lock().values().any(|(_, id)| *id == peer_id)
    }
}

type ClaMap = HashMap<String, Arc<Cla>>;

struct Sink {
    cla: Weak<Cla>,
    registry: Arc<ClaRegistry>,
    dispatcher: Arc<Dispatcher>,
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
        peer_node: Option<&NodeId>,
        peer_addr: Option<&ClaAddress>,
        stream: &mut dyn Receiver<Segment>,
    ) -> Result<cla::Acceptance> {
        let cla = self.cla.upgrade().ok_or(cla::Error::Disconnected)?;

        // The registration's token races every pull, so a CLA that
        // unregisters mid-stream cannot land its bundle.
        let mut stream = CancellableReceiver {
            inner: stream,
            token: cla.cancel.clone(),
        };
        let verdict = self
            .dispatcher
            .receive_bundle(cla.name.clone(), peer_node, peer_addr, &mut stream)
            .await;

        // A refusal caused by that teardown is the registration dying, not
        // a verdict on the bundle.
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
        bundle_id: &Id,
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

struct PendingCla {
    cla: Arc<dyn cla::Cla>,
    policy: Option<Arc<dyn policy::FlowControllerFactory>>,
    init: ClaInit,
}

/// The CLA registry while the BPA is built: CLAs are inserted here and
/// activated by [`ClaRegistry::start`].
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
        let Entry::Vacant(e) = self.clas.entry(name.clone()) else {
            return Err(cla::Error::AlreadyExists(name));
        };
        info!("Inserted CLA: {name}");
        e.insert(PendingCla { cla, policy, init });
        Ok(())
    }

    /// Builds the running registry with the configured CLAs parked until
    /// [`ClaRegistry::start`].
    pub fn build(
        self,
        node_ids: &Arc<NodeIds>,
        poll_channel_depth: usize,
        rib: &Arc<Rib>,
        store: &Arc<Store>,
    ) -> Arc<ClaRegistry> {
        let peers = Arc::new(peers::PeerTable::new());
        Arc::new(ClaRegistry {
            node_ids: node_ids.clone(),
            clas: Mutex::new(Default::default()),
            pending: Mutex::new(self.clas.into_iter().collect()),
            rib: rib.clone(),
            store: store.clone(),
            peers,
            poll_channel_depth,
            tasks: TaskPool::new(),
        })
    }
}

/// The running CLA registry.
pub struct ClaRegistry {
    node_ids: Arc<NodeIds>,
    clas: Mutex<ClaMap>,
    pending: Mutex<Vec<(String, PendingCla)>>,
    rib: Arc<Rib>,
    store: Arc<Store>,
    peers: Arc<peers::PeerTable>,
    poll_channel_depth: usize,
    tasks: TaskPool,
}

impl ClaRegistry {
    /// Activates the configured CLAs, in configuration order. A CLA going
    /// live before storage recovery completes would race the consistency
    /// check, so `Bpa::start` calls this after it.
    pub async fn start(self: &Arc<Self>, dispatcher: &Arc<Dispatcher>) {
        let pending = take(&mut *self.pending.lock());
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
                error!("Failed to activate configured CLA {name}: {e}");
            }
        }
    }

    #[expect(
        clippy::result_large_err,
        reason = "Err(bundle) hands ownership back to the caller; boxing the bundle would tax every call site"
    )]
    pub async fn forward(
        &self,
        peer_id: u32,
        next_hop: Eid,
        bundle: Bundle,
    ) -> core::result::Result<(), Bundle> {
        self.peers.forward(peer_id, next_hop, bundle).await
    }

    pub async fn shutdown(&self) {
        let clas = self
            .clas
            .lock()
            .drain()
            .map(|(_, cla)| cla)
            .collect::<Vec<_>>();

        if !clas.is_empty() {
            metrics::gauge!("bpa.cla.registered").decrement(clas.len() as f64);
        }

        for cla in clas {
            self.unregister_cla(cla).await;
        }

        self.tasks.shutdown().await;
    }

    /// Registers a CLA and activates it at once.
    pub async fn register(
        self: &Arc<Self>,
        name: String,
        cla: Arc<dyn cla::Cla>,
        dispatcher: &Arc<Dispatcher>,
        policy: Option<Arc<dyn policy::FlowControllerFactory>>,
        init: ClaInit,
    ) -> cla::Result<Vec<NodeId>> {
        let max_bundle_size = match (dispatcher.max_bundle_size(), init.max_bundle_size) {
            (Some(bpa_cap), Some(cla_cap)) => Some(bpa_cap.min(cla_cap)),
            (bpa_cap, cla_cap) => bpa_cap.or(cla_cap),
        };

        let entry = {
            let mut clas = self.clas.lock();
            let Entry::Vacant(e) = clas.entry(name.clone()) else {
                return Err(cla::Error::AlreadyExists(name));
            };
            e.insert(Arc::new(Cla {
                cancel: CancellationToken::new(),
                cla,
                address_type: init.address_type,
                lane_count: init.lane_count,
                peers: Default::default(),
                name: Arc::from(name.as_str()),
                policy: policy
                    .unwrap_or_else(|| Arc::new(null_policy::FlowControllerFactory::new())),
            }))
            .clone()
        };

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
        info!("Registered CLA: {name}");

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
        // Every in-flight stream of this registration is woken first.
        cla.cancel.cancel();

        cla.cla.on_unregister().await;

        if let Some(address_type) = cla.address_type {
            self.rib.remove_address_type(&address_type);
        }

        let peers = take(&mut *cla.peers.lock());
        for (_, (node_ids, peer_id)) in peers {
            // The queues close before the RIB entries go, so the sweeps in
            // remove_forward run once no send can re-enter the queue.
            self.peers.remove(peer_id).await;
            for node_id in node_ids {
                self.rib.remove_forward(node_id, peer_id).await;
                metrics::gauge!("bpa.fib.entries", "cla" => cla.name.clone()).decrement(1.0);
            }
        }

        info!("Unregistered CLA: {}", cla.name);
    }

    async fn add_peer(
        &self,
        cla: Arc<Cla>,
        dispatcher: Arc<Dispatcher>,
        cla_addr: ClaAddress,
        node_ids: &[NodeId],
    ) -> bool {
        // The address is claimed before any peer state exists, so a
        // duplicate exits early.
        let reservation = self.peers.reserve();
        let peer_id = reservation.id();
        let claimed = {
            let mut peers = cla.peers.lock();
            match peers.entry(cla_addr.clone()) {
                Entry::Vacant(e) => {
                    e.insert((node_ids.to_vec(), peer_id));
                    true
                }
                Entry::Occupied(_) => false,
            }
        };
        if !claimed {
            return false;
        }

        let cla_name = cla.name.clone();

        debug!("Added new peer {peer_id}: [{node_ids:?}] at {cla_addr} via CLA {cla_name}");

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

        // A removal during construction has taken the address entry; RIB
        // entries installed now would never be cleaned up.
        let still_ours = matches!(cla.peers.lock().get(&cla_addr), Some((_, id)) if *id == peer_id);
        if !still_ours {
            self.peers.remove(peer_id).await;
            return false;
        }

        // A neighbour (empty node_ids) gets no RIB entry; nothing yet
        // supplies its EID later.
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

        self.peers.remove(peer_id).await;
        for node_id in node_ids {
            self.rib.remove_forward(node_id, peer_id).await;
            metrics::gauge!("bpa.fib.entries", "cla" => cla.name.clone()).decrement(1.0);
        }

        debug!("Removed peer {peer_id}");

        true
    }
}

#[cfg(test)]
mod tests {
    use hardy_async::sync::spin::Once;
    use hardy_bpv7::eid::IpnNodeId;

    use super::*;
    use crate::bpa::{Bpa, BpaRegistration};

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
            _node_ids: &[NodeId],
            _max_bundle_size: Option<NonZeroU64>,
        ) {
            self.sink.call_once(|| sink);
        }

        async fn on_unregister(&self) {}

        async fn forward(
            &self,
            _lane: Option<u32>,
            _cla_addr: &ClaAddress,
            _bundle_id: &Id,
            _total_len: u64,
            _stream: &mut dyn Receiver<Segment>,
        ) -> cla::Result<cla::ForwardBundleResult> {
            Ok(cla::ForwardBundleResult::Sent)
        }
    }

    #[tokio::test]
    async fn test_duplicate_registration() {
        let bpa = Bpa::builder().build().await.unwrap();
        bpa.start(false).await;

        let cla1 = Arc::new(TestCla::new());
        bpa.register_cla("test-cla".to_string(), cla1, None, ClaInit::default())
            .await
            .expect("the first CLA registration must succeed");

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
        let peer_node = NodeId::Ipn(IpnNodeId {
            allocator_id: 0,
            node_number: 10,
        });

        let added = sink
            .add_peer(peer_addr.clone(), core::slice::from_ref(&peer_node))
            .await
            .unwrap();
        assert!(added, "First add_peer should succeed");

        let removed = sink.remove_peer(&peer_addr).await.unwrap();
        assert!(removed, "remove_peer should succeed");

        let removed = sink.remove_peer(&peer_addr).await.unwrap();
        assert!(!removed, "Double remove_peer should return false");

        bpa.shutdown().await;
    }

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

        let addr1 = ClaAddress::Private("p1".as_bytes().into());
        let addr2 = ClaAddress::Private("p2".as_bytes().into());
        let node1 = NodeId::Ipn(IpnNodeId {
            allocator_id: 0,
            node_number: 20,
        });
        let node2 = NodeId::Ipn(IpnNodeId {
            allocator_id: 0,
            node_number: 21,
        });

        sink.add_peer(addr1, &[node1]).await.unwrap();
        sink.add_peer(addr2, &[node2]).await.unwrap();

        sink.unregister().await;

        // A registration under the same name proves the name was freed.
        let cla2 = Arc::new(TestCla::new());
        bpa.register_cla("cascade-cla".to_string(), cla2, None, ClaInit::default())
            .await
            .expect("re-registration after unregister must succeed");

        bpa.shutdown().await;
    }
}
