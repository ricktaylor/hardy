use futures::{FutureExt, join, select_biased};
use hardy_bpv7::status_report::ReasonCode;
use trace_err::*;
#[cfg(feature = "instrument")]
use tracing::instrument;
use tracing::{debug, info};

use super::{RecoveryResponse, store::Store};
use crate::{
    Arc,
    bundle::Bundle,
    dispatcher::{Dispatcher, restart::Restarted},
};

// Counts of what store recovery did, for the line that reports its outcome.
#[derive(Default)]
struct Counts {
    recovered: u64,
    deleted: u64,
}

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
        info!("store recovery started");

        let mut counts = Counts::default();

        self.start_metadata_storage_recovery().await;

        self.bundle_storage_recovery(dispatcher.clone(), &mut counts)
            .await;

        if !self.tasks.is_cancelled() {
            self.metadata_storage_recovery(dispatcher.clone(), &mut counts)
                .await;
        }

        if self.tasks.is_cancelled() {
            info!(
                bundles.recovered = counts.recovered,
                bundles.deleted = counts.deleted,
                "store recovery cancelled"
            );
        } else {
            info!(
                bundles.recovered = counts.recovered,
                bundles.deleted = counts.deleted,
                "store recovery finished"
            );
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
    async fn bundle_storage_recovery(
        self: &Arc<Self>,
        dispatcher: Arc<Dispatcher>,
        counts: &mut Counts,
    ) {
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
                            Ok(r) => match dispatcher.restart_bundle(r.0, r.1).await {
                                Restarted::Recovered => counts.recovered += 1,
                                Restarted::Deleted => counts.deleted += 1,
                                Restarted::Missing => {}
                            },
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
    async fn metadata_storage_recovery(
        self: &Arc<Self>,
        dispatcher: Arc<Dispatcher>,
        counts: &mut Counts,
    ) {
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
                                counts.deleted += 1;
                                debug!(
                                    bundle.id = %bundle.id(),
                                    reason = ?ReasonCode::DepletedStorage,
                                    "bundle deleted, data missing after restart"
                                );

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
