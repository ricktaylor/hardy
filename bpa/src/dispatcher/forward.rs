use hardy_bpv7::{
    block::{Flags as BlockFlags, Type as BlockType},
    bundle::Id,
    editor::Error as EditorError,
    hop_info::HopInfo,
};
use hardy_cbor::encode::emit;
use time::OffsetDateTime;

use super::*;
use crate::cla::{self, ClaAddress, ForwardBundleResult, TransferOutcome, registry};

impl Dispatcher {
    #[cfg_attr(feature = "instrument", instrument(skip(self,cla,bundle),fields(bundle.id = %bundle.id())))]
    pub async fn forward_bundle(
        &self,
        cla: &dyn cla::Cla,
        peer: u32,
        lane: Option<u32>,
        cla_addr: &ClaAddress,
        bundle: Bundle,
    ) {
        // The egress channel only delivers this queue's assignments, so any
        // other status is a stale copy whose owner resolves it elsewhere.
        let BundleStatus::ForwardPending { next_hop, .. } = &bundle.status else {
            debug!("Bundle reached forwarding without a queue assignment, dropping copy");
            return;
        };
        let next_hop = next_hop.clone();

        let Some((mut bundle, data)) = self.load_data_or_drop(bundle).await else {
            return;
        };

        let seen = self.rib.table_snapshot();

        // The reaper defers an in-flight hand-off, so an expired bundle is
        // resolved as the reaper would resolve it.
        if bundle.has_expired() {
            return self.drop_bundle(bundle, ReasonCode::LifetimeExpired).await;
        }

        // The egress channel is at-least-once, so a duplicate copy must lose
        // the swap. The claim precedes the in-memory rewrite: a deferred
        // outcome can arrive the instant the CLA accepts, and
        // `transfer_outcome` honours only ForwardAckPending.
        if !self
            .store
            .swap_status(&mut bundle, &BundleStatus::ForwardAckPending { peer })
            .await
        {
            debug!("Bundle already claimed for forwarding or swept, skipping offer");
            return;
        }

        self.resolve_offer(
            OfferKind::Forward,
            self.offer_to_cla(cla, peer, lane, cla_addr, next_hop, bundle, data, seen)
                .await,
        )
        .await
    }

    /// Runs strictly inside the `ForwardAckPending` claim: every exit is an
    /// [`OfferOutcome`] the caller resolves, so the claim cannot dangle.
    #[expect(
        clippy::too_many_arguments,
        reason = "the offer carries the claim's inputs"
    )]
    async fn offer_to_cla(
        &self,
        cla: &dyn cla::Cla,
        peer: u32,
        lane: Option<u32>,
        cla_addr: &ClaAddress,
        next_hop: Eid,
        mut bundle: Bundle,
        data: Bytes,
        seen: RibSnapshot,
    ) -> OfferOutcome {
        // The deferred removals apply before the Rewriters, so the strip can
        // never delete a Rewriter's insert into a removed block's number.
        let data = self.strip_removed_blocks(&mut bundle, data);

        // Egress edits are in-memory only: a failed send returns the bundle
        // to Waiting, and the chain runs again for the next attempt.
        let (mut bundle, data) =
            self.filters
                .run_egress(bundle, data, &next_hop, &*self.key_provider);

        // The per-hop writes follow the Rewriters, so they supersede a
        // Rewriter's edit to those blocks. A re-dispatch re-enters from the
        // persisted record (see `park_bundle`), so no exit restores the
        // stored block map.
        let mut data = match self.update_extension_blocks(&bundle, data, &next_hop) {
            Ok((new_bundle, data)) => {
                bundle.bpv7.blocks = new_bundle.blocks;
                data
            }
            Err(PerHopRefusal::ProtectedPrimary) => {
                debug!(
                    %next_hop,
                    "Legacy next hop needs a re-encoded primary, which a BPSec operation covers"
                );
                return OfferOutcome::Dropped(
                    bundle,
                    Some(ReasonCode::UnexpectedSecurityOperation),
                );
            }
            Err(PerHopRefusal::Covered(e)) => {
                warn!(error = %e, "Failed to update extension blocks");
                return OfferOutcome::Parked(bundle, BundleStatus::Waiting, seen);
            }
        };

        let total_len = data.len() as u64;
        match cla
            .forward(lane, cla_addr, bundle.id(), total_len, &mut data)
            .await
        {
            Ok(ForwardBundleResult::Sent) => OfferOutcome::Completed(bundle),
            Ok(ForwardBundleResult::Accepted) => OfferOutcome::Detached(bundle),
            Ok(ForwardBundleResult::NoNeighbour) => {
                // Link-scoped evidence: the whole peer queue awaits a fresh
                // routing decision. The sweep touches only ForwardPending,
                // never this claimed bundle.
                debug!(
                    peer,
                    "CLA indicates neighbour has gone, clearing queue assignment"
                );
                self.store.reset_peer_queue(peer).await;
                OfferOutcome::Parked(bundle, BundleStatus::Waiting, seen)
            }
            Err(e) => {
                metrics::counter!("bpa.bundle.forwarding.failed").increment(1);
                debug!(peer, error = %e, "Failed to forward bundle, returning it to Waiting");

                // Bundle-scoped evidence: only this bundle is parked. A
                // synchronous failure can be deterministic and instantaneous,
                // so re-dispatching inline could spin; `park_bundle`
                // re-dispatches at most once, on a routing event.
                OfferOutcome::Parked(bundle, BundleStatus::Waiting, seen)
            }
        }
    }

    /// Resolves a deferred transfer outcome for a bundle `cla` answered
    /// `Accepted`. The snapshot checks only filter; the status-conditioned
    /// swap is the arbiter.
    #[cfg_attr(feature = "instrument", instrument(skip_all, fields(bundle.id = %bundle_id)))]
    pub async fn transfer_outcome(
        &self,
        cla: &registry::Cla,
        bundle_id: &Id,
        outcome: TransferOutcome,
    ) {
        let Some(mut bundle) = self.store.get_metadata(bundle_id).await else {
            debug!("Transfer outcome for unknown bundle, ignored");
            return;
        };

        let BundleStatus::ForwardAckPending { peer } = bundle.status else {
            debug!(
                status = ?bundle.status,
                "Transfer outcome for a bundle that is not awaiting one, ignored"
            );
            return;
        };

        if !cla.owns_peer(peer) {
            debug!(
                peer,
                "Transfer outcome from a CLA that does not own the peer, ignored"
            );
            return;
        }

        // A completion must not hop through Dispatching: the dispatch
        // queue's storage poller recovers that status mid-resolution and
        // drives a duplicate transmission after delivery.
        match outcome {
            TransferOutcome::Completed => {
                self.resolve_offer(OfferKind::Forward, OfferOutcome::Completed(bundle))
                    .await
            }
            TransferOutcome::Failed => {
                if !self
                    .store
                    .swap_status(&mut bundle, &BundleStatus::Dispatching)
                    .await
                {
                    debug!("Transfer outcome lost the resolution race, ignored");
                    return;
                }

                metrics::counter!("bpa.bundle.forwarding.failed").increment(1);

                // Bundle-scoped evidence: the routing decision is re-run now,
                // and dispatch parks the bundle in Waiting itself if no route
                // remains.
                self.resolve_offer(OfferKind::Forward, OfferOutcome::Redispatch(bundle))
                    .await
            }
        }
    }

    /// The bytes were validated at ingress, so a failure other than a
    /// [`PerHopRefusal`] is a BPA bug or storage corruption, and fatal.
    #[cfg_attr(feature = "instrument", instrument(skip_all,fields(bundle.id = %bundle.id())))]
    fn update_extension_blocks(
        &self,
        bundle: &Bundle,
        source_data: Bytes,
        next_hop: &Eid,
    ) -> Result<(Bpv7Bundle, Bytes), PerHopRefusal> {
        // The cached extension fields are read, never written back: the
        // rewrite is per-attempt and in-memory, and the reaper's expiry watch
        // wants the un-bumped age.
        let Parsed {
            data: source_data,
            bundle: raw,
            ..
        } = parse(source_data).trace_expect("The per-hop rewrite's bytes do not decode");

        let legacy = self.ipn_legacy_peers.iter().any(|p| p.matches(next_hop));

        // RFC 9171 Sections 4.2.3 and 4.2.4: an admin-record or anonymous
        // bundle's blocks may not request a report on failure.
        let report_on_failure = !bundle.primary().forbids_report_on_failure();

        // `insert_block` strips a replaced block from any plaintext BIB that
        // covers it: Hardy's relay policy within the waypoint latitude of
        // RFC 9172 Section 3.1, as both writes are MUSTs (RFC 9171 Section
        // 5.4) and no operation over the old body survives. A block the
        // editor cannot safely update (BCB-covered) refuses, and the caller
        // parks the bundle.
        let covered = |(_, e)| PerHopRefusal::Covered(e);

        let mut editor = Editor::new(&raw, &source_data)
            .insert_block(BlockType::PreviousNode)
            .map_err(covered)?
            .with_flags(BlockFlags {
                report_on_failure,
                ..Default::default()
            })
            .with_data(
                emit(
                    &self
                        .node_ids
                        .get_admin_endpoint(&bundle.primary().destination),
                )
                .0
                .into(),
            )
            .rebuild();

        // RFC 9171 Section 4.4.3: the increment is a SHOULD, so a Hop Count
        // block the editor refuses travels unchanged.
        if let Some(hop_count) = &bundle.metadata.extensions.hop_count {
            editor = match editor.insert_block(BlockType::HopCount) {
                Ok(block) => block
                    .with_flags(BlockFlags {
                        report_on_failure,
                        must_replicate: true,
                        ..Default::default()
                    })
                    .with_data(
                        emit(&HopInfo {
                            limit: hop_count.limit,
                            count: hop_count.count.saturating_add(1),
                        })
                        .0
                        .into(),
                    )
                    .rebuild(),
                Err((editor, e)) => {
                    debug!(error = %e, "Hop Count block travels unchanged");
                    editor
                }
            };
        }

        if bundle.metadata.extensions.age.is_some() || !bundle.id().timestamp.is_clocked() {
            let bundle_age = (OffsetDateTime::now_utc() - bundle.creation_time())
                .whole_milliseconds()
                .clamp(0, u64::MAX as i128) as u64;

            editor = editor
                .insert_block(BlockType::BundleAge)
                .map_err(covered)?
                .with_flags(BlockFlags {
                    report_on_failure,
                    must_replicate: true,
                    ..Default::default()
                })
                .with_data(emit(&bundle_age).0.into())
                .rebuild();
        }

        // Wire adaptation only: the caller installs the rebuilt block map but
        // never the rebuilt primary, so the bundle id every store operation
        // is keyed on keeps the canonical encoding. The editor refuses while
        // a BIB covers the primary, judged after the writes above stripped
        // the blocks they rewrote from their BIBs.
        if legacy {
            if let Eid::Ipn {
                fqnn,
                service_number,
            } = &bundle.id().source
            {
                editor = match editor.with_source(Eid::LegacyIpn {
                    fqnn: *fqnn,
                    service_number: *service_number,
                }) {
                    Err((
                        _,
                        EditorError::PrimaryBlockHasBib | EditorError::PrimaryInSecurityScope(_),
                    )) => return Err(PerHopRefusal::ProtectedPrimary),
                    result => result
                        .map_err(|(_, e)| e)
                        .trace_expect("The legacy re-encode of the source failed"),
                };
            }
            if let Eid::Ipn {
                fqnn,
                service_number,
            } = &bundle.primary().destination
            {
                editor = match editor.with_destination(Eid::LegacyIpn {
                    fqnn: *fqnn,
                    service_number: *service_number,
                }) {
                    Err((
                        _,
                        EditorError::PrimaryBlockHasBib | EditorError::PrimaryInSecurityScope(_),
                    )) => return Err(PerHopRefusal::ProtectedPrimary),
                    result => result
                        .map_err(|(_, e)| e)
                        .trace_expect("The legacy re-encode of the destination failed"),
                };
            }
        }

        let (new_bundle, chunks) = editor
            .rebuild_bundle()
            .trace_expect("The per-hop rewrite failed to rebuild the bundle");

        Ok((new_bundle, Chunk::flatten_bytes(chunks, source_data)))
    }
}

/// The reason the per-hop rewrite produced no bundle for this attempt.
#[derive(Debug)]
enum PerHopRefusal {
    /// A BPSec operation covers the primary block the legacy re-encode
    /// would change: deterministic for this next hop.
    ProtectedPrimary,
    /// A per-hop block is under BPSec coverage the keyless rewrite cannot
    /// safely update.
    Covered(EditorError),
}

#[cfg(test)]
mod tests {
    use core::time::Duration;

    use hardy_bpv7::{
        bpsec::no_keys, builder::Builder, creation_timestamp::CreationTimestamp, dtn_time::DtnTime,
    };

    use super::*;
    use crate::{
        bundle::parse::parse_validate_with_provider,
        dispatcher::tests::{RecordingCla, dispatcher, insert_stored},
        storage::{BundleMemStorage, MetadataMemStorage, MetadataStorage},
    };

    // A direct call: a bundle that expired while queued arrives from the
    // in-memory buffer, past the storage poller's expiry filter.
    #[tokio::test]
    async fn expired_queued_bundle_is_never_offered() {
        let metadata_store = Arc::new(MetadataMemStorage::new(None));
        let data_store = Arc::new(BundleMemStorage::new(None, None));
        let dispatcher = dispatcher(metadata_store.clone(), data_store.clone()).await;

        let past = OffsetDateTime::now_utc() - time::Duration::hours(1);
        let timestamp = CreationTimestamp::from_parts(Some(DtnTime::saturating_from(past)), 1);
        let (_, data) = Builder::new("ipn:0.2.1".parse().unwrap(), "ipn:0.3.2".parse().unwrap())
            .with_lifetime(Duration::from_secs(60))
            .with_payload(b"expired in queue".to_vec().into())
            .build(timestamp)
            .unwrap();
        let bundle = insert_stored(
            &*metadata_store,
            &*data_store,
            Bytes::from(data),
            BundleStatus::ForwardPending {
                peer: 7,
                queue: 0,
                next_hop: "ipn:0.3.0".parse().unwrap(),
            },
        )
        .await;
        let bundle_id = bundle.id().clone();

        let (cla, offers_rx) = RecordingCla::new();
        dispatcher
            .forward_bundle(
                &*cla,
                7,
                None,
                &ClaAddress::Private("peer".as_bytes().into()),
                bundle,
            )
            .await;

        assert!(
            offers_rx.try_recv().is_err(),
            "an expired bundle must never be offered to the CLA"
        );
        assert!(
            metadata_store.get(&bundle_id).await.unwrap().is_none(),
            "the expired bundle is resolved terminally as LifetimeExpired"
        );
    }

    // A direct call: a panic inside a running BPA aborts the test process.
    #[tokio::test]
    #[should_panic(expected = "The per-hop rewrite's bytes do not decode")]
    async fn undecodable_per_hop_bytes_are_fatal() {
        let dispatcher = dispatcher(
            Arc::new(MetadataMemStorage::new(None)),
            Arc::new(BundleMemStorage::new(None, None)),
        )
        .await;
        let (_, data) = Builder::new("ipn:0.2.1".parse().unwrap(), "ipn:0.3.2".parse().unwrap())
            .with_payload(b"truncated in storage".to_vec().into())
            .build(CreationTimestamp::now())
            .unwrap();
        let data = Bytes::from(data);
        let bundle = Bundle {
            bpv7: parse_validate_with_provider(data.clone(), no_keys).unwrap(),
            metadata: BundleMetadata::originated(),
            status: BundleStatus::ForwardAckPending { peer: 7 },
        };

        let _ = dispatcher.update_extension_blocks(
            &bundle,
            data.slice(..data.len() - 1),
            &"ipn:0.3.0".parse().unwrap(),
        );
    }
}
