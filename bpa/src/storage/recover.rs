use alloc::sync::Arc;
use futures::{FutureExt, join, select_biased};
use hardy_async::channel::bounded;
use hardy_bpv7::status_report::ReasonCode;
use trace_err::*;
use tracing::info;
#[cfg(feature = "instrument")]
use tracing::instrument;

use super::{RecoveryResponse, store::Store};
use crate::{bundle::Bundle, dispatcher::Dispatcher};

impl Store {
    /// Runs the store consistency check to completion.
    ///
    /// The caller awaits this before accepting CLA or service registrations:
    /// recovery's checkpoint resets cannot tell a pre-restart checkpoint from
    /// a bundle a live registration has just queued.
    pub async fn recover(self: &Arc<Self>, dispatcher: &Arc<Dispatcher>) {
        info!("Starting the store consistency check");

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
        // Recovery without the marks would leave every orphan in place.
        self.metadata_storage
            .start_recovery()
            .await
            .trace_expect("Failed to mark the records for recovery");
    }

    #[cfg_attr(feature = "instrument", instrument(skip_all))]
    async fn bundle_storage_recovery(self: &Arc<Self>, dispatcher: Arc<Dispatcher>) {
        let cancel_token = self.tasks.cancel_token().clone();
        let (stream, rx) = bounded::<RecoveryResponse>(16);

        join!(
            async {
                // Without the race, the producer blocks on a full channel
                // after the consumer breaks: join! keeps rx alive.
                select_biased! {
                    r = self.bundle_storage.recover(&stream).fuse() => {
                        r.trace_expect("Bundle storage recover failed");
                    }
                    _ = cancel_token.cancelled().fuse() => {}
                }
                drop(stream);
            },
            async {
                loop {
                    select_biased! {
                        r = rx.recv().fuse() => match r {
                            Err(_) => {
                                break;
                            }
                            Ok((storage_name, creation_time)) => {
                                dispatcher.restart_bundle(storage_name, creation_time).await;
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
        let (stream, rx) = bounded::<Bundle>(16);

        join!(
            async {
                // Without the race, the producer blocks on a full channel
                // after the consumer breaks: join! keeps rx alive.
                select_biased! {
                    r = self.metadata_storage.remove_unconfirmed(&stream).fuse() => {
                        r.trace_expect("Remove unconfirmed bundles failed");
                    }
                    _ = cancel_token.cancelled().fuse() => {}
                }
                drop(stream);
            },
            async {
                loop {
                    select_biased! {
                        bundle = rx.recv().fuse() => match bundle {
                            Err(_) => break,
                            Ok(bundle) => {
                                metrics::counter!("bpa.restart.orphan").increment(1);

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
