use futures::{FutureExt, join, select_biased};
use hardy_async::CancellationToken;

use super::*;
use crate::routing::{Decision, DispatchAction};

impl Dispatcher {
    /// The send's conditional swap moves the bundle to `DispatchPending`,
    /// the queue's commit point, until the consumer claims it back.
    pub(super) async fn dispatch_bundle(&self, bundle: Bundle) {
        debug_assert!(matches!(
            bundle.status,
            BundleStatus::Dispatching | BundleStatus::DispatchPending
        ));

        if self.dispatch_tx.send(bundle).await.is_err() {
            debug!("Dispatch queue closed, bundle dropped");
        }
    }

    pub(super) async fn run_dispatch_queue(self: Arc<Self>, dispatch_rx: Receiver<Bundle>) {
        while let Ok(bundle) = dispatch_rx.recv().await {
            let dispatcher = self.clone();
            hardy_async::spawn!(self.processing_pool, "process_bundle", async move {
                let mut bundle = bundle;
                // The channel is at-least-once, so a copy that loses the swap
                // is a duplicate. The claim runs inside the pooled task so
                // claims for successive bundles overlap.
                if !dispatcher
                    .store
                    .swap_status(&mut bundle, &BundleStatus::Dispatching)
                    .await
                {
                    debug!("Bundle already claimed for processing, dropping duplicate copy");
                    return;
                }

                dispatcher
                    .process_bundle(bundle, dispatcher.cla_registry())
                    .await;
            })
            .await;
        }

        debug!("Dispatch queue consumer exiting");
    }

    #[cfg_attr(feature = "instrument", instrument(skip_all,fields(bundle.id = %bundle.id())))]
    pub(super) async fn process_bundle(&self, bundle: Bundle, cla_registry: &ClaRegistry) {
        let decision = self.rib.decide(&bundle);
        self.execute_dispatch_action(bundle, decision, cla_registry)
            .await
    }

    /// The decision is made again if the table changed during the drain: a
    /// route withdrawn meanwhile must not carry the bundle. The admin
    /// endpoint and reassembly arms go through the queue, so the door's
    /// caller waits on nothing heavier than a swap and a push.
    pub(super) async fn execute_admitted(&self, bundle: Bundle, mut decision: Decision) {
        if self.rib.table_changed_since(&decision.seen) {
            debug!("Routing changed during the drain, deciding again");
            decision = self.rib.decide(&bundle);
        }

        match decision.action {
            Some(DispatchAction::AdminEndpoint) => self.dispatch_bundle(bundle).await,
            Some(DispatchAction::Deliver(_)) if bundle.id().fragment_info.is_some() => {
                self.dispatch_bundle(bundle).await
            }
            _ => {
                self.execute_dispatch_action(bundle, decision, self.cla_registry())
                    .await
            }
        }
    }

    pub(super) async fn execute_dispatch_action(
        &self,
        bundle: Bundle,
        decision: Decision,
        cla_registry: &ClaRegistry,
    ) {
        let Decision { action, seen } = decision;

        // The reaper defers the hand-off statuses, so an expired bundle can
        // re-enter dispatch through a transfer outcome, a sweep, or a poll.
        if bundle.has_expired() {
            return self.drop_bundle(bundle, ReasonCode::LifetimeExpired).await;
        }

        match action {
            Some(DispatchAction::Drop(reason)) => {
                if let Some(reason) = reason {
                    debug!(?reason, "Routing lookup drops the bundle");
                    self.drop_bundle(bundle, reason).await
                } else {
                    debug!("Routing lookup drops the bundle without a reason");
                    self.delete_bundle(bundle).await
                }
            }
            Some(DispatchAction::AdminEndpoint) => self.administrative_bundle(bundle).await,
            Some(DispatchAction::Deliver(service)) => {
                if bundle.id().fragment_info.is_some() {
                    self.reassemble(bundle).await
                } else if let Err(bundle) = service.deliver(bundle).await {
                    // The park key is the canonical registration EID, the key
                    // the re-registration poll matches.
                    debug!("Service delivery queue closed, parking bundle");
                    self.park_bundle(
                        bundle,
                        BundleStatus::WaitingForService {
                            service: service.eid().clone(),
                        },
                        &seen,
                    )
                    .await
                }
            }
            Some(DispatchAction::Forward { peer, next_hop }) => {
                debug!(peer, "Queuing bundle for forwarding to CLA peer");
                if let Err(bundle) = cla_registry.forward(peer, next_hop, bundle).await {
                    debug!("CLA forward failed, returning bundle to Waiting");
                    self.park_bundle(bundle, BundleStatus::Waiting, &seen).await
                }
            }
            None => {
                // A local lookup EID waits for its service; anything else,
                // including a table other than the default, waits for a
                // route.
                debug!("Storing bundle until a forwarding opportunity arises");

                let key = bundle.metadata.routing_key();
                let service = match key.unknown_table() {
                    Some(_) => None,
                    None => self
                        .node_ids
                        .local_service_eid(key.lookup_eid(&bundle.primary().destination)),
                };
                let parked = match service {
                    Some(service) => BundleStatus::WaitingForService { service },
                    None => BundleStatus::Waiting,
                };
                self.park_bundle(bundle, parked, &seen).await
            }
        }
    }

    pub async fn poll_waiting(self: &Arc<Self>, cancel_token: CancellationToken) {
        let (stream, rx) = bounded::<Bundle>(self.poll_channel_depth);

        let dispatcher = self.clone();

        join!(
            // `join!` keeps the receiver alive, so without the race and the
            // drop the producer would wait forever on a full channel after
            // the consumer breaks on cancel.
            async {
                select_biased! {
                    _ = self.store.poll_waiting(&stream).fuse() => {}
                    _ = cancel_token.cancelled().fuse() => {}
                }
                drop(stream);
            },
            async {
                loop {
                    select_biased! {
                        bundle = rx.recv().fuse() => {
                            let Ok(bundle) = bundle else {
                                break;
                            };

                            let dispatcher = dispatcher.clone();
                            hardy_async::spawn!(self.processing_pool, "poll_waiting_dispatcher", async move {
                                dispatcher.process_bundle(bundle, dispatcher.cla_registry()).await
                            }).await;
                        }
                        _ = cancel_token.cancelled().fuse() => {
                            break;
                        }
                    }
                }
            }
        );
    }
}
