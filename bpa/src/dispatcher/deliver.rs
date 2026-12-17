use hardy_bpv7::{editor::Chunk, status_report::ReasonCode};

use super::{
    output::{LoadedBundle, PayloadReceiver, pull_headers},
    *,
};
use crate::{
    filter::Verdict,
    keys::derive_keys,
    rebuilt_headers::RebuiltHeaders,
    services::registry::{Service, ServiceImpl},
};

impl Dispatcher {
    #[cfg_attr(feature = "instrument", instrument(skip(self, bundle),fields(bundle.id = %bundle.id())))]
    pub(super) async fn deliver_bundle(&self, service: Arc<Service>, mut bundle: bundle::Bundle) {
        // Once the service begins unregistering, the unregister sweep resolves
        // the queued bundles, and the endpoint's next registration may have
        // queued one again under the same status, so no copy is claimed here.
        if service.cancel.is_cancelled() {
            debug!("Service unregistering, leaving the queued copy to the sweep");
            return;
        }

        // The claim key and every retention in the offer use the canonical
        // registration EID stored at construction — the exact key
        // `poll_service_waiting` matches on re-registration. The bundle's
        // own destination can be a different Eid variant for the same
        // endpoint (e.g. LegacyIpn vs Ipn) and would never match.
        let service_eid = service.eid().clone();

        // Snapshot the routing table before the claim: the retentions in the
        // offer re-check it to close the retain-vs-poll window (see
        // retain_bundle).
        let seen = self.rib.table_snapshot();

        // Delivery commits at the claim, which the reaper defers, so a bundle
        // that has already expired is resolved as the reaper would resolve it.
        if bundle.has_expired() {
            return self.drop_bundle(bundle, ReasonCode::LifetimeExpired).await;
        }

        if !self.claim_delivery(&mut bundle, &service_eid).await {
            debug!("Bundle already claimed for delivery or swept, skipping offer");
            return;
        }

        // Every exit after the claim resolves it: a load that finds the data
        // missing, or the bundle expired meanwhile, drops it, and the offer's
        // outcome is the claim's resolution.
        let Some((bundle, loaded)) = self
            .load_claimed_delivery(&service, &service_eid, bundle, &seen)
            .await
        else {
            return;
        };
        self.resolve_offer(
            OfferKind::Delivery,
            self.offer_to_service(service, service_eid, bundle, loaded, seen)
                .await,
        )
        .await
    }

    /// Claims the bundle out of its delivery queue, returning `false` when
    /// another copy or a sweep has it.
    ///
    /// The claim is a conditional swap, before the load: the delivery channel
    /// is at-least-once, so a duplicate copy loses here at the cost of one
    /// metadata compare-and-swap. Past the claim the delivery cannot be
    /// recalled: the reaper defers it, and the unregister sweep only touches
    /// the queued status.
    async fn claim_delivery(&self, bundle: &mut bundle::Bundle, service_eid: &Eid) -> bool {
        let status = bundle::BundleStatus::DeliveryAckPending {
            service: service_eid.clone(),
        };
        self.store.swap_status(bundle, &status).await
    }

    /// Loads a claimed bundle until its headers are resident, the rest
    /// streaming on from the store, and confirms the service is still
    /// registered.
    ///
    /// Returns `None` when the load dropped the bundle, or when the service is
    /// unregistering, the bundle then retained for its next registration. The
    /// unregister sweep never moves this claim, so a service that began
    /// unregistering during the load shows only through its cancellation;
    /// offered anyway, an in-process service could see `on_deliver` after
    /// `on_unregister`. The window between the claim and `on_deliver` stays
    /// open.
    async fn load_claimed_delivery(
        &self,
        service: &Service,
        service_eid: &Eid,
        bundle: bundle::Bundle,
        seen: &routing::RibSnapshot,
    ) -> Option<(bundle::Bundle, LoadedBundle)> {
        let (bundle, stream) = self.load_or_drop(bundle).await?;
        let loaded_bundle = pull_headers(&bundle.bpv7, stream, self.filters.deliver.peek).await;
        if service.cancel.is_cancelled() {
            debug!("Service unregistered during the load, retaining the bundle");
            let status = bundle::BundleStatus::WaitingForService {
                service: service_eid.clone(),
            };
            self.retain_bundle(bundle, status, seen).await;
            return None;
        }
        Some((bundle, loaded_bundle))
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
                // An Application receives the payload alone, so the Deliver
                // stages run on the held headers and peek only for a verdict:
                // a Rewriter edits neither the payload nor its protection.
                if let Err(reason) = self.run_deliver_stages(&bundle, &loaded.resident) {
                    return OfferOutcome::Dropped(bundle, reason);
                }

                // Ingress decrypted the payload into the store or refused the
                // bundle (RFC 9172 §1.4), and origination refuses a security
                // block for a destination here, so one still under a BCB, a
                // record an older build stored or one ingress forwarded that
                // a later dispatch delivers here, is dropped.
                let block = bundle
                    .bpv7
                    .blocks
                    .get(&1)
                    .trace_expect("a stored bundle has a payload block");
                if block.bcb.is_some() {
                    debug!("Payload still encrypted at delivery; dropped");
                    return OfferOutcome::Dropped(bundle, Some(ReasonCode::BlockUnsupported));
                }

                // Announced at its stored data length, the ADU's, known
                // before the first byte.
                let mut stream = PayloadReceiver::new(&bundle.bpv7, loaded);
                let total_len = stream.total_len();
                app.on_deliver(
                    bundle.id(),
                    bundle.expiry(),
                    bundle.primary().flags.app_ack_requested,
                    total_len,
                    &mut stream,
                )
                .await
            }
        };

        if let Err(e) = delivery_result {
            debug!("Service delivery deferred: {e}");
            // Retain under the registration EID for the next registration; the
            // retention re-checks the routing snapshot, so a service that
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
        let keys = derive_keys(&bundle.bpv7, data, &*self.key_provider);
        let mut editor = Editor::new(&bundle.bpv7, data);
        self.filters
            .rewrite_deliver(&mut editor, &bundle.metadata, &*keys);
        if let Verdict::Drop(reason) =
            self.filters
                .verify_deliver(&editor, data, &bundle.metadata, &*keys)
        {
            return Err(reason);
        }
        Ok(editor.is_modified().then(|| {
            editor
                .rebuild()
                .trace_expect("the delivery rewrite rebuilds the bundle")
        }))
    }
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "rfc9173")]
    use core::time::Duration;

    #[cfg(feature = "rfc9173")]
    use flume::unbounded;
    // Aliased: `Sender` and `Receiver` are the BPA's stream traits.
    use flume::{Receiver as FlumeReceiver, Sender as FlumeSender, bounded};
    #[cfg(feature = "rfc9173")]
    use hardy_async::sync::spin::Once;
    // Aliased: `super::*` brings in the registry's `Service`, so bpv7's
    // service number is `ServiceId`, and the `services::Service` trait stays
    // qualified.
    use hardy_bpv7::{bundle::Id, eid::Service as ServiceId};
    #[cfg(feature = "rfc9173")]
    use hardy_bpv7::{
        eid::{IpnNodeId, NodeId},
        status_report::AdministrativeRecord,
    };
    #[cfg(feature = "rfc9173")]
    use hardy_cbor::decode::parse;
    use time::OffsetDateTime;
    #[cfg(feature = "rfc9173")]
    use tokio::time::timeout;

    use super::*;
    #[cfg(feature = "rfc9173")]
    use crate::{
        bpa::{Bpa, BpaRegistration},
        bundle::Origin,
        dispatcher::tests::encrypted_payload_to,
        node_ids::NodeIds,
        storage::{BundleMemStorage, RecoveryResponse, Result as StorageResult},
        stream::{Sender, buffer_stream},
    };
    use crate::{
        dispatcher::tests::{
            CountingBundleStorage, bundle_data, deletion_reasons, reporting_dispatcher, seed,
        },
        lanes::Lanes,
        storage::{BundleStorage, MetadataMemStorage, MetadataStorage},
        stream::{Receiver, Segment},
    };

    // Bundle storage that hands each deleted bundle's bytes to a receiver.
    #[cfg(feature = "rfc9173")]
    struct DeletingStore {
        inner: BundleMemStorage,
        deleted_tx: FlumeSender<Bytes>,
    }

    #[cfg(feature = "rfc9173")]
    impl DeletingStore {
        fn new() -> (Arc<Self>, FlumeReceiver<Bytes>) {
            let (deleted_tx, deleted_rx) = unbounded();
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
        sink: Once<Box<dyn services::ApplicationSink>>,
        delivered_tx: FlumeSender<Bytes>,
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
            _expiry: OffsetDateTime,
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
            _timestamp: Option<OffsetDateTime>,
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
            bundle::BundleMetadata::new(OffsetDateTime::now_utc(), Origin::Recovered),
        );
        record.metadata.storage_name = Some(storage_name);
        record.status = bundle::BundleStatus::WaitingForService {
            service: "ipn:0.1.9".parse().unwrap(),
        };
        assert!(metadata_store.insert(&record).await.unwrap());

        // Registration polls the retained record and offers it.
        let (delivered_tx, delivered_rx) = unbounded();
        bpa.register_application(
            ServiceId::Ipn(9),
            Arc::new(RecordingApp {
                sink: Once::new(),
                delivered_tx,
            }),
            Lanes::Serial,
        )
        .await
        .unwrap();

        // The timeouts only bound a regression.
        let actual = timeout(Duration::from_secs(5), deleted_rx.recv_async())
            .await
            .expect("the record is deleted")
            .expect("the store is open");
        assert_eq!(actual, data, "the encrypted record is deleted");

        // The first delivery is the deletion report, not the ciphertext.
        let payload = timeout(Duration::from_secs(5), delivered_rx.recv_async())
            .await
            .expect("the deletion is reported to the application")
            .expect("the application is registered");
        let AdministrativeRecord::BundleStatusReport(status) =
            parse(&payload).expect("the first delivery is the report");
        assert!(status.deleted.is_some(), "deletion asserted");
        assert_eq!(status.reason, ReasonCode::BlockUnsupported);
        bpa.shutdown().await;
    }

    const SERVICE: &str = "ipn:0.1.7";

    // Records each delivery, and completes it.
    struct RecordingService {
        deliveries_tx: FlumeSender<Id>,
    }

    #[async_trait]
    impl services::Service for RecordingService {
        async fn on_register(&self, _endpoint: &Eid, _sink: Box<dyn services::ServiceSink>) {}

        async fn on_unregister(&self) {}

        async fn on_deliver(
            &self,
            bundle_id: &Id,
            _expiry: OffsetDateTime,
            _total_len: u64,
            _stream: &mut dyn Receiver<Segment>,
        ) -> services::Result<()> {
            let _ = self.deliveries_tx.send(bundle_id.clone());
            Ok(())
        }

        async fn on_status_notify(
            &self,
            _bundle_id: &Id,
            _from: &Eid,
            _kind: services::StatusNotify,
            _reason: ReasonCode,
            _timestamp: Option<OffsetDateTime>,
        ) {
        }
    }

    // The registration `deliver_bundle` delivers to, with its live delivery
    // queue, recording each delivery.
    fn recording_service(dispatcher: &Dispatcher) -> (Arc<Service>, FlumeReceiver<Id>) {
        let (deliveries_tx, deliveries_rx) = bounded(16);
        let eid: Eid = SERVICE.parse().unwrap();
        let (tx, _rx) = dispatcher.new_delivery_channel(&eid);
        let service = Service::new(
            ServiceImpl::LowLevel(Arc::new(RecordingService { deliveries_tx })),
            ServiceId::Ipn(7),
            eid,
            tx,
            Lanes::Serial,
        );
        (service, deliveries_rx)
    }

    fn queued() -> bundle::BundleStatus {
        bundle::BundleStatus::DeliverPending {
            service: SERVICE.parse().unwrap(),
        }
    }

    // The pre-claim expiry checkpoint resolves an expired bundle as
    // `LifetimeExpired` before `deliver_bundle` loads its data or the service
    // sees it.
    #[tokio::test]
    async fn an_expired_queued_bundle_is_never_loaded() {
        let metadata_store = Arc::new(MetadataMemStorage::new(None));
        let data_store = CountingBundleStorage::new();
        let dispatcher = reporting_dispatcher(metadata_store.clone(), data_store.clone()).await;
        let (service, deliveries_rx) = recording_service(&dispatcher);
        let bundle = seed(
            &metadata_store,
            &*data_store,
            bundle_data(SERVICE, true),
            queued(),
        )
        .await;

        dispatcher.deliver_bundle(service, bundle).await;

        assert!(deliveries_rx.try_recv().is_err(), "nothing is delivered");
        assert_eq!(data_store.loads(), 0, "an expired bundle is never loaded");
        assert_eq!(
            deletion_reasons(&metadata_store, &*data_store).await,
            [ReasonCode::LifetimeExpired]
        );
    }

    // A departing registration's consumer still drains its buffered copies,
    // whose bundles may already be queued again for the next registration:
    // each is left there, unclaimed and unloaded.
    #[tokio::test]
    async fn a_departing_service_leaves_its_queued_copies() {
        let metadata_store = Arc::new(MetadataMemStorage::new(None));
        let data_store = CountingBundleStorage::new();
        let dispatcher = reporting_dispatcher(metadata_store.clone(), data_store.clone()).await;
        let (service, deliveries_rx) = recording_service(&dispatcher);
        let bundle = seed(
            &metadata_store,
            &*data_store,
            bundle_data(SERVICE, false),
            queued(),
        )
        .await;
        let bundle_id = bundle.id().clone();
        service.cancel.cancel();

        dispatcher.deliver_bundle(service, bundle).await;

        assert!(deliveries_rx.try_recv().is_err(), "nothing is delivered");
        assert_eq!(data_store.loads(), 0, "the copy is never loaded");
        assert_eq!(
            metadata_store
                .get(&bundle_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            queued(),
            "the bundle stays queued for the next registration"
        );
    }

    // The delivery channel is at-least-once, so a duplicate copy can reach
    // `deliver_bundle` after the first is delivered; it loses the claim
    // before touching bundle storage: one load, one delivery.
    #[tokio::test]
    async fn a_duplicate_copy_loses_the_claim_without_loading() {
        let metadata_store = Arc::new(MetadataMemStorage::new(None));
        let data_store = CountingBundleStorage::new();
        let dispatcher = reporting_dispatcher(metadata_store.clone(), data_store.clone()).await;
        let (service, deliveries_rx) = recording_service(&dispatcher);
        let bundle = seed(
            &metadata_store,
            &*data_store,
            bundle_data(SERVICE, false),
            queued(),
        )
        .await;
        let duplicate = bundle.clone();
        let bundle_id = bundle.id().clone();

        dispatcher.deliver_bundle(service.clone(), bundle).await;
        assert_eq!(deliveries_rx.try_recv().unwrap(), bundle_id);
        assert_eq!(data_store.loads(), 1);

        dispatcher.deliver_bundle(service, duplicate).await;
        assert_eq!(data_store.loads(), 1, "the duplicate never loads");
        assert!(
            deliveries_rx.try_recv().is_err(),
            "the duplicate is not delivered"
        );
        assert_eq!(
            deletion_reasons(&metadata_store, &*data_store).await,
            [],
            "the duplicate reports no deletion"
        );
    }

    // A queued bundle whose data was deleted is claimed, found missing at the
    // load, and dropped with `DepletedStorage` from its claim, so the
    // claim — which the reaper defers — never dangles.
    #[tokio::test]
    async fn a_claimed_bundle_whose_data_is_missing_is_dropped() {
        let metadata_store = Arc::new(MetadataMemStorage::new(None));
        let data_store = CountingBundleStorage::new();
        let dispatcher = reporting_dispatcher(metadata_store.clone(), data_store.clone()).await;
        let (service, deliveries_rx) = recording_service(&dispatcher);
        let bundle = seed(
            &metadata_store,
            &*data_store,
            bundle_data(SERVICE, false),
            queued(),
        )
        .await;
        let bundle_id = bundle.id().clone();
        data_store
            .delete(bundle.metadata.storage_name.as_ref().unwrap())
            .await
            .unwrap();

        dispatcher.deliver_bundle(service, bundle).await;

        assert!(deliveries_rx.try_recv().is_err(), "nothing is delivered");
        assert!(
            metadata_store.get(&bundle_id).await.unwrap().is_none(),
            "the claim is resolved"
        );
        assert_eq!(
            deletion_reasons(&metadata_store, &*data_store).await,
            [ReasonCode::DepletedStorage]
        );
    }
}
