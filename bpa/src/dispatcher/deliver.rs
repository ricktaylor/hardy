use hardy_bpv7::{editor::Chunk, status_report::ReasonCode};

use super::{
    output::{LoadedBundle, pull_headers, pull_whole},
    *,
};
use crate::{
    rebuilt_headers::RebuiltHeaders,
    services::registry::{Service, ServiceImpl},
};

impl Dispatcher {
    #[cfg_attr(feature = "instrument", instrument(skip(self, bundle),fields(bundle.id = %bundle.id())))]
    pub(super) async fn deliver_bundle(&self, service: Arc<Service>, bundle: bundle::Bundle) {
        // Open the stored bundle and hold it until its headers are resident:
        // what the service receives streams on from the store.
        let Some((mut bundle, stream)) = self.load_stream_or_drop(bundle).await else {
            return;
        };
        let loaded = pull_headers(&bundle.bpv7, stream, self.filters.deliver.peek).await;

        // The claim key and every park in the offer use the canonical
        // registration EID stored at construction — the exact key
        // `poll_service_waiting` matches on re-registration. The bundle's
        // own destination can be a different Eid variant for the same
        // endpoint (e.g. LegacyIpn vs Ipn) and would never match.
        let service_eid = service.eid().clone();

        // Snapshot the routing table before the claim: the parks in the
        // offer re-check it to close the park-vs-poll window (see
        // retain_bundle).
        let seen = self.rib.table_snapshot();

        // Delivery commits at the claim below — the reaper defers an
        // in-flight delivery — so never commence one for a bundle that has
        // already expired: resolve it as the reaper would.
        if bundle.has_expired() {
            return self.drop_bundle(bundle, ReasonCode::LifetimeExpired).await;
        }

        // Claim the bundle out of its delivery queue before offering it.
        // The claim must be a conditional swap: the delivery channel is
        // at-least-once, so a duplicate copy recovered by the storage
        // poller must lose here rather than produce a second delivery. The
        // new status also marks the point past which the delivery cannot be
        // recalled: the reaper defers it, and the unregister sweep only
        // touches the queued status.
        if !self
            .store
            .swap_status(
                &mut bundle,
                &bundle::BundleStatus::DeliveryAckPending {
                    service: service_eid.clone(),
                },
            )
            .await
        {
            debug!("Bundle already claimed for delivery or swept, skipping offer");
            return;
        }

        // Claim-to-resolution is one expression: the offer's outcome is the
        // claim's resolution.
        self.resolve_offer(
            OfferKind::Delivery,
            self.offer_to_service(service, service_eid, bundle, loaded, seen)
                .await,
        )
        .await
    }

    /// Offer a claimed bundle to its service. Runs strictly inside the
    /// `DeliveryAckPending` claim: every exit is an [`OfferOutcome`] the
    /// caller resolves, so the claim cannot dangle. The record keeps the
    /// stored bundle's block index throughout: a rebuild is the attempt's
    /// alone.
    async fn offer_to_service(
        &self,
        service: Arc<Service>,
        service_eid: Eid,
        bundle: bundle::Bundle,
        mut loaded: LoadedBundle,
        seen: routing::RibSnapshot,
    ) -> OfferOutcome {
        let delivery_result = match &service.service {
            ServiceImpl::LowLevel(svc) => {
                // A raw service receives the bundle: the rebuilt header region
                // when a Deliver Rewriter edited, else the stored bundle as
                // loaded, the payload streaming on from the store either way.
                let chunks = match self.run_deliver_stages(&bundle, &loaded.resident) {
                    Ok(chunks) => chunks,
                    Err(reason) => return OfferOutcome::Dropped(bundle, reason),
                };
                match chunks {
                    Some(chunks) => {
                        let head = loaded.resident.clone();
                        let mut stream = RebuiltHeaders::new(chunks, &head, &mut loaded);
                        let total_len = stream.total_len(bundle.bpv7.encoded_len());
                        svc.on_deliver(bundle.id(), bundle.expiry(), total_len, &mut stream)
                            .await
                    }
                    None => {
                        let total_len = bundle.bpv7.encoded_len();
                        svc.on_deliver(bundle.id(), bundle.expiry(), total_len, &mut loaded)
                            .await
                    }
                }
            }
            ServiceImpl::Application(app) => {
                // An Application receives the payload alone, taken whole from
                // the stored bundle. The Deliver stages run for their verdict:
                // a Rewriter edits neither the payload nor its protection.
                let data = pull_whole(loaded).await;
                if let Err(reason) = self.run_deliver_stages(&bundle, &data) {
                    return OfferOutcome::Dropped(bundle, reason);
                }

                // The payload as stored. Its security operations were the
                // destination's to accept at ingress (RFC 9172 §1.4), where
                // this node decrypted it into the store or refused the
                // bundle, and origination refuses a security block for a
                // destination here. One still under a BCB is a record an
                // older build stored, or one ingress forwarded that a later
                // dispatch delivers here: dropped, as the admission checks
                // drop a bundle its destination cannot accept. The record's
                // block index and its bytes were validated at ingress, so a
                // disagreement between them is a BPA bug or storage
                // corruption, and fatal.
                let block = bundle
                    .bpv7
                    .blocks
                    .get(&1)
                    .trace_expect("A stored bundle has no payload block");
                if block.bcb.is_some() {
                    debug!("Payload still encrypted at delivery; dropped");
                    return OfferOutcome::Dropped(bundle, Some(ReasonCode::BlockUnsupported));
                }
                let mut payload = data.slice_ref(
                    block
                        .payload(&data)
                        .trace_expect("A stored bundle's payload extent exceeds its bytes"),
                );

                // The whole payload is in hand, so it travels as a single
                // Final segment.
                let total_len = payload.len() as u64;
                app.on_deliver(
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
            debug!("Service delivery deferred: {e}");
            // Park under the registration EID for the next registration; the
            // park re-checks the routing snapshot, so a service that
            // (re-)registered while this delivery was in flight re-dispatches
            // the bundle instead of stranding it (see retain_bundle).
            return OfferOutcome::Retained(
                bundle,
                bundle::BundleStatus::WaitingForService {
                    service: service_eid,
                },
                seen,
            );
        }

        OfferOutcome::Completed(bundle)
    }

    /// Runs the Deliver stages on one editor over the record's block index and
    /// `data`, the stored bundle's resident bytes: the Rewriters, then the
    /// Verifiers over the editor's edits.
    ///
    /// Returns the rebuild's chunks when a Rewriter edited, or `Err` with the
    /// dropping Verifier's reason. With no Rewriters and no Verifiers no
    /// editor is built. A failed rebuild is fatal: the bytes were validated at
    /// ingress and every edit was checked when it was staged.
    fn run_deliver_stages(
        &self,
        bundle: &bundle::Bundle,
        data: &[u8],
    ) -> Result<Option<Vec<Chunk>>, Option<ReasonCode>> {
        if !self.filters.has_deliver_rewriters() && !self.filters.has_deliver_verifiers() {
            return Ok(None);
        }
        let keys = filter::output_keys(&bundle.bpv7, data, &*self.key_provider);
        let mut editor = Editor::new(&bundle.bpv7, data);
        let edited = self
            .filters
            .run_deliver(&mut editor, &bundle.metadata, &*keys);
        if let Some(reason) = self
            .filters
            .verify_deliver(&editor, data, &bundle.metadata, &*keys)
        {
            return Err(reason);
        }
        Ok(edited.then(|| {
            editor
                .rebuild()
                .trace_expect("The delivery rewrite failed to rebuild the bundle")
        }))
    }
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "rfc9173")]
    use hardy_bpv7::{
        bundle::Id,
        eid::{IpnNodeId, NodeId},
        status_report::AdministrativeRecord,
    };

    use super::*;
    #[cfg(feature = "rfc9173")]
    use crate::{
        bpa::{Bpa, BpaRegistration},
        bundle::Origin,
        dispatcher::tests::encrypted_payload_to,
        node_ids::NodeIds,
        storage::{
            BundleMemStorage, BundleStorage, MetadataMemStorage, MetadataStorage, RecoveryResponse,
            Result as StorageResult,
        },
        stream::{Receiver, Segment, Sender, buffer_stream},
    };

    // Bundle storage that hands each deleted bundle's bytes to a receiver.
    #[cfg(feature = "rfc9173")]
    struct DeletingStore {
        inner: BundleMemStorage,
        deleted_tx: flume::Sender<Bytes>,
    }

    #[cfg(feature = "rfc9173")]
    impl DeletingStore {
        fn new() -> (Arc<Self>, flume::Receiver<Bytes>) {
            let (deleted_tx, deleted_rx) = flume::unbounded();
            (
                Arc::new(Self {
                    inner: BundleMemStorage::new(None, None),
                    deleted_tx,
                }),
                deleted_rx,
            )
        }
    }

    #[cfg(feature = "rfc9173")]
    #[async_trait]
    impl BundleStorage for DeletingStore {
        async fn recover(&self, stream: &dyn Sender<RecoveryResponse>) -> StorageResult<()> {
            self.inner.recover(stream).await
        }

        async fn load(&self, storage_name: &str) -> StorageResult<Option<Bytes>> {
            self.inner.load(storage_name).await
        }

        async fn save(&self, data: Bytes) -> StorageResult<Arc<str>> {
            self.inner.save(data).await
        }

        async fn delete(&self, storage_name: &str) -> StorageResult<()> {
            if let Some(data) = self.inner.load(storage_name).await? {
                let _ = self.deleted_tx.send(data);
            }
            self.inner.delete(storage_name).await
        }
    }

    // An application that hands each delivered payload to a receiver. It
    // keeps its sink: dropping the sink unregisters the application.
    #[cfg(feature = "rfc9173")]
    struct RecordingApp {
        sink: hardy_async::sync::spin::Once<Box<dyn services::ApplicationSink>>,
        delivered_tx: flume::Sender<Bytes>,
    }

    #[cfg(feature = "rfc9173")]
    #[async_trait]
    impl services::Application for RecordingApp {
        async fn on_register(&self, _source: &Eid, sink: Box<dyn services::ApplicationSink>) {
            self.sink.call_once(|| sink);
        }

        async fn on_unregister(&self) {}

        async fn on_deliver(
            &self,
            _bundle_id: &Id,
            _expiry: time::OffsetDateTime,
            _ack_requested: bool,
            total_len: u64,
            stream: &mut dyn Receiver<Segment>,
        ) -> services::Result<()> {
            let payload = buffer_stream(stream, total_len).await?;
            let _ = self.delivered_tx.send(payload);
            Ok(())
        }

        async fn on_status_notify(
            &self,
            _bundle_id: &Id,
            _from: &Eid,
            _kind: services::StatusNotify,
            _reason: ReasonCode,
            _timestamp: Option<time::OffsetDateTime>,
        ) {
        }
    }

    // A stored record whose payload is still under a BCB, as an older build
    // stored it or as ingress forwarded it before a later dispatch delivers
    // it here, is neither handed to the application as ciphertext nor held
    // for a key: it is dropped as `BlockUnsupported`, and the deletion is
    // reported.
    #[cfg(feature = "rfc9173")]
    #[tokio::test]
    async fn a_payload_still_encrypted_at_delivery_is_dropped_unsupported() {
        let (bpv7, data) = encrypted_payload_to("ipn:0.1.9");
        let metadata_store = Arc::new(MetadataMemStorage::new(None));
        let (bundle_store, deleted_rx) = DeletingStore::new();
        let node_ids = NodeIds::try_from(
            [NodeId::Ipn(IpnNodeId {
                allocator_id: 0,
                node_number: 1,
            })]
            .as_slice(),
        )
        .unwrap();
        let bpa = Bpa::builder()
            .node_ids(node_ids)
            .metadata_storage(metadata_store.clone())
            .bundle_storage(bundle_store.clone())
            .status_reports(true)
            .build()
            .await
            .unwrap();
        bpa.start(false).await;

        // The record, retained for service 9 as stored.
        let storage_name = bundle_store.save(data.clone()).await.unwrap();
        let mut record = bundle::Bundle::new(
            bpv7,
            bundle::BundleMetadata::new(time::OffsetDateTime::now_utc(), Origin::Recovered),
        );
        record.metadata.storage_name = Some(storage_name);
        record.status = bundle::BundleStatus::WaitingForService {
            service: "ipn:0.1.9".parse().unwrap(),
        };
        assert!(metadata_store.insert(&record).await.unwrap());

        // Registration polls the retained record and offers it.
        let (delivered_tx, delivered_rx) = flume::unbounded();
        bpa.register_application(
            hardy_bpv7::eid::Service::Ipn(9),
            Arc::new(RecordingApp {
                sink: hardy_async::sync::spin::Once::new(),
                delivered_tx,
            }),
        )
        .await
        .unwrap();

        // The timeouts only bound a regression.
        let deleted =
            tokio::time::timeout(core::time::Duration::from_secs(5), deleted_rx.recv_async())
                .await
                .expect("the record is deleted")
                .expect("the store is open");
        assert_eq!(deleted, data, "the encrypted record is deleted");

        // The first delivery is the deletion report, not the ciphertext.
        let delivered = tokio::time::timeout(
            core::time::Duration::from_secs(5),
            delivered_rx.recv_async(),
        )
        .await
        .expect("the deletion is reported to the application")
        .expect("the application is registered");
        let AdministrativeRecord::BundleStatusReport(status) =
            hardy_cbor::decode::parse(&delivered).expect("the first delivery is the report");
        assert!(status.deleted.is_some(), "deletion asserted");
        assert_eq!(status.reason, ReasonCode::BlockUnsupported);
        bpa.shutdown().await;
    }
}
