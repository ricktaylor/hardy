use alloc::sync::Arc;

use hardy_bpv7::{
    block::BibCoverage, bpsec::bcb::OperationSet, crc::CrcType, eid::NodeId,
    status_report::ReasonCode,
};
use tracing::debug;

#[cfg(feature = "instrument")]
use tracing::instrument;

use super::{
    Dispatcher,
    validate::{ValidatingReceiver, ValidationFailure},
};
use crate::{
    Bytes, HashMap,
    bundle::{
        Bundle, BundleMetadata, BundleStatus,
        parse::{HeaderFailure, HeaderVerify, ReceptionReport, parse_headers},
    },
    cla::{Acceptance, ClaAddress, Segment},
    filter::ChainOutcome,
    otel_metrics::{reason_label, status_label},
    routing::{Decision, DispatchAction},
    stream::{ConcatError, Receiver},
};

fn count_received_dropped(reason: &ReasonCode) {
    metrics::counter!("bpa.bundle.received.dropped", "reason" => reason_label(reason)).increment(1);
}

struct Admitted {
    bundle: Bundle,
    decision: Decision,
}

/// `Dispatched` and `Disposed` are both acceptance; `Refused` is the one
/// non-acceptance outcome.
#[derive(Debug)]
pub(super) enum Received {
    Dispatched,
    /// Accepted and disposed of internally, reports emitted where possible;
    /// nothing dispatched.
    Disposed,
    /// The transfer could not be taken (truncation, the size cap); its
    /// custodian keeps responsibility.
    Refused,
}

impl Dispatcher {
    /// The acceptance verdict of the `cla::Sink::dispatch` contract: an
    /// invalid bundle is accepted and terminated, as refusing it would
    /// invite the previous node to resend identical bytes forever; only
    /// truncation and the size cap refuse.
    #[cfg_attr(feature = "instrument", instrument(skip_all))]
    pub async fn receive_bundle(
        &self,
        ingress_cla: Arc<str>,
        ingress_peer_node: Option<&NodeId>,
        ingress_peer_addr: Option<&ClaAddress>,
        stream: &mut dyn Receiver<Segment>,
    ) -> Acceptance {
        let metadata = BundleMetadata::ingress(
            ingress_cla,
            ingress_peer_node.cloned(),
            ingress_peer_addr.cloned(),
        );

        match self.process_received_bundle(stream, metadata).await {
            Received::Dispatched | Received::Disposed => Acceptance::Accepted,
            Received::Refused => Acceptance::Refused,
        }
    }

    /// Every caller hands the bundle as a segment stream, and the spool
    /// saves an admitted bundle fresh: `metadata.storage_name` must be
    /// unset, and a caller replaying pre-stored bytes owns that copy's
    /// cleanup.
    #[cfg_attr(feature = "instrument", instrument(skip_all))]
    pub(super) async fn process_received_bundle(
        &self,
        stream: &mut dyn Receiver<Segment>,
        mut metadata: BundleMetadata,
    ) -> Received {
        let (verified, headers, tail, bcb_ops) = match parse_headers(
            stream,
            self.max_bundle_size_wire(),
            self.filters.ingress.peek,
            self.key_provider(),
        )
        .await
        {
            Ok(parts) => parts,
            Err(HeaderFailure::Cancelled) => {
                debug!("Bundle stream cancelled mid-header; refused");
                return Received::Refused;
            }
            Err(HeaderFailure::TooLarge { size, max }) => {
                debug!(size, max, "Bundle exceeds max_bundle_size; refused");
                return Received::Refused;
            }
            Err(HeaderFailure::Invalid { report, .. }) => {
                // A recoverable id reports the drop (RFC 9171 Sections 5.6 and
                // 5.10); a structural failure has none: the Section 4.1
                // discard.
                let reason = match report {
                    Some((bundle, reception, reason)) => {
                        self.report_bundle_reception(
                            &bundle,
                            metadata.received_at(),
                            reception,
                            Some(reason),
                        )
                        .await;
                        reason
                    }
                    None => ReasonCode::BlockUnintelligible,
                };
                count_received_dropped(&reason);
                return Received::Disposed;
            }
        };

        let unrecognised = verified.bundle.primary.flags.unrecognised;
        if unrecognised != 0 {
            debug!(
                bundle_id = %verified.bundle.primary.id,
                flags = %format_args!("{unrecognised:#x}"),
                "Bundle primary block has unrecognised flag bits set"
            );
        }

        if let Some(reason) = verified.gate_reason(metadata.received_at()) {
            count_received_dropped(&reason);
            if let ReasonCode::LifetimeExpired = reason {
                // RFC 9171 Section 5.10 deletion reports are for bundles that
                // expire in custody; one that arrives expired is treated as if
                // it never arrived.
                debug!("Bundle arrived already expired; dropped");
                return Received::Disposed;
            }
            self.report_bundle_reception(
                &verified.bundle,
                metadata.received_at(),
                verified.report,
                Some(reason),
            )
            .await;
            return Received::Disposed;
        }

        if let Some(reason) = self.rfc9171_gate_reason(&verified) {
            count_received_dropped(&reason);
            self.report_bundle_reception(
                &verified.bundle,
                metadata.received_at(),
                verified.report,
                Some(reason),
            )
            .await;
            return Received::Disposed;
        }

        let HeaderVerify {
            bundle,
            extensions,
            to_remove,
            report,
            deferred_verifiers,
        } = verified;
        metadata.extensions = extensions;

        // Born at `Dispatching`, the status it is persisted at: nothing
        // observes the record before the single insert.
        let bundle = Bundle {
            bpv7: bundle,
            metadata,
            status: BundleStatus::Dispatching,
        };

        debug_assert!(bundle.metadata.storage_name.is_none());

        // The gate settles before the payload drains, so a rejected arrival
        // has spooled nothing.
        let Some(Admitted {
            mut bundle,
            decision,
        }) = self
            .decide_at_gate(bundle, headers.clone(), &bcb_ops, report)
            .await
        else {
            return Received::Disposed;
        };

        let payload_start = bundle.bpv7.blocks.get(&1).map_or(headers.len(), |b| {
            usize::try_from(b.payload_range().start)
                .expect("parse bounds pre-payload offsets to usize")
        });
        let mut tail_rx =
            ValidatingReceiver::new(stream, tail, deferred_verifiers, headers, payload_start);

        let max_size = self.max_bundle_size_mem();
        let outcome = self.store.save_stream(&mut tail_rx, max_size).await;

        // A save the verdict rejects was staged before the verdict settled:
        // the discard half of the streaming contract.
        let outcome = match outcome {
            Ok((storage_name, len)) => match tail_rx.finish() {
                Ok(()) => Ok((storage_name, len)),
                Err(failure) => {
                    self.store.delete_data(&storage_name).await;
                    Err(failure)
                }
            },
            // A cancelled drain is the decorator failing a pull, its verdict
            // latched first; the defensive bound cannot trip.
            Err(ConcatError::Cancelled | ConcatError::TooLarge { .. }) => Err(tail_rx
                .finish()
                .err()
                .unwrap_or(ValidationFailure::Truncated)),
        };

        let (storage_name, data_len) = match outcome {
            Ok(saved) => saved,
            Err(failure) => {
                let Some(reason) = failure.reason_code() else {
                    // A refusal is never reported: the peer retains custody.
                    debug!("Truncated payload; refused");
                    return Received::Refused;
                };
                debug!(%failure, "Streamed payload rejected");
                count_received_dropped(&reason);
                self.report_bundle_reception(
                    &bundle.bpv7,
                    bundle.metadata.received_at(),
                    report,
                    Some(reason),
                )
                .await;
                return Received::Disposed;
            }
        };
        bundle.metadata.storage_name = Some(storage_name.clone());

        // Sorted for a deterministic persisted order.
        let mut to_remove: Vec<u64> = to_remove.into_iter().collect();
        to_remove.sort_unstable();
        bundle.metadata.to_remove = to_remove;

        metrics::counter!("bpa.bundle.received").increment(1);
        metrics::counter!("bpa.bundle.received.bytes").increment(data_len as u64);

        // RFC 9171 Section 5.6 reports on reception, so a duplicate is still
        // reported.
        self.report_bundle_reception(&bundle.bpv7, bundle.metadata.received_at(), report, None)
            .await;

        // The atomic duplicate check; the gate's `seen_recently` probe is
        // advisory. A duplicate invalid bundle is not deduplicated
        // (bpa/docs/TODO.md, "Tombstone-on-reject suppression").
        if !self.store.insert_metadata(&bundle).await {
            metrics::counter!("bpa.bundle.received.duplicate").increment(1);
            self.store.delete_data(&storage_name).await;
            return Received::Disposed;
        }

        metrics::gauge!("bpa.bundle.status", "state" => status_label(&bundle.status))
            .increment(1.0);

        // Fresh arrivals do not transit the dispatch queue; a crash between
        // the insert and this call recovers through restart's `Dispatching`
        // arm.
        self.execute_admitted(bundle, decision).await;
        Received::Dispatched
    }

    /// Settles before the payload drains: a rejection (`None`) has spooled
    /// nothing, and is counted and reported here.
    async fn decide_at_gate(
        &self,
        bundle: Bundle,
        headers: Bytes,
        bcb_ops: &HashMap<u64, OperationSet>,
        report: ReceptionReport,
    ) -> Option<Admitted> {
        // A replay is DoS-shaped, so a recently committed id settles for a
        // cache lookup; reception is still reported (RFC 9171 Section 5.6).
        if self.store.seen_recently(bundle.id()) {
            debug!("Duplicate bundle detected at the ingress gate");
            metrics::counter!("bpa.bundle.received.duplicate").increment(1);
            self.report_bundle_reception(&bundle.bpv7, bundle.metadata.received_at(), report, None)
                .await;
            return None;
        }

        // On the resident prefix; a Classifier's metadata deltas survive in
        // every outcome.
        let bundle = if self.filters.has_ingress() {
            match self
                .filters
                .run_ingress(bundle, headers, bcb_ops, &*self.key_provider)
            {
                ChainOutcome::Continue(bundle, _) => bundle,
                ChainOutcome::Drop(bundle, reason) => {
                    let label = reason.unwrap_or(ReasonCode::NoAdditionalInformation);
                    count_received_dropped(&label);
                    self.report_bundle_reception(
                        &bundle.bpv7,
                        bundle.metadata.received_at(),
                        report,
                        reason,
                    )
                    .await;
                    return None;
                }
            }
        } else {
            bundle
        };

        // After the chain, so a filter Drop keeps precedence and a
        // Classifier's routing inputs precede the lookup; doomed traffic is
        // never persisted.
        let decision = self.rib.decide(&bundle);
        if let Some(DispatchAction::Drop(reason)) = decision.action {
            let label = reason.unwrap_or(ReasonCode::NoAdditionalInformation);
            count_received_dropped(&label);
            // A reasonless Drop is silent: not even the reception report.
            match reason {
                Some(reason) => {
                    debug!(?reason, "Route lookup drops the bundle at the ingress gate");
                    self.report_bundle_reception(
                        &bundle.bpv7,
                        bundle.metadata.received_at(),
                        report,
                        Some(reason),
                    )
                    .await;
                }
                None => debug!("Route lookup silently drops the bundle at the ingress gate"),
            }
            return None;
        }

        Some(Admitted { bundle, decision })
    }

    pub(super) fn rfc9171_gate_reason(&self, verified: &HeaderVerify) -> Option<ReasonCode> {
        // RFC 9171 Section 4.3.1: a CRC is required unless a BIB targets the
        // primary block; `Maybe` coverage counts as protected.
        if self.primary_block_integrity
            && let Some(primary_block) = verified.bundle.blocks.get(&0)
            && matches!(verified.bundle.primary.crc_type, CrcType::None)
            && matches!(primary_block.bib, BibCoverage::None)
        {
            debug!("Rejecting bundle: primary block has no integrity protection (no CRC, no BIB)");
            return Some(ReasonCode::BlockUnintelligible);
        }

        // RFC 9171 Section 4.4.2: a zero creation time requires a Bundle Age
        // block.
        if self.bundle_age_required
            && !verified.bundle.primary.id.timestamp.is_clocked()
            && verified.extensions.age.is_none()
        {
            debug!("Rejecting bundle: no clock in creation timestamp and no Bundle Age block");
            return Some(ReasonCode::LifetimeExpired);
        }

        None
    }
}
