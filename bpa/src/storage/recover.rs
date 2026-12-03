use futures::{FutureExt, join, select_biased};
use hardy_bpv7::status_report::ReasonCode;
use trace_err::*;
use tracing::info;
#[cfg(feature = "instrument")]
use tracing::instrument;

use super::{RecoveryResponse, store::Store};
use crate::{Arc, bundle::Bundle, dispatcher::Dispatcher};

impl Store {
    /// Run the store consistency check to completion.
    ///
    /// Recovery assumes a quiescent store: its checkpoint resets (e.g.
    /// `ForwardPending` → `Waiting`, because peer IDs are stale after a
    /// restart) cannot distinguish a pre-restart checkpoint from a bundle a
    /// live registration has just queued. The caller must therefore await
    /// this before accepting CLA or service registrations — this can take a
    /// while, as the whole store is walked.
    pub async fn recover(self: &Arc<Self>, dispatcher: &Arc<Dispatcher>) {
        info!("Starting store consistency check...");

        self.start_metadata_storage_recovery().await;

        self.bundle_storage_recovery(dispatcher.clone()).await;

        if !self.tasks.is_cancelled() {
            self.metadata_storage_recovery(dispatcher.clone()).await;
        }

        if !self.tasks.is_cancelled() {
            info!("Store consistency check completed");
        }
    }

    #[cfg_attr(feature = "instrument", instrument(skip_all))]
    async fn start_metadata_storage_recovery(&self) {
        // Recovery that can't mark the records it is to check would end
        // with every orphan still in place and nothing to say so.
        self.metadata_storage
            .start_recovery()
            .await
            .trace_expect("Failed to mark the records for recovery");
    }

    #[cfg_attr(feature = "instrument", instrument(skip_all))]
    async fn bundle_storage_recovery(self: &Arc<Self>, dispatcher: Arc<Dispatcher>) {
        let cancel_token = self.tasks.cancel_token().clone();
        let (stream, rx) = hardy_async::channel::bounded::<RecoveryResponse>(16);

        join!(
            // Producer: recover bundles from storage
            async {
                // Race against cancel so the producer can't block on a full
                // channel after the consumer breaks (join! keeps rx alive).
                select_biased! {
                    r = self.bundle_storage.recover(&stream).fuse() => {
                        r.trace_expect("Bundle storage recover failed");
                    }
                    _ = cancel_token.cancelled().fuse() => {}
                }
                drop(stream);
            },
            // Consumer: process recovered bundles
            async {
                loop {
                    select_biased! {
                        r = rx.recv().fuse() => match r {
                            Err(_) => {
                                break;
                            }
                            Ok(r) => {
                                dispatcher.restart_bundle(r.0, r.1).await;
                            }
                        },
                        _ = cancel_token.cancelled().fuse() => {
                            break;
                        }
                    }
                }
            }
        );
    }

    #[cfg_attr(feature = "instrument", instrument(skip_all))]
    async fn metadata_storage_recovery(self: &Arc<Self>, dispatcher: Arc<Dispatcher>) {
        let cancel_token = self.tasks.cancel_token().clone();
        let (stream, rx) = hardy_async::channel::bounded::<Bundle>(16);

        join!(
            // Producer: find unconfirmed bundles
            async {
                // Race against cancel so the producer can't block on a full
                // channel after the consumer breaks (join! keeps rx alive).
                select_biased! {
                    r = self.metadata_storage.remove_unconfirmed(&stream).fuse() => {
                        r.trace_expect("Remove unconfirmed bundles failed");
                    }
                    _ = cancel_token.cancelled().fuse() => {}
                }
                drop(stream);
            },
            // Consumer: report orphaned bundles
            async {
                loop {
                    select_biased! {
                        bundle = rx.recv().fuse() => match bundle {
                            Err(_) => break,
                            Ok(bundle) => {
                                metrics::counter!("bpa.restart.orphan").increment(1);

                                // The data associated with `bundle` has gone!
                                dispatcher.report_bundle_deletion(
                                    &bundle,
                                    ReasonCode::DepletedStorage,
                                )
                                .await
                            }
                        },
                        _ = cancel_token.cancelled().fuse() => {
                            break;
                        }
                    }
                }
            }
        );
    }
}
