use hardy_bpv7::{bpsec::Error as BpsecError, status_report::AdministrativeRecord};
use hardy_cbor::decode::parse_exact;

use super::*;
use crate::services::StatusNotify;

impl Dispatcher {
    #[cfg_attr(feature = "instrument", instrument(skip_all,fields(bundle.id = %bundle.id())))]
    pub(super) async fn administrative_bundle(&self, bundle: Bundle) {
        metrics::counter!("bpa.admin_record.received").increment(1);

        if !bundle.primary().flags.is_admin_record {
            debug!(
                "Received a bundle for an administrative endpoint that is not marked as an administrative record"
            );
            metrics::counter!("bpa.admin_record.unknown").increment(1);
            return self
                .drop_bundle(bundle, ReasonCode::BlockUnintelligible)
                .await;
        }

        let Some((mut bundle, data)) = self.load_data_or_drop(bundle).await else {
            return;
        };

        let data = match self.decrypt_payload(data) {
            Err(Bpv7Error::InvalidBPSec(BpsecError::NoKey)) => {
                // TODO: the payload cannot be decrypted; parking in Waiting,
                // so that each routing event retries the decrypt, is a
                // stopgap.
                if self
                    .store
                    .swap_status(&mut bundle, &BundleStatus::Waiting)
                    .await
                {
                    return self.store.watch_bundle(bundle).await;
                }
                return;
            }
            Err(e) => {
                debug!(error = %e, "Received an invalid administrative record");
                return self
                    .drop_bundle(bundle, ReasonCode::BlockUnintelligible)
                    .await;
            }
            Ok(data) => data,
        };

        // Trailing bytes after the record are a smuggling vector.
        match parse_exact(data.as_ref()) {
            Err(e) => {
                debug!(error = %e, "Failed to parse administrative record");
                metrics::counter!("bpa.admin_record.unknown").increment(1);
                self.drop_bundle(bundle, ReasonCode::BlockUnintelligible)
                    .await
            }
            Ok(AdministrativeRecord::BundleStatusReport(report)) => {
                debug!(?report, "Received administrative record");

                let assertions = [
                    (report.received, StatusNotify::Received, "reception"),
                    (report.forwarded, StatusNotify::Forwarded, "forwarding"),
                    (report.delivered, StatusNotify::Delivered, "delivery"),
                    (report.deleted, StatusNotify::Deleted, "deletion"),
                ];
                for (assertion, _, label) in &assertions {
                    if assertion.is_some() {
                        metrics::counter!("bpa.status_report.received", "type" => *label)
                            .increment(1);
                    }
                }

                if let Some(service) = self.rib.find_service(&report.bundle_id.source) {
                    for (assertion, kind, _) in assertions {
                        if let Some(assertion) = assertion {
                            service
                                .on_status_notify(
                                    &report.bundle_id,
                                    &bundle.id().source,
                                    kind,
                                    report.reason,
                                    assertion.0,
                                )
                                .await;
                        }
                    }

                    // Not `drop_bundle`: a relayed report is not a dropped
                    // bundle.
                    self.delete_bundle(bundle).await;
                } else {
                    // The park key is the canonical registration EID, the key
                    // `poll_service_waiting` matches on registration.
                    let service = self
                        .node_ids
                        .local_service_eid(&report.bundle_id.source)
                        .unwrap_or_else(|| report.bundle_id.source.clone());
                    let desired = BundleStatus::WaitingForService { service };

                    if self.store.swap_status(&mut bundle, &desired).await {
                        self.store.watch_bundle(bundle).await;
                    }
                }
            }
        }
    }
}
