use tracing::{debug, warn};

use super::{Dispatcher, ingress::Received};
use crate::{
    bundle::{Bundle, BundleMetadata, BundleStatus},
    storage::adu_reassembly::ReassemblyResult,
};

impl Dispatcher {
    pub async fn reassemble(&self, mut bundle: Bundle) {
        let (storage_name, mut data, received_at, origin) =
            match self.store.adu_reassemble(&bundle).await {
                ReassemblyResult::NotReady => {
                    let status = BundleStatus::AduFragment {
                        source: bundle.id().source.clone(),
                        timestamp: bundle.id().timestamp.clone(),
                    };
                    // The park must not resurrect a tombstone.
                    if self.store.swap_status(&mut bundle, &status).await {
                        return self.store.watch_bundle(bundle).await;
                    }
                    return;
                }
                ReassemblyResult::Failed => {
                    debug!(bundle_id = %bundle.id(), "Fragment reassembly failed");
                    return;
                }
                ReassemblyResult::Done {
                    storage_name,
                    data,
                    received_at,
                    origin,
                } => (storage_name, data, received_at, origin),
            };

        metrics::counter!("bpa.bundle.reassembled").increment(1);

        let metadata = BundleMetadata::new(received_at, origin);

        // `Box::pin` breaks the async cycle through `execute_dispatch_action`'s
        // Deliver-fragment arm; a reassembled whole cannot be a fragment
        // again. The spool saves an admitted bundle fresh, so the pre-stored
        // copy is deleted below in every outcome.
        match Box::pin(self.process_received_bundle(&mut data, metadata)).await {
            Received::Dispatched | Received::Disposed => {}
            Received::Refused => {
                warn!("Reassembled bundle refused, deleted");
            }
        }
        self.store.delete_data(&storage_name).await;
    }
}
