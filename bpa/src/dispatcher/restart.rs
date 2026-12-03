use time::OffsetDateTime;

use super::{ingress::Received, *};
use crate::bundle::{Origin, parse::parse_validate_with_provider};

impl Dispatcher {
    #[cfg_attr(feature = "instrument", instrument(skip(self)))]
    pub(crate) async fn restart_bundle(&self, storage_name: Arc<str>, file_time: OffsetDateTime) {
        let Some(mut data) = self.store.load_data(&storage_name).await else {
            // The reaper has not started, so this is data loss; metadata
            // recovery reports it.
            return;
        };

        // The bundle was fully processed at ingress, so restart verifies
        // integrity without re-applying removals, and a key rotated away
        // since must not drop it.
        let bundle = match parse_validate_with_provider(data.clone(), self.key_provider()) {
            Ok(bundle) => bundle,
            Err(e) => {
                warn!(%storage_name, error = %e, "Corrupt bundle data found");
                self.store.delete_data(&storage_name).await;
                metrics::counter!("bpa.restart.junk").increment(1);
                return;
            }
        };

        if let Some((metadata, status)) = self.store.confirm_exists(&bundle.primary.id).await {
            if metadata.storage_name.as_ref() != Some(&storage_name) {
                if metadata.storage_name.is_none() {
                    warn!(%storage_name, "Duplicate copy of processed bundle data found");
                } else {
                    warn!(
                        %storage_name,
                        stored = ?metadata.storage_name,
                        "Duplicate bundle data found"
                    );
                }
                self.store.delete_data(&storage_name).await;
                metrics::counter!("bpa.restart.duplicate").increment(1);
                return;
            }

            let bundle = Bundle {
                bpv7: bundle,
                metadata,
                status,
            };
            match &bundle.status {
                // The chain already ran, so re-dispatch rather than re-run it.
                BundleStatus::Dispatching | BundleStatus::DispatchPending => {
                    metrics::gauge!("bpa.bundle.status", "state" => status_label(&bundle.status))
                        .increment(1.0);
                    self.dispatch_bundle(bundle).await;
                }
                BundleStatus::ForwardPending { .. }
                | BundleStatus::ForwardAckPending { .. }
                | BundleStatus::DeliverPending { .. }
                | BundleStatus::DeliveryAckPending { .. } => {
                    // Peer ids and CLA registrations are stale after a
                    // restart and an in-flight transfer's outcome can never
                    // arrive; service registrations do not survive either. A
                    // checkpoint that has moved on is live state the reset
                    // must not stomp.
                    let parked = match &bundle.status {
                        BundleStatus::DeliverPending { service }
                        | BundleStatus::DeliveryAckPending { service } => {
                            BundleStatus::WaitingForService {
                                service: service.clone(),
                            }
                        }
                        _ => BundleStatus::Waiting,
                    };
                    let mut bundle = bundle;
                    metrics::gauge!("bpa.bundle.status", "state" => status_label(&bundle.status))
                        .increment(1.0);
                    if !self.store.swap_status(&mut bundle, &parked).await {
                        debug!("Recovered checkpoint moved on, leaving it be");
                    }
                }
                // Recovered by their own pollers. No wildcard: a new status
                // must choose its re-admission here.
                BundleStatus::New
                | BundleStatus::Waiting
                | BundleStatus::WaitingForService { .. }
                | BundleStatus::AduFragment { .. } => {
                    metrics::gauge!("bpa.bundle.status", "state" => status_label(&bundle.status))
                        .increment(1.0);
                }
            }
        } else {
            // The pipeline's spool saves an admitted bundle fresh, so the
            // orphan copy is stranded in every outcome and deleted below; a
            // crash before the delete re-admits it as a duplicate.
            let metadata = BundleMetadata::new(file_time, Origin::Recovered);
            match self.process_received_bundle(&mut data, metadata).await {
                Received::Dispatched | Received::Disposed => {}
                Received::Refused => {
                    warn!("Restart orphan refused, deleted");
                }
            }
            self.store.delete_data(&storage_name).await;
            metrics::counter!("bpa.restart.orphan").increment(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use hardy_bpv7::{
        builder::Builder,
        bundle::Id,
        creation_timestamp::CreationTimestamp,
        eid::{Eid, IpnNodeId, NodeId, Service as ServiceId},
    };
    use tokio::time::{Duration, timeout};

    use super::*;
    use crate::{
        bpa::{Bpa, BpaRegistration},
        cla::{ClaAddress, ClaInit},
        dispatcher::tests::{RecordingCla, insert_stored},
        services::{self, ServiceSink, StatusNotify},
        storage::{BundleMemStorage, MetadataMemStorage, MetadataStorage, Result as StorageResult},
        stream::{self, Segment},
    };

    // `MetadataMemStorage::confirm_exists` is a stub, as in-memory metadata
    // cannot survive a restart; answering from the live map makes the
    // replay reachable.
    struct RecoverableMem(MetadataMemStorage);

    #[async_trait]
    impl MetadataStorage for RecoverableMem {
        async fn get(&self, bundle_id: &Id) -> StorageResult<Option<Bundle>> {
            self.0.get(bundle_id).await
        }

        async fn insert(&self, bundle: &Bundle) -> StorageResult<bool> {
            self.0.insert(bundle).await
        }

        async fn swap_status(
            &self,
            bundle_id: &Id,
            expected: &BundleStatus,
            status: &BundleStatus,
        ) -> StorageResult<bool> {
            self.0.swap_status(bundle_id, expected, status).await
        }

        async fn tombstone_if(
            &self,
            bundle_id: &Id,
            expected: &BundleStatus,
        ) -> StorageResult<bool> {
            self.0.tombstone_if(bundle_id, expected).await
        }

        async fn tombstone(&self, bundle_id: &Id) -> StorageResult<()> {
            self.0.tombstone(bundle_id).await
        }

        async fn start_recovery(&self) -> StorageResult<()> {
            Ok(())
        }

        async fn confirm_exists(
            &self,
            bundle_id: &Id,
        ) -> StorageResult<Option<(BundleMetadata, BundleStatus)>> {
            Ok(self
                .0
                .get(bundle_id)
                .await?
                .map(|bundle| (bundle.metadata, bundle.status)))
        }

        async fn remove_unconfirmed(
            &self,
            stream: &dyn stream::Sender<Bundle>,
        ) -> StorageResult<()> {
            self.0.remove_unconfirmed(stream).await
        }

        async fn reset_peer_queue(&self, peer: u32) -> StorageResult<u64> {
            self.0.reset_peer_queue(peer).await
        }

        async fn reset_peer_ack_pending(&self, peer: u32) -> StorageResult<u64> {
            self.0.reset_peer_ack_pending(peer).await
        }

        async fn reset_service_queue(&self, service: &Eid) -> StorageResult<u64> {
            self.0.reset_service_queue(service).await
        }

        async fn poll_expiry(&self, stream: &dyn stream::Sender<Bundle>) -> StorageResult<()> {
            self.0.poll_expiry(stream).await
        }

        async fn poll_waiting(&self, stream: &dyn stream::Sender<Bundle>) -> StorageResult<()> {
            self.0.poll_waiting(stream).await
        }

        async fn poll_service_waiting(
            &self,
            source: Eid,
            stream: &dyn stream::Sender<Bundle>,
        ) -> StorageResult<()> {
            self.0.poll_service_waiting(source, stream).await
        }

        async fn poll_adu_fragments(
            &self,
            stream: &dyn stream::Sender<Bundle>,
            status: &BundleStatus,
        ) -> StorageResult<()> {
            self.0.poll_adu_fragments(stream, status).await
        }

        async fn poll_pending(
            &self,
            stream: &dyn stream::Sender<Bundle>,
            status: &BundleStatus,
            limit: usize,
        ) -> StorageResult<()> {
            self.0.poll_pending(stream, status, limit).await
        }
    }

    fn built(source: &str, destination: &str, payload: &[u8]) -> Bytes {
        Bytes::from(
            Builder::new(source.parse().unwrap(), destination.parse().unwrap())
                .with_payload(payload.to_vec().into())
                .build(CreationTimestamp::now())
                .unwrap()
                .1,
        )
    }

    async fn started_bpa(
        metadata_store: Arc<RecoverableMem>,
        data_store: Arc<BundleMemStorage>,
    ) -> Bpa {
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
            .metadata_storage(metadata_store)
            .bundle_storage(data_store)
            .build()
            .await
            .unwrap();
        bpa.start(true).await;
        bpa
    }

    // Registers a recording CLA with a peer for node 2 and returns the
    // offers it receives.
    async fn peer_for_node_2(bpa: &Bpa, name: &str) -> flume::Receiver<Id> {
        let (cla, offers_rx) = RecordingCla::new();
        bpa.register_cla(name.to_string(), cla.clone(), None, ClaInit::default())
            .await
            .unwrap();
        cla.sink
            .get()
            .unwrap()
            .add_peer(
                ClaAddress::Private(name.as_bytes().to_vec().into()),
                &[NodeId::Ipn(IpnNodeId {
                    allocator_id: 0,
                    node_number: 2,
                })],
            )
            .await
            .unwrap();
        offers_rx
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn restart_resets_ack_pending_transfer() {
        let metadata_store = Arc::new(RecoverableMem(MetadataMemStorage::new(None)));
        let data_store = Arc::new(BundleMemStorage::new(None, None));
        let id = insert_stored(
            &*metadata_store,
            &*data_store,
            built("ipn:0.3.1", "ipn:0.2.99", b"restart-replay"),
            BundleStatus::ForwardAckPending { peer: 7 },
        )
        .await
        .id()
        .clone();

        let bpa = started_bpa(metadata_store.clone(), data_store).await;

        // `start(true)` returns once recovery completes, so no wait is needed.
        assert_eq!(
            metadata_store
                .get(&id)
                .await
                .unwrap()
                .expect("Recovered bundle missing from metadata store")
                .status,
            BundleStatus::Waiting,
        );

        let offers_rx = peer_for_node_2(&bpa, "recording-2").await;

        // The timeout only bounds a regression.
        let offered = timeout(Duration::from_secs(5), offers_rx.recv_async())
            .await
            .expect("Timeout waiting for re-offer")
            .expect("Channel closed");
        assert_eq!(id, offered);

        bpa.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn restart_requeues_dispatch_pending_bundle() {
        let metadata_store = Arc::new(RecoverableMem(MetadataMemStorage::new(None)));
        let data_store = Arc::new(BundleMemStorage::new(None, None));
        let id = insert_stored(
            &*metadata_store,
            &*data_store,
            built("ipn:0.3.1", "ipn:0.2.99", b"restart-requeue"),
            BundleStatus::DispatchPending,
        )
        .await
        .id()
        .clone();

        let bpa = started_bpa(metadata_store, data_store).await;
        let offers_rx = peer_for_node_2(&bpa, "recording-3").await;

        // The timeout only bounds a regression.
        let offered = timeout(Duration::from_secs(5), offers_rx.recv_async())
            .await
            .expect("Timeout waiting for the recovered bundle's offer")
            .expect("Channel closed");
        assert_eq!(id, offered);

        bpa.shutdown().await;
    }

    struct CapturingService {
        // Dropping the sink unregisters the service.
        sink: Once<Box<dyn ServiceSink>>,
        delivered_tx: flume::Sender<Id>,
    }

    #[async_trait]
    impl services::Service for CapturingService {
        async fn on_register(&self, _endpoint: &Eid, sink: Box<dyn ServiceSink>) {
            self.sink.call_once(|| sink);
        }

        async fn on_unregister(&self) {}

        async fn on_deliver(
            &self,
            bundle_id: &Id,
            _expiry: OffsetDateTime,
            _total_len: u64,
            stream: &mut dyn stream::Receiver<Segment>,
        ) -> services::Result<()> {
            loop {
                match stream.recv().await {
                    Ok(Segment::Final(_)) | Err(_) => break,
                    Ok(_) => {}
                }
            }
            let _ = self.delivered_tx.send_async(bundle_id.clone()).await;
            Ok(())
        }

        async fn on_status_notify(
            &self,
            _bundle_id: &Id,
            _from: &Eid,
            _kind: StatusNotify,
            _reason: ReasonCode,
            _timestamp: Option<OffsetDateTime>,
        ) {
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn restart_reparks_delivery_statuses() {
        let metadata_store = Arc::new(RecoverableMem(MetadataMemStorage::new(None)));
        let data_store = Arc::new(BundleMemStorage::new(None, None));

        let service_eid: Eid = "ipn:0.1.7".parse().unwrap();
        let mut ids = Vec::new();
        for (i, status) in [
            BundleStatus::DeliverPending {
                service: service_eid.clone(),
            },
            BundleStatus::DeliveryAckPending {
                service: service_eid.clone(),
            },
        ]
        .into_iter()
        .enumerate()
        {
            let bundle = insert_stored(
                &*metadata_store,
                &*data_store,
                built(
                    &format!("ipn:0.3.{}", i + 1),
                    "ipn:0.1.7",
                    b"restart-redeliver",
                ),
                status,
            )
            .await;
            ids.push(bundle.id().clone());
        }

        let bpa = started_bpa(metadata_store.clone(), data_store).await;

        // `start(true)` returns once recovery completes, so no wait is needed.
        for id in &ids {
            assert_eq!(
                metadata_store
                    .get(id)
                    .await
                    .unwrap()
                    .expect("Recovered bundle missing from metadata store")
                    .status,
                BundleStatus::WaitingForService {
                    service: service_eid.clone(),
                },
            );
        }

        let (delivered_tx, delivered_rx) = flume::bounded(16);
        bpa.register_service(
            ServiceId::Ipn(7),
            Arc::new(CapturingService {
                sink: Once::new(),
                delivered_tx,
            }),
        )
        .await
        .unwrap();

        // The timeout only bounds a regression.
        let mut got = Vec::new();
        for _ in 0..ids.len() {
            got.push(
                timeout(Duration::from_secs(5), delivered_rx.recv_async())
                    .await
                    .expect("Timeout waiting for the recovered bundle's delivery")
                    .expect("Channel closed"),
            );
        }
        got.sort();
        ids.sort();
        assert_eq!(got, ids);

        bpa.shutdown().await;
    }
}
