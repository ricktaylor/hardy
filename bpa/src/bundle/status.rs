use hardy_bpv7::{creation_timestamp::CreationTimestamp, eid::Eid};

/// A bundle's position in the dispatch, forward and deliver lifecycle.
///
/// Persisted so processing resumes after a restart, but never through
/// serde: backends keep it in typed columns of their own and re-impose it
/// through [`StoredBundle::into_bundle`](super::StoredBundle::into_bundle).
#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub enum BundleStatus {
    /// Freshly received, not yet processed.
    #[default]
    New,
    /// Queued for dispatch. The dispatch consumer claims the bundle to
    /// [`Dispatching`](Self::Dispatching) on dequeue, and the storage poller
    /// recovers only this status, so an in-flight bundle is never re-queued.
    DispatchPending,
    /// A routing decision in flight, whose outcome moves the bundle on at
    /// once.
    Dispatching,
    /// Queued for forwarding to a CLA peer.
    ForwardPending {
        /// The CLA peer the bundle is queued for.
        peer: u32,
        /// The policy queue within the peer's egress queues. Queue 0 always
        /// exists.
        queue: u32,
        /// The adjacency EID the routing decision resolved: part of the
        /// queue-assignment record, not its identity (see
        /// [`same_queue`](Self::same_queue)).
        next_hop: Eid,
    },
    /// Offered to a CLA that owns the transfer, until it reports the
    /// outcome or the peer is removed. The reaper defers expiry: the
    /// transfer cannot be recalled from the wire.
    ForwardAckPending {
        /// The CLA peer the transfer was accepted for.
        peer: u32,
    },
    /// Queued in a local service's delivery channel, swept to
    /// [`WaitingForService`](Self::WaitingForService) when the service
    /// unregisters or the BPA restarts.
    DeliverPending {
        /// The canonical registration EID of the service.
        service: Eid,
    },
    /// Offered to a local service through `on_deliver`. No poller recovers
    /// this status: every delivery exit resolves it, and a restart re-parks
    /// it as [`WaitingForService`](Self::WaitingForService).
    DeliveryAckPending {
        /// The canonical registration EID of the service.
        service: Eid,
    },
    /// A fragment awaiting reassembly.
    AduFragment {
        /// The source of the unfragmented bundle.
        source: Eid,
        /// The creation timestamp of the unfragmented bundle.
        timestamp: CreationTimestamp,
    },
    /// Waiting for a forwarding opportunity.
    Waiting,
    /// Parked until a service registers for the endpoint, which the
    /// registration-time poll recovers.
    WaitingForService {
        /// The canonical registration EID of the awaited service.
        service: Eid,
    },
}

impl BundleStatus {
    /// Returns `true` if the expiry reaper defers a bundle in this status: an
    /// in-flight hand-off cannot be recalled, so expiring it would report a
    /// deletion that did not happen. Exhaustive, so a new status chooses a
    /// side.
    pub(crate) fn defers_expiry(&self) -> bool {
        match self {
            Self::ForwardAckPending { .. } | Self::DeliveryAckPending { .. } => true,
            Self::New
            | Self::DispatchPending
            | Self::Dispatching
            | Self::ForwardPending { .. }
            | Self::DeliverPending { .. }
            | Self::AduFragment { .. }
            | Self::Waiting
            | Self::WaitingForService { .. } => false,
        }
    }

    /// Returns `true` if two statuses name the same queue, ignoring the
    /// per-bundle routing payload of [`ForwardPending`](Self::ForwardPending):
    /// the relation the storage channels recover queued bundles by, while the
    /// conditional status swaps keep full equality.
    pub fn same_queue(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::ForwardPending {
                    peer: a, queue: b, ..
                },
                Self::ForwardPending {
                    peer: x, queue: y, ..
                },
            ) => a == x && b == y,
            _ => self == other,
        }
    }
}
