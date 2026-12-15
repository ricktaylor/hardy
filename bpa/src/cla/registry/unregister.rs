use alloc::sync::Arc;
use core::mem::take;

use tracing::info;

use super::{Cla, ClaRegistry, PeerMap};

impl ClaRegistry {
    pub async fn shutdown(&self) {
        let clas = self.clas.lock().drain().map(|(_, v)| v).collect::<Vec<_>>();

        if !clas.is_empty() {
            metrics::gauge!("bpa.cla.registered").decrement(clas.len() as f64);
        }

        let mut peers_by_cla = Vec::with_capacity(clas.len());
        for cla in clas {
            let peers = self.stop_cla(&cla).await;
            // A closed queue still drains its buffer to the egress queue
            // poller. The reset makes that poller's claim on each queued
            // bundle fail. A bundle claimed before the reset is offered to
            // the stopping CLA, and that claim resolves it.
            for (_, peer_id) in peers.values() {
                self.store.reset_peer_queue(*peer_id).await;
            }
            peers_by_cla.push((cla, peers));
        }

        // A transfer still in its CLA's `forward` must resolve its claim
        // before `withdraw_peers` sweeps `ForwardAckPending` to `Waiting`.
        // Otherwise its `Sent` loses to the sweep and a restart offers the
        // bundle again.
        self.tasks.shutdown().await;

        for (cla, peers) in peers_by_cla {
            self.withdraw_peers(&cla, peers).await;
        }
    }

    pub(super) async fn unregister(&self, cla: Arc<Cla>) {
        let cla = self.clas.lock().remove(&*cla.name);

        if let Some(cla) = cla {
            metrics::gauge!("bpa.cla.registered").decrement(1.0);
            self.unregister_cla(cla).await;
        }
    }

    async fn unregister_cla(&self, cla: Arc<Cla>) {
        let peers = self.stop_cla(&cla).await;
        self.withdraw_peers(&cla, peers).await;
    }

    /// Stops `cla` and closes its peers' egress queues, leaving their RIB
    /// entries for `withdraw_peers`.
    async fn stop_cla(&self, cla: &Cla) -> PeerMap {
        // Every in-flight stream of this registration fails at once.
        cla.cancel.cancel();

        cla.cla.on_unregister().await;

        if let Some(address_type) = cla.address_type {
            self.rib.remove_address_type(&address_type);
        }

        let peers = take(&mut *cla.peers.lock());
        for (_, peer_id) in peers.values() {
            self.peers.remove(*peer_id).await;
        }
        peers
    }

    /// Removes the RIB entries of the peers `stop_cla` returned.
    ///
    /// Must run after `stop_cla` (mirrors `remove_peer`): the
    /// `ForwardPending`/`ForwardAckPending` sweeps inside `remove_forward`
    /// need closed queues. A send that lands after the close bounces and is
    /// parked back to `Waiting` by its caller.
    async fn withdraw_peers(&self, cla: &Cla, peers: PeerMap) {
        for (_, (node_ids, peer_id)) in peers {
            for node_id in node_ids {
                self.rib.remove_forward(node_id, peer_id).await;
                metrics::gauge!("bpa.fib.entries", "cla" => cla.name.clone()).decrement(1.0);
            }
        }

        info!("Unregistered CLA: {}", cla.name);
    }
}
