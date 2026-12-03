use hardy_bpv7::bpsec::Error as BpsecError;

use super::*;
use crate::{filter::ChainOutcome, services::registry::ServiceImpl};

impl Dispatcher {
    #[cfg_attr(feature = "instrument", instrument(skip(self, bundle),fields(bundle.id = %bundle.id())))]
    pub(super) async fn deliver_bundle(&self, service: Arc<Service>, bundle: Bundle) {
        let Some((mut bundle, data)) = self.load_data_or_drop(bundle).await else {
            return;
        };

        // The claim key and every park use the canonical registration EID,
        // the key `poll_service_waiting` matches on re-registration; the
        // bundle's destination can be another `Eid` variant for the same
        // endpoint and would never match.
        let service_eid = service.eid().clone();

        let seen = self.rib.table_snapshot();

        // The reaper defers an in-flight delivery, so an expired bundle is
        // resolved as the reaper would resolve it.
        if bundle.has_expired() {
            return self.drop_bundle(bundle, ReasonCode::LifetimeExpired).await;
        }

        // The delivery channel is at-least-once, so a duplicate copy must
        // lose the swap rather than produce a second delivery. Past the
        // swap the delivery cannot be recalled: the reaper defers it, and
        // the unregister sweep only touches the queued status.
        if !self
            .store
            .swap_status(
                &mut bundle,
                &BundleStatus::DeliveryAckPending {
                    service: service_eid.clone(),
                },
            )
            .await
        {
            debug!("Bundle already claimed for delivery or swept, skipping offer");
            return;
        }

        self.resolve_offer(
            OfferKind::Delivery,
            self.offer_to_service(service, service_eid, bundle, data, seen)
                .await,
        )
        .await
    }

    /// Runs strictly inside the `DeliveryAckPending` claim: every exit is an
    /// [`OfferOutcome`] the caller resolves, so the claim cannot dangle.
    async fn offer_to_service(
        &self,
        service: Arc<Service>,
        service_eid: Eid,
        mut bundle: Bundle,
        data: Bytes,
        seen: RibSnapshot,
    ) -> OfferOutcome {
        // The deferred removals apply before the Deliver chain, so the strip
        // can never delete a Rewriter's insert into a removed block's number.
        let data = self.strip_removed_blocks(&mut bundle, data);

        let (bundle, mut data) = match self.filters.run_deliver(bundle, data, &*self.key_provider) {
            ChainOutcome::Continue(bundle, data) => (bundle, data),
            ChainOutcome::Drop(bundle, reason) => {
                return OfferOutcome::Dropped(bundle, reason);
            }
        };

        let delivery_result = match &service.service {
            ServiceImpl::LowLevel(low_level) => {
                let total_len = data.len() as u64;
                low_level
                    .on_deliver(bundle.id(), bundle.expiry(), total_len, &mut data)
                    .await
            }
            ServiceImpl::Application(application) => {
                let mut payload = match self.decrypt_payload(data) {
                    Err(Bpv7Error::InvalidBPSec(BpsecError::NoKey)) => {
                        // TODO: the payload cannot be decrypted; parking for
                        // the next registration, which may bring usable keys,
                        // is a stopgap.
                        debug!("Failed to decrypt payload: No valid keys");
                        return OfferOutcome::Parked(
                            bundle,
                            BundleStatus::WaitingForService {
                                service: service_eid,
                            },
                            seen,
                        );
                    }
                    Err(e) => {
                        debug!(error = %e, "Received an invalid payload");
                        // TODO: wrap the damaged bundle in a "Junk Bundle
                        // Payload" and forward it to a 'lost+found' endpoint
                        // instead of dropping it.
                        return OfferOutcome::Dropped(
                            bundle,
                            Some(ReasonCode::BlockUnintelligible),
                        );
                    }
                    Ok(payload) => payload,
                };

                let total_len = payload.len() as u64;
                application
                    .on_deliver(
                        bundle.id(),
                        bundle.expiry(),
                        bundle.primary().flags.app_ack_requested,
                        total_len,
                        &mut payload,
                    )
                    .await
            }
        };

        if let Err(e) = delivery_result {
            debug!(error = %e, "Service delivery deferred");
            return OfferOutcome::Parked(
                bundle,
                BundleStatus::WaitingForService {
                    service: service_eid,
                },
                seen,
            );
        }

        OfferOutcome::Completed(bundle)
    }
}
