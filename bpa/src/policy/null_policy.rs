use alloc::sync::Arc;
use core::{
    fmt::{self, Debug, Formatter},
    num::NonZeroU32,
};

use crate::{
    async_trait,
    bundle::Bundle,
    policy::{self, EgressQueue, EgressQueueSet},
};

/// A pass-through egress controller: every bundle transmits on the next
/// free lane.
pub struct FlowController {
    queue: Arc<dyn EgressQueue>,
}

// The queue is a trait object.
impl Debug for FlowController {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("FlowController").finish_non_exhaustive()
    }
}

#[async_trait]
impl policy::FlowController for FlowController {
    fn queue_for(&self) -> u32 {
        0
    }

    async fn forward(&self, _queue: u32, bundle: Bundle) {
        self.queue.forward(bundle).await
    }
}

/// The null egress policy: one total FIFO queue, no prioritisation and no
/// lane pinning.
#[derive(Debug, Default)]
pub struct FlowControllerFactory {}

impl FlowControllerFactory {
    /// Creates the null egress policy.
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl policy::FlowControllerFactory for FlowControllerFactory {
    fn queue_count(&self) -> NonZeroU32 {
        NonZeroU32::MIN
    }

    async fn new_controller(&self, queues: EgressQueueSet) -> Arc<dyn policy::FlowController> {
        // The next-free-lane directive lets a multi-lane CLA fan across its
        // idle lanes; pinning is a real policy's choice.
        Arc::new(FlowController {
            queue: queues.next_free,
        })
    }
}

#[cfg(test)]
mod tests {
    use flume::{Sender, unbounded};
    use hardy_bpv7::{builder::Builder, creation_timestamp::CreationTimestamp, parse::parse};

    use super::*;
    use crate::{
        Bytes,
        bundle::{BundleMetadata, BundleStatus},
        policy::FlowControllerFactory as _,
    };

    struct CapturingQueue {
        lane: Option<u32>,
        tx: Sender<Option<u32>>,
    }

    #[async_trait]
    impl EgressQueue for CapturingQueue {
        async fn forward(&self, _bundle: Bundle) {
            _ = self.tx.send(self.lane);
        }
    }

    #[tokio::test]
    async fn declared_lanes_are_tolerated_on_the_next_free_endpoint() {
        let (tx, rx) = unbounded();
        let queues = EgressQueueSet {
            next_free: Arc::new(CapturingQueue {
                lane: None,
                tx: tx.clone(),
            }),
            pinned: [0, 1]
                .into_iter()
                .map(|lane| {
                    (
                        lane,
                        Arc::new(CapturingQueue {
                            lane: Some(lane),
                            tx: tx.clone(),
                        }) as Arc<dyn EgressQueue>,
                    )
                })
                .collect(),
        };
        let controller = FlowControllerFactory::new().new_controller(queues).await;

        let (_, data) = Builder::new("ipn:0.1.1".parse().unwrap(), "ipn:0.2.1".parse().unwrap())
            .with_payload(b"x".as_slice().into())
            .build(CreationTimestamp::now())
            .unwrap();
        let parsed = parse(Bytes::from(data)).unwrap();
        let record = Bundle {
            bpv7: parsed.bundle,
            metadata: BundleMetadata::originated(),
            status: BundleStatus::New,
        };

        controller.forward(1, record).await;
        assert_eq!(
            rx.recv().expect("an endpoint received the bundle"),
            None,
            "transmitted with the next-free-lane directive"
        );
        assert!(rx.is_empty(), "no pinned endpoint received anything");
    }
}
