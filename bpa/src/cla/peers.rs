use alloc::sync::Arc;
use hardy_async::{TaskPool, sync::spin::RwLock};
use hardy_bpv7::eid::Eid;
use tracing::warn;

use super::*;
use crate::{
    HashMap, HashSet,
    bundle::{Bundle, BundleStatus},
    dispatcher::Dispatcher,
    policy::FlowController,
    storage::{
        channel::{SendError, Sender},
        store::Store,
    },
};

pub struct Peer {
    // Indexed by queue; queue 0 always exists.
    queues: Vec<Sender>,
    controller: Arc<dyn FlowController>,
}

impl Peer {
    /// Builds the peer complete, so a published peer has no half-built
    /// state.
    pub async fn start(
        poll_channel_depth: usize,
        cla: Arc<registry::Cla>,
        peer: u32,
        cla_addr: ClaAddress,
        store: Arc<Store>,
        dispatcher: Arc<Dispatcher>,
        tasks: &TaskPool,
    ) -> Arc<Self> {
        let controller = cla
            .policy
            .new_controller(egress_queue::new_queue_set(
                cla.cla.clone(),
                dispatcher,
                peer,
                cla_addr,
                cla.lane_count,
            ))
            .await;

        let queue_count = cla.policy.queue_count().get();
        let mut queues = Vec::with_capacity(queue_count as usize);
        for q in 0..queue_count {
            queues.push(Self::start_queue_poller(
                poll_channel_depth,
                controller.clone(),
                store.clone(),
                tasks,
                peer,
                q,
            ));
        }

        Arc::new(Self { queues, controller })
    }

    fn start_queue_poller(
        poll_channel_depth: usize,
        controller: Arc<dyn FlowController>,
        store: Arc<Store>,
        tasks: &TaskPool,
        peer: u32,
        queue: u32,
    ) -> Sender {
        // The adjacency is per-bundle, so the channel key carries a
        // placeholder next hop, never matched (BundleStatus::same_queue)
        // nor stored.
        let (tx, rx) = store.channel(
            BundleStatus::ForwardPending {
                peer,
                queue,
                next_hop: Eid::Null,
            },
            poll_channel_depth,
        );

        hardy_async::spawn!(
            tasks,
            "egress_queue_poller",
            (peer = peer, queue = queue),
            async move {
                while let Ok(bundle) = rx.recv().await {
                    controller.forward(queue, bundle).await;
                }
            }
        );

        tx
    }

    #[expect(
        clippy::result_large_err,
        reason = "Err(bundle) hands ownership back to the caller; boxing the bundle would tax every call site"
    )]
    pub async fn forward(&self, next_hop: Eid, bundle: Bundle) -> core::result::Result<(), Bundle> {
        let queue = self.controller.queue_for();
        // An out-of-range index is a policy bug; queue 0 always exists.
        let queue = self.queues.get(queue as usize).unwrap_or_else(|| {
            warn!("Egress policy classified a bundle into out-of-range queue {queue}");
            &self.queues[0]
        });

        // The status records the queue selected and the adjacency, so the
        // decision survives a storage spill.
        let BundleStatus::ForwardPending { peer, queue: q, .. } = queue.queue_status() else {
            unreachable!("Egress queue with a non-ForwardPending target status")
        };
        let status = BundleStatus::ForwardPending {
            peer: *peer,
            queue: *q,
            next_hop,
        };

        match queue.send_to(bundle, status).await {
            Ok(_) => Ok(()),
            Err(SendError(bundle)) => Err(bundle),
        }
    }

    fn close(&self) {
        for tx in &self.queues {
            tx.close();
        }
    }
}

#[derive(Default)]
struct PeerTableInner {
    peers: HashMap<u32, Arc<Peer>>,
    // Ids minted but not yet published. Only the `Reservation` clears them,
    // so a concurrent removal cannot re-mint an id still under construction.
    reserved: HashSet<u32>,
    next: u32,
}

// The table is a spin lock: every operation is an O(1) `HashMap` access
// with no await or iteration under the lock, and the forwarding path is
// read-heavy.
pub struct PeerTable {
    inner: RwLock<PeerTableInner>,
}

impl PeerTable {
    pub fn new() -> Self {
        Self {
            inner: RwLock::new(PeerTableInner::default()),
        }
    }

    /// Mints a peer id, held against reuse by the returned [`Reservation`].
    pub fn reserve(&self) -> Reservation<'_> {
        let mut inner = self.inner.write();
        let peer_id = loop {
            inner.next = inner.next.wrapping_add(1);
            if !inner.peers.contains_key(&inner.next) && !inner.reserved.contains(&inner.next) {
                break inner.next;
            }
        };
        inner.reserved.insert(peer_id);
        Reservation {
            table: self,
            id: peer_id,
            published: false,
        }
    }

    pub async fn remove(&self, peer_id: u32) {
        let peer = self.inner.write().peers.remove(&peer_id);

        if let Some(peer) = peer {
            peer.close();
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
        let Some(peer) = self.inner.read().peers.get(&peer_id).cloned() else {
            return Err(bundle);
        };

        peer.forward(next_hop, bundle).await
    }
}

/// A reserved peer id, released by [`publish`](Self::publish) or on drop.
#[must_use = "an unused reservation releases its id immediately"]
pub struct Reservation<'a> {
    table: &'a PeerTable,
    id: u32,
    published: bool,
}

impl Reservation<'_> {
    /// The reserved peer id.
    pub fn id(&self) -> u32 {
        self.id
    }

    /// Publishes a peer under the reserved id.
    pub fn publish(mut self, peer: Arc<Peer>) {
        let mut inner = self.table.inner.write();
        inner.reserved.remove(&self.id);
        inner.peers.insert(self.id, peer);
        self.published = true;
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if !self.published {
            self.table.inner.write().reserved.remove(&self.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reservation_holds_the_id_until_dropped() {
        let table = PeerTable::new();

        let reservation = table.reserve();
        let id = reservation.id();
        assert!(
            table.inner.read().reserved.contains(&id),
            "the id is withheld from reuse while the reservation lives"
        );

        drop(reservation);
        assert!(
            !table.inner.read().reserved.contains(&id),
            "an abandoned claim releases its id"
        );
    }
}
