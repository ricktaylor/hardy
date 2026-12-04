use hardy_bpv7::{
    builder::Builder,
    bundle::Flags as BundleFlags,
    creation_timestamp::CreationTimestamp,
    status_report::{AdministrativeRecord, BundleStatusReport, StatusAssertion},
};
use hardy_cbor::encode::emit;
use time::OffsetDateTime;

use super::*;
use crate::bundle::parse::{ReceptionReport, extract_from_built};

impl Dispatcher {
    /// A null report-to requests nothing. The [RFC 9171 Section 5.6] Step 4
    /// block-flag path reaches here with no bundle-level request.
    ///
    /// [RFC 9171 Section 5.6]: https://datatracker.ietf.org/doc/html/rfc9171#section-5.6
    fn reportable(&self, bundle: &Bpv7Bundle) -> bool {
        self.status_reports && !bundle.primary.report_to.is_null()
    }

    /// One report carries the reception and, for a rejected bundle, the
    /// deletion: an [RFC 9171 Section 6.1.1] record has every assertion
    /// slot, and the deletion reason takes its one reason-code slot. A
    /// block's `report_on_failure` flag [demands](ReceptionReport::demanded)
    /// the reception assertion regardless of the bundle-level receipt flag.
    /// Takes the parsed primary parts: a rejected bundle never becomes a
    /// [`Bundle`].
    ///
    /// [RFC 9171 Section 6.1.1]: https://datatracker.ietf.org/doc/html/rfc9171#section-6.1.1
    #[cfg_attr(feature = "instrument", instrument(skip(self, bundle),fields(bundle.id = %bundle.primary.id)))]
    pub(super) async fn report_bundle_reception(
        &self,
        bundle: &Bpv7Bundle,
        received_at: OffsetDateTime,
        reception: ReceptionReport,
        deletion: Option<ReasonCode>,
    ) {
        debug!(bundle_id = %bundle.primary.id, "Bundle received");

        if !self.reportable(bundle) {
            return;
        }
        let flags = &bundle.primary.flags;
        let received = flags.receipt_report_requested || reception.demanded();
        let deletion = if flags.delete_report_requested {
            deletion
        } else {
            None
        };
        if !received && deletion.is_none() {
            return;
        }

        debug!(report_to = %bundle.primary.report_to, "Reporting bundle reception");
        if received {
            metrics::counter!("bpa.status_report.sent", "type" => "reception").increment(1);
        }
        if deletion.is_some() {
            metrics::counter!("bpa.status_report.sent", "type" => "deletion").increment(1);
        }

        self.dispatch_status_report(
            emit(&AdministrativeRecord::BundleStatusReport(
                BundleStatusReport {
                    bundle_id: bundle.primary.id.clone(),
                    received: received
                        .then(|| StatusAssertion(flags.report_status_time.then_some(received_at))),
                    deleted: deletion.map(|_| {
                        StatusAssertion(flags.report_status_time.then(OffsetDateTime::now_utc))
                    }),
                    reason: deletion.unwrap_or_else(|| reception.reason()),
                    ..Default::default()
                },
            ))
            .0,
            &bundle.primary.report_to,
        )
        .await
    }

    #[cfg_attr(feature = "instrument", instrument(skip_all,fields(bundle.id = %bundle.id())))]
    pub(super) async fn report_bundle_forwarded(&self, bundle: &Bundle) {
        debug!(bundle_id = %bundle.id(), "Bundle forwarded");

        if self.reportable(&bundle.bpv7) && bundle.primary().flags.forward_report_requested {
            debug!(report_to = %bundle.primary().report_to, "Reporting bundle as forwarded");
            metrics::counter!("bpa.status_report.sent", "type" => "forwarding").increment(1);

            self.dispatch_status_report(
                emit(&AdministrativeRecord::BundleStatusReport(
                    BundleStatusReport {
                        bundle_id: bundle.id().clone(),
                        forwarded: Some(StatusAssertion(
                            bundle
                                .primary()
                                .flags
                                .report_status_time
                                .then(OffsetDateTime::now_utc),
                        )),
                        ..Default::default()
                    },
                ))
                .0,
                &bundle.primary().report_to,
            )
            .await
        }
    }

    #[cfg_attr(feature = "instrument", instrument(skip_all,fields(bundle.id = %bundle.id())))]
    pub(super) async fn report_bundle_delivery(&self, bundle: &Bundle) {
        debug!(bundle_id = %bundle.id(), "Bundle delivered");

        if self.reportable(&bundle.bpv7) && bundle.primary().flags.delivery_report_requested {
            debug!(report_to = %bundle.primary().report_to, "Reporting bundle delivery");
            metrics::counter!("bpa.status_report.sent", "type" => "delivery").increment(1);

            self.dispatch_status_report(
                emit(&AdministrativeRecord::BundleStatusReport(
                    BundleStatusReport {
                        bundle_id: bundle.id().clone(),
                        delivered: Some(StatusAssertion(
                            bundle
                                .primary()
                                .flags
                                .report_status_time
                                .then(OffsetDateTime::now_utc),
                        )),
                        ..Default::default()
                    },
                ))
                .0,
                &bundle.primary().report_to,
            )
            .await
        }
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self, bundle),fields(bundle.id = %bundle.id())))]
    pub async fn report_bundle_deletion(&self, bundle: &Bundle, reason: ReasonCode) {
        if self.reportable(&bundle.bpv7) && bundle.primary().flags.delete_report_requested {
            debug!(report_to = %bundle.primary().report_to, "Reporting bundle deletion");
            metrics::counter!("bpa.status_report.sent", "type" => "deletion").increment(1);

            self.dispatch_status_report(
                emit(&AdministrativeRecord::BundleStatusReport(
                    BundleStatusReport {
                        bundle_id: bundle.id().clone(),
                        deleted: Some(StatusAssertion(
                            bundle
                                .primary()
                                .flags
                                .report_status_time
                                .then(OffsetDateTime::now_utc),
                        )),
                        reason,
                        ..Default::default()
                    },
                ))
                .0,
                &bundle.primary().report_to,
            )
            .await
        }
    }

    /// Callers gate on `reportable` before paying to build `payload`.
    #[cfg_attr(feature = "instrument", instrument(skip(self, payload),fields(report_to = %report_to)))]
    async fn dispatch_status_report(&self, payload: Vec<u8>, report_to: &Eid) {
        let (bundle, data) = Builder::new(
            self.node_ids.get_admin_endpoint(report_to),
            report_to.clone(),
        )
        .with_flags(BundleFlags {
            is_admin_record: true,
            ..Default::default()
        })
        .with_payload(payload.into())
        .build(CreationTimestamp::now())
        .trace_expect("Failed to create new bundle");

        let data = Bytes::from(data);
        let extensions = extract_from_built(&bundle, &data)
            .trace_expect("Failed to extract extension fields from built bundle");

        // Generated internally, so it skips the Originate and Ingress chains.
        let mut bundle = Bundle {
            bpv7: bundle,
            metadata: BundleMetadata::originated().with_extensions(extensions),
            status: BundleStatus::Dispatching,
        };

        if !self.store.store(&mut bundle, &data).await {
            debug!("Duplicate status report bundle");
            return;
        }

        metrics::gauge!("bpa.bundle.status", "state" => status_label(&bundle.status))
            .increment(1.0);

        // Not inline: the caller may be a CLA session reader.
        self.dispatch_bundle(bundle).await
    }
}
