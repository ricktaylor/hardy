use core::{
    cmp::Ordering,
    fmt::{self, Debug, Formatter},
    hash::{Hash, Hasher},
};

use super::*;
use crate::policy::FlowControllerFactory;

/// One registered CLA: the component, what it declared, and the peers it has
/// published.
pub struct Cla {
    pub cla: Arc<dyn cla::Cla>,
    pub policy: Arc<dyn FlowControllerFactory>,
    /// Snapshotted from the factory's `ClaInit` declarations at registration.
    pub address_type: Option<ClaAddressType>,
    pub lane_count: Option<NonZeroU32>,

    pub(super) name: Arc<str>,
    /// Cancelled at unregistration; every in-flight stream of this
    /// registration races it and fails immediately.
    pub(super) cancel: CancellationToken,
    /// Keyed by the link-layer adjacency. The value pairs the peer's known
    /// node ids with its id in the `PeerTable`; an empty list is a neighbour
    /// whose EID is not yet known, with no RIB entry.
    pub(super) peers: Mutex<HashMap<ClaAddress, (Vec<NodeId>, u32)>>,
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

impl Debug for Cla {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("Cla")
            .field("name", &self.name)
            .field("peers", &self.peers)
            .finish_non_exhaustive()
    }
}

impl Cla {
    /// Returns whether `peer_id` is one of this CLA's peers: the ownership
    /// check for deferred transfer outcomes.
    pub fn owns_peer(&self, peer_id: u32) -> bool {
        self.peers.lock().values().any(|(_, id)| *id == peer_id)
    }
}
