use alloc::sync::Arc;
use core::ops::Range;

use futures::{FutureExt, join, select_biased};
use hardy_async::channel::bounded;
use hardy_bpv7::{
    bundle::Id,
    editor::{Chunk, Editor},
    parse::{Parsed, parse},
};
use time::OffsetDateTime;
use trace_err::*;
use tracing::debug;

use super::store::Store;
use crate::{
    Bytes, HashMap,
    bundle::{Bundle, BundleStatus, Origin},
    otel_metrics::status_label,
};

/// The outcome of [`Store::adu_reassemble`].
pub enum ReassemblyResult {
    /// Not all sibling fragments have arrived; the fragment data is still in
    /// storage, and the caller parks the bundle as `AduFragment`.
    NotReady,
    /// All fragments arrived and the ADU was reassembled. `received_at` and
    /// `origin` are the earliest fragment's: a later arrival time would
    /// under-age a no-clock source's bundle by the whole reassembly window.
    Done {
        storage_name: Arc<str>,
        data: Bytes,
        received_at: OffsetDateTime,
        origin: Origin,
    },
    /// All fragments arrived but reassembly failed on corrupt or misaligned
    /// data. The fragment data is already deleted; the caller drops the
    /// trigger bundle.
    Failed,
}

struct FragmentSet {
    received_at: OffsetDateTime,
    origin: Origin,
    adus: HashMap<u64, (Id, Arc<str>, Range<usize>)>,
}

impl Store {
    pub async fn adu_reassemble(&self, bundle: &Bundle) -> ReassemblyResult {
        let status = BundleStatus::AduFragment {
            source: bundle.id().source.clone(),
            timestamp: bundle.id().timestamp.clone(),
        };

        let Some(fragments) = self.poll_fragments(bundle, &status).await else {
            return ReassemblyResult::NotReady;
        };

        let result = self.reassemble(&fragments).await;

        // A failed set is never retried, so its fragments go too.
        for (bundle_id, storage_name, _) in fragments.adus.values() {
            self.delete_data(storage_name).await;
            self.tombstone_metadata(bundle_id).await;
            // The trigger fragment was never parked as AduFragment.
            let state = if bundle_id == bundle.id() {
                status_label(&bundle.status)
            } else {
                status_label(&status)
            };
            metrics::gauge!("bpa.bundle.status", "state" => state).decrement(1.0);
        }

        match result {
            Some((storage_name, data)) => ReassemblyResult::Done {
                storage_name,
                data,
                received_at: fragments.received_at,
                origin: fragments.origin,
            },
            None => ReassemblyResult::Failed,
        }
    }

    async fn poll_fragments(&self, bundle: &Bundle, status: &BundleStatus) -> Option<FragmentSet> {
        let cancel_token = self.tasks.cancel_token().clone();

        let source = bundle.id().source.clone();
        let timestamp = bundle.id().timestamp.clone();
        let fragment_info = bundle
            .id()
            .fragment_info
            .as_ref()
            .trace_expect("adu_reassemble is called only with a fragment");

        let total_adu_len = fragment_info.total_adu_length;
        let r = bundle
            .bpv7
            .blocks
            .get(&1)
            .trace_expect("a parsed bundle has a payload block")
            .payload_range();
        let (Ok(start), Ok(end)) = (usize::try_from(r.start), usize::try_from(r.end)) else {
            return None;
        };
        let payload: Range<usize> = start..end;

        let mut adu_totals = payload.len() as u64;
        let mut results = FragmentSet {
            received_at: bundle.metadata.received_at(),
            origin: bundle.metadata.origin().clone(),
            adus: [(
                fragment_info.offset,
                (
                    bundle.id().clone(),
                    bundle
                        .metadata
                        .storage_name
                        .clone()
                        .trace_expect("a stored bundle has a storage name"),
                    payload.clone(),
                ),
            )]
            .into(),
        };

        let (stream, rx) = bounded::<Bundle>(16);

        join!(
            async {
                self.metadata_storage
                    .poll_adu_fragments(&stream, status)
                    .await
                    .trace_expect("Failed to poll store for fragmented bundles");
                drop(stream);
            },
            async {
                loop {
                    select_biased! {
                        bundle = rx.recv().fuse() => {
                            let Ok(bundle) = bundle else {
                                // `>=`, not `==`: an over-long set is reported
                                // ready so re-dispatch handles it as invalid.
                                break (adu_totals >= total_adu_len).then_some(results);
                            };

                            if source == bundle.id().source &&
                                timestamp == bundle.id().timestamp &&
                                let Some(fragment_info) = &bundle.bpv7.primary.id.fragment_info
                            {
                                let r = bundle
                                    .bpv7
                                    .blocks
                                    .get(&1)
                                    .trace_expect("a parsed bundle has a payload block")
                                    .payload_range();
                                let (Ok(start), Ok(end)) =
                                    (usize::try_from(r.start), usize::try_from(r.end))
                                else {
                                    continue;
                                };
                                let payload: Range<usize> = start..end;

                                adu_totals = adu_totals.saturating_add(payload.len() as u64);

                                let received_at = bundle.metadata.received_at();
                                if received_at < results.received_at {
                                    results.received_at = received_at;
                                    results.origin = bundle.metadata.origin().clone();
                                }
                                results.adus.insert(fragment_info.offset,
                                    (
                                        bundle.bpv7.primary.id,
                                        bundle.metadata
                                            .storage_name
                                            .trace_expect("a stored bundle has a storage name"),
                                        payload.clone()
                                    )
                                );
                            }
                        },
                        _ = cancel_token.cancelled().fuse() => {
                            break None;
                        }
                    }
                }
            }
        )
        .1
    }

    async fn reassemble(&self, results: &FragmentSet) -> Option<(Arc<str>, Bytes)> {
        let first = results.adus.get(&0).or_else(|| {
            debug!(
                "Series of fragments with no offset 0 fragment found: {:?}",
                results.adus.values().next().map(|v| &v.0)
            );
            None
        })?;

        let bundle = self.get_metadata(&first.0).await?;
        let old_data = self
            .load_data(
                bundle
                    .metadata
                    .storage_name
                    .as_ref()
                    .trace_expect("a stored bundle has a storage name"),
            )
            .await?;

        let total_adu_length = first
            .0
            .fragment_info
            .as_ref()
            .trace_expect("a fragment set holds only fragments")
            .total_adu_length;

        // The lengths and offsets are wire-derived u64s: the range arithmetic
        // stays in u64 and narrows only once proven in range (C31).
        let Ok(adu_len) = usize::try_from(total_adu_length) else {
            debug!(
                "Total ADU length {total_adu_length} is not addressable: {:?}",
                first.0
            );
            return None;
        };

        // Summing the payload lengths instead would accept overlapping
        // fragments and deliver the gaps as zero-filled payload.
        let mut extents = results
            .adus
            .iter()
            .map(|(offset, (_, _, payload))| (*offset, payload.len() as u64))
            .collect::<Vec<_>>();
        extents.sort_unstable();
        let mut covered: u64 = 0;
        for (offset, len) in extents {
            if offset != covered {
                debug!(
                    "Fragment at offset {offset} {} covered length {covered}: {:?}",
                    if offset > covered {
                        "leaves a gap below"
                    } else {
                        "overlaps"
                    },
                    first.0
                );
                return None;
            }
            covered = covered.saturating_add(len);
        }
        if covered != total_adu_length {
            debug!(
                "Total reassembled ADU does not match fragment info: {:?}",
                first.0
            );
            return None;
        }

        let mut new_data: Vec<u8> = vec![0; adu_len];

        {
            let len = first.2.len();
            if len > adu_len {
                debug!("Fragment 0 extends beyond total ADU length: {}", first.0);
                return None;
            }
            // The range is stored metadata; the loaded bytes are ground truth.
            let Some(payload) = old_data.get(first.2.clone()) else {
                debug!(
                    "Fragment 0 payload range exceeds its stored data: {}",
                    first.0
                );
                return None;
            };
            new_data[..len].copy_from_slice(payload);
        }

        for (bundle_id, storage_name, payload) in results.adus.values() {
            if *storage_name == first.1 {
                continue;
            }

            let fi = bundle_id
                .fragment_info
                .as_ref()
                .trace_expect("a fragment set holds only fragments");
            if fi.total_adu_length != total_adu_length {
                debug!(
                    "Total ADU length mismatch during fragment reassembly detected: {bundle_id}"
                );
                return None;
            }

            let len = payload.len();
            if fi.offset.saturating_add(len as u64) > total_adu_length {
                debug!("Fragment extends beyond total ADU length: {bundle_id}");
                return None;
            }
            let Ok(offset) = usize::try_from(fi.offset) else {
                debug!("Fragment offset is not addressable: {bundle_id}");
                return None;
            };

            let data = self.load_data(storage_name).await?;
            let Some(adu) = data.get(payload.clone()) else {
                debug!("Fragment payload range exceeds its stored data: {bundle_id}");
                return None;
            };
            new_data[offset..offset + len].copy_from_slice(adu);
        }

        // The editor needs a `&Bundle`.
        let (old_data, raw) = match parse(old_data) {
            Ok(Parsed {
                data: buf,
                bundle: b,
                ..
            }) => (buf, b),
            Err(e) => {
                debug!("Failed to re-parse stored bundle: {e}");
                return None;
            }
        };
        let mut editor = Editor::new(&raw, &old_data);
        editor = match editor.with_fragment_info(None) {
            Ok(e) => e,
            Err((_, e)) => {
                debug!("Failed to clear fragment info: {e}");
                return None;
            }
        };

        let chunks = match editor.update_block(1) {
            Err((_, e)) => {
                debug!("Missing payload block?: {e}");
                return None;
            }
            Ok(b) => match b.with_data(new_data.into()).rebuild().rebuild() {
                Err(e) => {
                    debug!("Failed to rebuild bundle: {e}");
                    return None;
                }
                Ok(chunks) => chunks,
            },
        };

        let new_data = Chunk::flatten_bytes(chunks, old_data);
        let new_storage_name = self.save_data(new_data.clone()).await;
        Some((new_storage_name, new_data))
    }
}

#[cfg(test)]
mod tests {
    use alloc::borrow::Cow;
    use core::num::NonZeroUsize;

    // `Bundle` is the BPA's record; the wire bundle takes the workspace alias.
    use hardy_bpv7::{
        builder::Builder,
        bundle::{Bundle as Bpv7Bundle, FragmentInfo},
        creation_timestamp::CreationTimestamp,
        eid::Eid,
    };

    use super::*;
    use crate::{
        bundle::{BundleMetadata, tests::test_bundle_with_id},
        storage::{BundleMemStorage, MetadataMemStorage},
    };

    fn make_store() -> Store {
        Store::new(
            NonZeroUsize::new(16).unwrap(),
            Arc::new(MetadataMemStorage::new(None)),
            Arc::new(BundleMemStorage::new(None, None)),
        )
    }

    fn make_id(source: &str, ts: &CreationTimestamp, offset: u64, total_adu_length: u64) -> Id {
        Id {
            source: source.parse().unwrap(),
            timestamp: ts.clone(),
            fragment_info: Some(FragmentInfo {
                offset,
                total_adu_length,
            }),
        }
    }

    async fn store_bytes(store: &Store, data: &[u8]) -> Arc<str> {
        store.save_data(Bytes::from(data.to_vec())).await
    }

    // A structural parse is enough for bytes the test built itself.
    fn bundle_from_bytes(data: &[u8]) -> Bpv7Bundle {
        let Parsed { bundle, .. } = parse(Bytes::copy_from_slice(data)).unwrap();
        bundle
    }

    async fn store_fragment_metadata(store: &Store, id: &Id, storage_name: &Arc<str>) {
        let mut bundle = test_bundle_with_id(id.clone(), "ipn:0.2.1");
        bundle.metadata.storage_name = Some(storage_name.clone());
        store.insert_metadata(&bundle).await;
    }

    #[tokio::test]
    async fn reassemble_rejects_missing_first_fragment() {
        let store = make_store();
        let ts = CreationTimestamp::now();
        let id = make_id("ipn:0.1.1", &ts, 5, 10);

        let fragments = FragmentSet {
            received_at: OffsetDateTime::now_utc(),
            origin: Origin::Originated,
            adus: [(5, (id, "unused".into(), 0..5))].into(),
        };

        let result = store.reassemble(&fragments).await;
        assert!(
            result.is_none(),
            "Should reject FragmentSet without offset 0"
        );
    }

    #[tokio::test]
    async fn reassemble_rejects_adu_length_mismatch() {
        let store = make_store();
        let ts = CreationTimestamp::now();

        let data = b"HelloWorld";
        let name0 = store_bytes(&store, data).await;
        let name1 = store_bytes(&store, data).await;

        let id0 = make_id("ipn:0.1.1", &ts, 0, 10);
        let id1 = make_id("ipn:0.1.1", &ts, 5, 99); // mismatched total

        store_fragment_metadata(&store, &id0, &name0).await;

        let fragments = FragmentSet {
            received_at: OffsetDateTime::now_utc(),
            origin: Origin::Originated,
            adus: [(0, (id0, name0, 0..5)), (5, (id1, name1, 0..5))].into(),
        };

        let result = store.reassemble(&fragments).await;
        assert!(
            result.is_none(),
            "Should reject mismatched total_adu_length"
        );
    }

    #[tokio::test]
    async fn reassemble_rejects_fragment_beyond_bounds() {
        let store = make_store();
        let ts = CreationTimestamp::now();

        let data = b"HelloWorld";
        let name0 = store_bytes(&store, data).await;
        let name1 = store_bytes(&store, data).await;

        let id0 = make_id("ipn:0.1.1", &ts, 0, 10);
        let id1 = make_id("ipn:0.1.1", &ts, 8, 10);

        store_fragment_metadata(&store, &id0, &name0).await;

        let fragments = FragmentSet {
            received_at: OffsetDateTime::now_utc(),
            origin: Origin::Originated,
            adus: [(0, (id0, name0, 0..5)), (8, (id1, name1, 0..5))].into(),
        };

        let result = store.reassemble(&fragments).await;
        assert!(
            result.is_none(),
            "Should reject fragment extending beyond ADU length"
        );
    }

    #[tokio::test]
    async fn reassemble_rejects_first_fragment_range_beyond_stored_data() {
        let store = make_store();
        let ts = CreationTimestamp::now();

        let name0 = store_bytes(&store, b"Hello").await;
        let id0 = make_id("ipn:0.1.1", &ts, 0, 9);
        store_fragment_metadata(&store, &id0, &name0).await;

        let fragments = FragmentSet {
            received_at: OffsetDateTime::now_utc(),
            origin: Origin::Originated,
            adus: [(0, (id0, name0, 0..9))].into(),
        };

        let result = store.reassemble(&fragments).await;
        assert!(
            result.is_none(),
            "Should fail reassembly when the stored range exceeds the data"
        );
    }

    #[tokio::test]
    async fn reassemble_rejects_fragment_range_beyond_stored_data() {
        let store = make_store();
        let ts = CreationTimestamp::now();

        let name0 = store_bytes(&store, b"Hello").await;
        let name1 = store_bytes(&store, b"Wo").await;

        let id0 = make_id("ipn:0.1.1", &ts, 0, 10);
        let id1 = make_id("ipn:0.1.1", &ts, 5, 10);
        store_fragment_metadata(&store, &id0, &name0).await;

        let fragments = FragmentSet {
            received_at: OffsetDateTime::now_utc(),
            origin: Origin::Originated,
            adus: [(0, (id0, name0, 0..5)), (5, (id1, name1, 0..5))].into(),
        };

        let result = store.reassemble(&fragments).await;
        assert!(
            result.is_none(),
            "Should fail reassembly when a fragment's stored range exceeds its data"
        );
    }

    #[tokio::test]
    async fn reassemble_rejects_incomplete_coverage() {
        let store = make_store();
        let ts = CreationTimestamp::now();

        let data = b"HelloWorld";
        let name0 = store_bytes(&store, data).await;

        let id0 = make_id("ipn:0.1.1", &ts, 0, 10);

        store_fragment_metadata(&store, &id0, &name0).await;

        let fragments = FragmentSet {
            received_at: OffsetDateTime::now_utc(),
            origin: Origin::Originated,
            adus: [(0, (id0, name0, 0..5))].into(),
        };

        let result = store.reassemble(&fragments).await;
        assert!(
            result.is_none(),
            "Should reject when bytes_written < total_adu_length"
        );
    }

    // The payload lengths sum to the ADU length.
    #[tokio::test]
    async fn reassemble_rejects_overlapping_fragments() {
        let store = make_store();
        let ts = CreationTimestamp::now();

        let data = b"HelloWorld";
        let name0 = store_bytes(&store, data).await;
        let name1 = store_bytes(&store, data).await;

        let id0 = make_id("ipn:0.1.1", &ts, 0, 10);
        let id1 = make_id("ipn:0.1.1", &ts, 3, 10);

        store_fragment_metadata(&store, &id0, &name0).await;

        let fragments = FragmentSet {
            received_at: OffsetDateTime::now_utc(),
            origin: Origin::Originated,
            adus: [(0, (id0, name0, 0..5)), (3, (id1, name1, 0..5))].into(),
        };

        let result = store.reassemble(&fragments).await;
        assert!(
            result.is_none(),
            "Should reject overlapping fragments even when lengths sum to total"
        );
    }

    // A usize cast on a 32-bit target would wrap the offset into range.
    #[tokio::test]
    async fn reassemble_rejects_offset_beyond_u32() {
        let store = make_store();
        let ts = CreationTimestamp::now();

        let data = b"HelloWorld";
        let name0 = store_bytes(&store, data).await;
        let name1 = store_bytes(&store, data).await;

        let id0 = make_id("ipn:0.1.1", &ts, 0, 10);
        let id1 = make_id("ipn:0.1.1", &ts, 1 << 32, 10);

        store_fragment_metadata(&store, &id0, &name0).await;

        let fragments = FragmentSet {
            received_at: OffsetDateTime::now_utc(),
            origin: Origin::Originated,
            adus: [(0, (id0, name0, 0..5)), (1 << 32, (id1, name1, 0..5))].into(),
        };

        let result = store.reassemble(&fragments).await;
        assert!(
            result.is_none(),
            "Should reject fragment with offset beyond u32 range"
        );
    }

    #[tokio::test]
    async fn reassemble_basic_happy_path() {
        let store = make_store();
        let ts = CreationTimestamp::now();
        let source: Eid = "ipn:0.1.1".parse().unwrap();
        let dest: Eid = "ipn:0.2.1".parse().unwrap();
        let payload = b"HelloWorld";

        let (_complete_bundle, complete_data) = Builder::new(source.clone(), dest.clone())
            .with_payload(Cow::Borrowed(&payload[..]))
            .build(ts.clone())
            .unwrap();

        let Parsed {
            data: complete_data,
            bundle: raw_bundle,
            ..
        } = parse(Bytes::copy_from_slice(&complete_data)).unwrap();

        let frag0_data = Editor::new(&raw_bundle, &complete_data)
            .with_fragment_info(Some(FragmentInfo {
                offset: 0,
                total_adu_length: 10,
            }))
            .map_err(|(_, e)| e)
            .unwrap()
            .update_block(1)
            .map_err(|(_, e)| e)
            .unwrap()
            .with_data(Cow::Borrowed(&b"Hello"[..]))
            .rebuild()
            .rebuild()
            .map(|c| Chunk::flatten(c, &complete_data))
            .unwrap();

        let frag1_data = Editor::new(&raw_bundle, &complete_data)
            .with_fragment_info(Some(FragmentInfo {
                offset: 5,
                total_adu_length: 10,
            }))
            .map_err(|(_, e)| e)
            .unwrap()
            .update_block(1)
            .map_err(|(_, e)| e)
            .unwrap()
            .with_data(Cow::Borrowed(&b"World"[..]))
            .rebuild()
            .rebuild()
            .map(|c| Chunk::flatten(c, &complete_data))
            .unwrap();

        let bundle0 = bundle_from_bytes(&frag0_data);
        let bundle1 = bundle_from_bytes(&frag1_data);

        let name0 = store_bytes(&store, &frag0_data).await;
        let name1 = store_bytes(&store, &frag1_data).await;

        // `reassemble` passes fragment 0's metadata to `Editor::new`.
        let mut meta_bundle = Bundle::new(bundle0.clone(), BundleMetadata::originated());
        meta_bundle.metadata.storage_name = Some(name0.clone());
        store.insert_metadata(&meta_bundle).await;

        let r0 = bundle0.blocks.get(&1).unwrap().payload_range();
        let r1 = bundle1.blocks.get(&1).unwrap().payload_range();
        let payload0_range: Range<usize> = r0.start as usize..r0.end as usize;
        let payload1_range: Range<usize> = r1.start as usize..r1.end as usize;

        let fragments = FragmentSet {
            received_at: OffsetDateTime::now_utc(),
            origin: Origin::Originated,
            adus: [
                (0, (bundle0.primary.id.clone(), name0, payload0_range)),
                (5, (bundle1.primary.id.clone(), name1, payload1_range)),
            ]
            .into(),
        };

        let (_, reassembled_data) = store
            .reassemble(&fragments)
            .await
            .expect("the fragments tile the ADU");

        let Parsed {
            data: reassembled_data,
            bundle: reassembled_bundle,
            ..
        } = parse(reassembled_data).unwrap();

        assert!(
            reassembled_bundle.primary.id.fragment_info.is_none(),
            "the reassembled bundle is not a fragment"
        );

        let payload_block = reassembled_bundle.blocks.get(&1).unwrap();
        let r = payload_block.payload_range();
        let reassembled_payload = &reassembled_data[r.start as usize..r.end as usize];
        assert_eq!(reassembled_payload, payload);
    }
}
