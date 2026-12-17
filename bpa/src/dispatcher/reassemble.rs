use hardy_bpv7::status_report::ReasonCode;
use trace_err::*;
use tracing::{debug, warn};

use super::{Dispatcher, ingress::Received};
use crate::{
    bundle::{Bundle, BundleMetadata, BundleStatus},
    storage::adu_reassembly::ReassemblyResult,
};

impl Dispatcher {
    pub async fn reassemble(&self, mut bundle: Bundle) {
        // The whole is materialised in memory and passes reception again
        // under the size cap, so an ADU the cap refuses is never rebuilt: each
        // of its fragments is dropped on arrival, reported as
        // `DepletedStorage`.
        let total_adu_length = bundle
            .id()
            .fragment_info
            .as_ref()
            .trace_expect("only a fragment reaches reassembly")
            .total_adu_length;
        if total_adu_length > self.max_bundle_size_wire() {
            debug!("An ADU of {total_adu_length} bytes exceeds the size cap; fragment dropped");
            return self.drop_bundle(bundle, ReasonCode::DepletedStorage).await;
        }

        let (storage_name, mut data, received_at, origin) =
            match self.store.adu_reassemble(&bundle).await {
                ReassemblyResult::NotReady => {
                    let status = BundleStatus::AduFragment {
                        source: bundle.id().source.clone(),
                        timestamp: bundle.id().timestamp.clone(),
                    };
                    // Conditional retention, like every other retention: the reaper
                    // can resolve the fragment at any await, and the retention
                    // must not resurrect a tombstone. Losing the swap means
                    // another resolver got there first.
                    if self.store.swap_status(&mut bundle, &status).await {
                        return self.store.watch_bundle(bundle).await;
                    }
                    return;
                }
                ReassemblyResult::Failed => {
                    debug!("Fragment reassembly failed for bundle {}", bundle.id());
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

        // Box::pin breaks the async cycle: process_received_bundle reaches
        // `execute_dispatch_action`, whose fragment arm is this function. The
        // cycle is never taken: reception queues a fragment for the pool,
        // and a reassembled whole is not a fragment. The whole's security
        // operations, fragment 0's over the restored payload among them, are
        // processed at reception (RFC 9172 §5.2), and the pipeline's spool
        // saves an admitted bundle fresh;
        // the pre-stored safety copy (which bridges the crash window between
        // fragment deletion and admission) is stranded in every outcome and
        // deleted below — a crash before the delete re-admits it as a
        // restart orphan, where it loses as a duplicate.
        match Box::pin(self.process_received_bundle(&mut data, metadata)).await {
            Received::Dispatched | Received::Disposed => {}
            // A reassembled ADU has no live transfer to refuse. The one
            // reachable refusal is the size cap, on a whole over the cap
            // whose ADU is under it: the refusal site logs it, and it is
            // reported as a fragment the cap drops is.
            Received::Refused => {
                warn!("Reassembled bundle refused, deleted");
                self.report_bundle_deletion(&bundle, ReasonCode::DepletedStorage)
                    .await;
            }
        }
        self.store.delete_data(&storage_name).await;
    }
}
