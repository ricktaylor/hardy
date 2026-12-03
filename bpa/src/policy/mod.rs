use core::{
    fmt::{self, Debug, Formatter},
    num::NonZeroU32,
};

use crate::{Arc, HashMap, async_trait, bundle::Bundle};

/// The null egress policy: a single FIFO queue with no prioritisation.
pub mod null_policy;

// #[cfg(feature = "htb_policy")]
// pub mod htb_policy;

// #[cfg(feature = "tbf_policy")]
// pub mod tbf_policy;

/// Controls the egress of bundles through one CLA under a policy: assigns
/// every bundle to one of the policy's queues and forwards from them.
///
/// One instance serves one peer, so per-peer scheduler state lives in it.
#[async_trait]
pub trait FlowController: Send + Sync {
    /// Returns the policy queue the next bundle is assigned to, an index in
    /// `0..queue_count()`; the caller clamps an out-of-range index to 0.
    fn queue_for(&self) -> u32;

    /// Forwards a bundle from the policy queue `queue`.
    async fn forward(&self, queue: u32, bundle: Bundle);
}

/// An egress policy for a CLA: how outgoing bundles are classified into
/// queues, prioritised and scheduled.
#[async_trait]
pub trait FlowControllerFactory: Send + Sync {
    /// Returns the number of egress queues the policy manages. Only index 0
    /// is guaranteed to exist: it is the clamp target for an out-of-range
    /// assignment.
    fn queue_count(&self) -> NonZeroU32;

    /// Creates the [`FlowController`] that applies this policy to one CLA,
    /// transmitting through `queues`.
    async fn new_controller(&self, queues: EgressQueueSet) -> Arc<dyn FlowController>;
}

/// The queue feeding one lane directive, from which a CLA pulls bundles for
/// transmission: pinned to a declared lane, or the next free lane.
#[async_trait]
pub trait EgressQueue: Send + Sync {
    /// Enqueues a bundle for transmission under this queue's lane directive.
    async fn forward(&self, bundle: Bundle);
}

/// The egress queues handed to a policy at controller construction, one per
/// lane directive. The non-optional `next_free` is the contract that every
/// policy has somewhere to transmit without lane pinning.
pub struct EgressQueueSet {
    /// The next-free-lane queue.
    pub next_free: Arc<dyn EgressQueue>,
    /// The pinned per-lane queues, keyed by declared lane index.
    pub pinned: HashMap<u32, Arc<dyn EgressQueue>>,
}

// The queues are trait objects, so the set shows which lanes are pinned.
impl Debug for EgressQueueSet {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let mut lanes: Vec<_> = self.pinned.keys().collect();
        lanes.sort_unstable();
        f.debug_struct("EgressQueueSet")
            .field("pinned", &lanes)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NullQueue;

    #[async_trait]
    impl EgressQueue for NullQueue {
        async fn forward(&self, _bundle: Bundle) {}
    }

    #[tokio::test]
    async fn null_policy_is_one_total_queue() {
        let policy = null_policy::FlowControllerFactory::new();
        assert_eq!(policy.queue_count().get(), 1);

        let queues = EgressQueueSet {
            next_free: Arc::new(NullQueue),
            pinned: HashMap::new(),
        };
        let controller = policy.new_controller(queues).await;
        let queue = controller.queue_for();
        assert_eq!(queue, 0);
        assert!(queue < policy.queue_count().get());
    }
}
