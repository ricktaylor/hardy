use core::str::from_utf8;

use hardy_bpv7::{
    eid::{Eid, NodeId},
    parse::PerHopFields,
    primary_block::PrimaryBlock,
};
use hardy_cbor::decode::{Head, Marker, parse, parse_exact};
#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use super::{creation_time, expiry};
use crate::{
    Arc,
    cla::ClaAddress,
    filter::slots::{
        Blob, MetadataDelta, Slot, SlotValue,
        state::{PolicyEpoch, SlotMap},
    },
    routing::{RoutingKey, TableId},
};

/// How a bundle entered this BPA's custody.
///
/// Part of the bundle's provenance: persisted, write-once. A bundle is
/// transit traffic iff its origin is [`Ingress`](Origin::Ingress).
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub enum Origin {
    /// Received from a peer through a convergence-layer adapter.
    Ingress {
        /// Node ID of the peer that forwarded this bundle (from the CLA handshake).
        #[cfg_attr(
            feature = "serde",
            serde(default, skip_serializing_if = "Option::is_none")
        )]
        peer_node: Option<NodeId>,
        /// Convergence-layer address of the ingress peer.
        #[cfg_attr(
            feature = "serde",
            serde(default, skip_serializing_if = "Option::is_none")
        )]
        peer_addr: Option<ClaAddress>,
        /// Name of the CLA instance that received the bundle — a fact about
        /// arrival, valid even if that CLA instance no longer exists.
        cla: Arc<str>,
    },
    /// Sourced at this node: a service hand-in or a BPA-generated bundle.
    Originated,
    /// Recovered from bundle storage without a metadata record; the arrival
    /// facts are unrecoverable.
    Recovered,
}

// Arrival facts, written once at construction. Private fields and no `&mut`
// accessor anywhere keep the write-once property a compile-time fact.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
struct Provenance {
    received_at: OffsetDateTime,
    origin: Origin,
}

// Output of the classifier chain: persisted, cleared and re-derived at
// restart re-admission. The class field arrives with the policy tranche
// (see bpa/docs/filter_subsystem_design.md).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
struct Classification {
    // Annotation slots — embedder-private, gated by the declaring static. The
    // skip predicate keeps slot-free records byte-identical to the
    // pre-slots serde shape.
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "SlotMap::is_empty")
    )]
    slots: SlotMap,
    // The {table, key} the chain derived — persisted as the cache of the
    // chain's output and resolved by the dispatcher at every lookup, the
    // same struct rib.find consumes. The skip predicate keeps unkeyed
    // records byte-identical to the prior serde shape.
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "RoutingKey::is_unset")
    )]
    routing: RoutingKey,
    // Egress adds a Bundle Age block the bundle lacks.
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "core::ops::Not::not")
    )]
    add_bundle_age: bool,
    // A Classifier's decision whether this node reassembles the fragment,
    // `None` leaving it to the route. It is persisted because reassembly runs
    // on the processing pool, after the dispatch queue, from the record alone.
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    reassemble: Option<bool>,
    // Policy-epoch stamp for lazy restart re-admission — engine bookkeeping
    // with no accessor at all.
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "PolicyEpoch::is_initial")
    )]
    epoch: PolicyEpoch,
}

/// A bundle's BPA-local processing metadata.
///
/// Partitioned by write discipline: provenance (write-once arrival facts,
/// read via [`received_at`](Self::received_at) / [`origin`](Self::origin)),
/// the [`per_hop`](Self::per_hop) cache of the parser-decoded per-hop
/// blocks, the classification group (annotation slots and the routing inputs,
/// written only through the crate-private delta-apply path), and BPA
/// infrastructure references (crate-private). There is no `Default`: a
/// defaulted provenance would fabricate a `received_at` and an origin, so
/// records are built only through the constructors.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct BundleMetadata {
    // Write-once arrival facts.
    #[cfg_attr(feature = "serde", serde(flatten))]
    provenance: Provenance,
    /// The decoded per-hop blocks: a cache, not a source of truth, recorded
    /// whenever the bundle's bytes are parsed — at ingress, on local build,
    /// or on re-parse. It mirrors the *stored* bytes: the per-attempt
    /// rewrites at Egress and Deliver (the per-hop update, a Rewriter's
    /// edits) never touch it, and must not — the expiry arithmetic reads the
    /// as-received Bundle Age. Nothing re-validates it after it is recorded.
    #[cfg_attr(feature = "serde", serde(flatten))]
    pub per_hop: PerHopFields,
    // Classifier-chain output: annotation slots and the routing inputs.
    #[cfg_attr(feature = "serde", serde(flatten))]
    classification: Classification,
    // Opaque key used by the storage backend to locate the serialised bundle data.
    pub(crate) storage_name: Option<Arc<str>>,
}

impl BundleMetadata {
    /// Creates a record from explicit arrival facts.
    ///
    /// For record reconstruction (storage backends, test fixtures) and the
    /// BPA's own recovery paths. Live traffic uses [`ingress`](Self::ingress)
    /// or [`originated`](Self::originated), which stamp the current time.
    pub fn new(received_at: OffsetDateTime, origin: Origin) -> Self {
        Self {
            provenance: Provenance {
                received_at,
                origin,
            },
            per_hop: PerHopFields::default(),
            classification: Classification::default(),
            storage_name: None,
        }
    }

    /// Creates the record for a bundle arriving from a peer, stamping the
    /// current time.
    pub fn ingress(
        cla: Arc<str>,
        peer_node: Option<NodeId>,
        peer_addr: Option<ClaAddress>,
    ) -> Self {
        Self::new(
            OffsetDateTime::now_utc(),
            Origin::Ingress {
                peer_node,
                peer_addr,
                cla,
            },
        )
    }

    /// Creates the record for a bundle sourced at this node, stamping the
    /// current time.
    pub fn originated() -> Self {
        Self::new(OffsetDateTime::now_utc(), Origin::Originated)
    }

    /// Completes the record with the parse-decoded per-hop blocks, so
    /// construction stays a single expression.
    #[must_use]
    pub fn with_per_hop(mut self, per_hop: PerHopFields) -> Self {
        self.per_hop = per_hop;
        self
    }

    /// Wall-clock time when the bundle entered this BPA's custody.
    pub fn received_at(&self) -> OffsetDateTime {
        self.provenance.received_at
    }

    /// The bundle's creation time under the RFC 9171 rule: the primary
    /// block's timestamp when the source is clocked, else
    /// [`received_at`](Self::received_at) minus the Bundle Age extension
    /// field. Lives here because both fallback inputs are this record's —
    /// the primary block is the caller's argument.
    pub fn creation_time(&self, primary: &PrimaryBlock) -> OffsetDateTime {
        creation_time(primary, &self.per_hop.bundle_age, self.received_at())
    }

    /// When the bundle's lifetime ends:
    /// [`creation_time`](Self::creation_time) plus the primary block's
    /// lifetime, saturating.
    pub fn expiry(&self, primary: &PrimaryBlock) -> OffsetDateTime {
        expiry(primary, &self.per_hop.bundle_age, self.received_at())
    }

    /// Whether [`expiry`](Self::expiry) has already passed.
    pub fn has_expired(&self, primary: &PrimaryBlock) -> bool {
        self.expiry(primary) <= OffsetDateTime::now_utc()
    }

    /// How the bundle entered this BPA's custody.
    pub fn origin(&self) -> &Origin {
        &self.provenance.origin
    }

    /// The node this bundle came from, for routing and filters: the peer
    /// node ID the CLA announced, which identifies the node it received the
    /// bundle from; else the Previous Node block's node ID (RFC 9171
    /// §4.4.1), which that node wrote about itself; else the bundle's
    /// source, `primary`'s. Both raw facts stay readable, through
    /// [`origin`](Self::origin) and [`per_hop`](Self::per_hop).
    pub fn previous_node(&self, primary: &PrimaryBlock) -> Eid {
        match self.origin() {
            Origin::Ingress {
                peer_node: Some(node),
                ..
            } => node.clone().into(),
            _ => self
                .per_hop
                .previous_node
                .decoded()
                .cloned()
                .unwrap_or_else(|| primary.id.source.clone()),
        }
    }

    /// The `{table, key}` lookup inputs the Classifier chain derived — what
    /// the dispatcher hands to the RIB at every lookup.
    pub(crate) fn routing_key(&self) -> &RoutingKey {
        &self.classification.routing
    }

    /// The Classifier-derived routing key, if one is set. The RIB walks this
    /// EID in place of the destination.
    pub fn route_key(&self) -> Option<&Eid> {
        self.classification.routing.key.as_ref()
    }

    /// The Classifier-derived routing table, if one is set.
    pub fn route_table(&self) -> Option<&TableId> {
        self.classification.routing.table.as_ref()
    }

    /// Returns `true` if egress adds a Bundle Age block to this bundle when it
    /// carries none: ingress marks a bundle whose Bundle Age it discarded, and
    /// a Classifier sets or clears the mark (see
    /// [`MetadataDelta::add_bundle_age`]).
    pub fn add_bundle_age(&self) -> bool {
        self.classification.add_bundle_age
    }

    /// Returns a Classifier's decision whether this node reassembles the
    /// bundle, a fragment (see [`MetadataDelta::reassemble`]): `None` leaves it
    /// to the route, the destination reassembling and a relay forwarding.
    pub fn reassemble(&self) -> Option<bool> {
        self.classification.reassemble
    }

    /// Reads an annotation slot, decoding the stored value.
    ///
    /// Only code that can name the [`Slot`] reads it. Returns `None` when
    /// the slot is unset — or when the stored bytes no longer decode as `T`
    /// (a stale value from a declaration whose type changed across a restart
    /// reads as unset rather than erroring; the next classification pass
    /// re-derives it).
    pub fn slot<T: SlotValue>(&self, slot: &Slot<T>) -> Option<T> {
        parse_exact(self.classification.slots.get(slot.name())?).ok()
    }

    /// Reads a text slot as a borrowed view of the stored bytes — the
    /// zero-copy read.
    ///
    /// [`set`](MetadataDelta::set) encodes canonically, so a stored text
    /// value is a definite-length string whose payload sits contiguous in
    /// the record; the returned `&str` borrows it directly. `None` when the
    /// slot is unset or the stored bytes are not exactly one untagged
    /// definite-length text string.
    pub fn slot_str(&self, slot: &Slot<String>) -> Option<&str> {
        let data = self.classification.slots.get(slot.name())?;
        let (head, _, offset) = parse::<(Head, bool, usize)>(data).ok()?;
        if !head.tags.is_empty() {
            return None;
        }
        let Marker::Text(Some(len)) = head.marker else {
            return None;
        };
        let end = offset.checked_add(usize::try_from(len).ok()?)?;
        if end != data.len() {
            return None;
        }
        from_utf8(&data[offset..end]).ok()
    }

    /// Reads a blob slot as a borrowed view of the stored bytes — the
    /// zero-copy read; see [`slot_str`](Self::slot_str).
    pub fn slot_bytes(&self, slot: &Slot<Blob>) -> Option<&[u8]> {
        let data = self.classification.slots.get(slot.name())?;
        let (head, _, offset) = parse::<(Head, bool, usize)>(data).ok()?;
        if !head.tags.is_empty() {
            return None;
        }
        let Marker::Bytes(Some(len)) = head.marker else {
            return None;
        };
        let end = offset.checked_add(usize::try_from(len).ok()?)?;
        if end != data.len() {
            return None;
        }
        data.get(offset..end)
    }

    /// Applies a Classifier's delta — the only write path into the
    /// classification group.
    ///
    /// Per-slot and per-field last-writer-wins: a `Some` routing field
    /// writes, `None` expresses no opinion and preserves the stored value.
    /// Every slot write is stored as written: filters are trusted code, and
    /// a Classifier bounds what it writes.
    pub(crate) fn apply(&mut self, delta: MetadataDelta) {
        for write in delta.slots {
            self.classification.slots.insert(write.name, write.value);
        }
        if let Some(table) = delta.route_table {
            self.classification.routing.table = Some(table);
        }
        if let Some(key) = delta.route_key {
            self.classification.routing.key = Some(key);
        }
        if let Some(add) = delta.add_bundle_age {
            self.classification.add_bundle_age = add;
        }
        if let Some(reassemble) = delta.reassemble {
            self.classification.reassemble = Some(reassemble);
        }
    }

    /// Clears the classification group for re-derivation (restart
    /// re-admission or a policy-epoch bump), stamping the epoch the next
    /// classification pass runs under.
    #[allow(dead_code)] // wired by the restart re-admission path (Phase 3, filter_subsystem_design.md)
    pub(crate) fn clear_classification(&mut self, epoch: PolicyEpoch) {
        self.classification.slots.clear();
        self.classification.routing = RoutingKey::default();
        self.classification.add_bundle_age = false;
        self.classification.reassemble = None;
        self.classification.epoch = epoch;
    }
}

#[cfg(test)]
mod tests {
    use hardy_bpv7::{block::ExtensionBlock, eid::IpnNodeId};

    use super::*;
    use crate::{bundle::tests::test_bundle, filter::slots::Blob};

    // Slots built by name: the stale-type tests need two slots sharing a
    // name, which `slot!` cannot declare.
    fn handle<T: SlotValue>(name: &'static str) -> Slot<T> {
        Slot::__declare(name)
    }

    // Populated metadata survives the serde path both SQL backends persist
    // records through, and a row written before `WritableMetadata` was
    // removed — carrying `"flow_label":null` — still loads.
    #[cfg(feature = "serde")]
    #[test]
    fn populated_metadata_round_trips_through_serde() {
        let mut metadata = BundleMetadata::originated();
        let mut delta = MetadataDelta::default();
        delta.set(&handle::<u32>("vendor.mark"), &7);
        delta.route_table = Some(TableId::new(3));
        delta.route_key = Some("ipn:9.0".parse().unwrap());
        delta.add_bundle_age = Some(true);
        delta.reassemble = Some(false);
        metadata.apply(delta);

        let json = serde_json::to_string(&metadata).unwrap();
        let loaded: BundleMetadata = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded, metadata);

        let mut legacy: serde_json::Value = serde_json::from_str(&json).unwrap();
        legacy
            .as_object_mut()
            .unwrap()
            .insert("flow_label".into(), serde_json::Value::Null);
        let loaded: BundleMetadata = serde_json::from_value(legacy).unwrap();
        assert_eq!(loaded, metadata);
    }

    #[test]
    fn slot_round_trips_through_delta_apply() {
        let h = handle::<u32>("vendor.x");
        let mut md = BundleMetadata::originated();

        let mut delta = MetadataDelta::default();
        delta.set(&h, &42u32);
        md.apply(delta);

        assert_eq!(md.slot(&h), Some(42));
    }

    #[test]
    fn owned_container_slot_values_round_trip() {
        // The vendor-facing cases: a String rides the codec's owned
        // decode directly through the blanket SlotValue, and an opaque
        // byte blob rides the slots-provided Blob newtype (bare byte
        // containers deliberately are not SlotValues — see Blob's docs).
        let h_text = handle::<String>("vendor.text");
        let h_blob = handle::<Blob>("vendor.blob");
        let mut md = BundleMetadata::originated();

        let mut delta = MetadataDelta::default();
        delta.set(&h_text, &"parsed-at-ingress".to_string());
        delta.set(&h_blob, &Blob(Box::from(&[0xDEu8, 0xAD, 0xBE, 0xEF][..])));
        md.apply(delta);

        assert_eq!(md.slot(&h_text), Some("parsed-at-ingress".to_string()));
        assert_eq!(
            md.slot(&h_blob),
            Some(Blob(Box::from(&[0xDEu8, 0xAD, 0xBE, 0xEF][..])))
        );

        // The zero-copy reads: borrowed views straight into the record.
        assert_eq!(md.slot_str(&h_text), Some("parsed-at-ingress"));
        assert_eq!(
            md.slot_bytes(&h_blob),
            Some(&[0xDEu8, 0xAD, 0xBE, 0xEF][..])
        );
    }

    #[test]
    fn borrowed_slot_views_read_stale_types_as_unset() {
        // A u32 written under the name: neither borrowed view matches.
        let h_writer = handle::<u32>("vendor.x");
        let h_text = handle::<String>("vendor.x");
        let h_blob = handle::<Blob>("vendor.x");
        let mut md = BundleMetadata::originated();

        let mut delta = MetadataDelta::default();
        delta.set(&h_writer, &42u32);
        md.apply(delta);

        assert_eq!(md.slot_str(&h_text), None);
        assert_eq!(md.slot_bytes(&h_blob), None);
    }

    #[test]
    fn later_write_wins_within_and_across_deltas() {
        let h = handle::<u32>("vendor.x");
        let mut md = BundleMetadata::originated();

        // Within one delta: the second set wins.
        let mut delta = MetadataDelta::default();
        delta.set(&h, &1u32);
        delta.set(&h, &2u32);
        md.apply(delta);
        assert_eq!(md.slot(&h), Some(2));

        // Across sequential deltas (the chain rule): the later delta wins.
        let mut delta = MetadataDelta::default();
        delta.set(&h, &3u32);
        md.apply(delta);
        assert_eq!(md.slot(&h), Some(3));
    }

    #[test]
    fn routing_delta_applies_per_field() {
        let key_a: Eid = "ipn:0.2.1".parse().unwrap();
        let key_b: Eid = "ipn:0.3.1".parse().unwrap();
        let mut md = BundleMetadata::originated();
        assert!(md.route_key().is_none());
        assert!(md.route_table().is_none());

        // Key alone: the table half is untouched.
        md.apply(MetadataDelta {
            route_key: Some(key_a.clone()),
            ..Default::default()
        });
        assert_eq!(md.route_key(), Some(&key_a));
        assert_eq!(md.route_table(), None);

        // Table alone: None on the key is no opinion — the stored key survives.
        md.apply(MetadataDelta {
            route_table: Some(TableId::new(7)),
            ..Default::default()
        });
        assert_eq!(md.route_table(), Some(&TableId::new(7)));
        assert_eq!(md.route_key(), Some(&key_a));

        // Last writer wins, per field.
        md.apply(MetadataDelta {
            route_key: Some(key_b.clone()),
            ..Default::default()
        });
        assert_eq!(md.route_key(), Some(&key_b));
        assert_eq!(md.route_table(), Some(&TableId::new(7)));
    }

    #[test]
    fn clear_classification_resets_the_routing_inputs() {
        let mut md = BundleMetadata::originated();

        md.apply(MetadataDelta {
            route_table: Some(TableId::new(1)),
            route_key: Some("ipn:0.2.1".parse().unwrap()),
            add_bundle_age: Some(true),
            reassemble: Some(true),
            ..Default::default()
        });

        md.clear_classification(PolicyEpoch(2));

        assert!(md.route_key().is_none());
        assert!(md.route_table().is_none());
        assert!(!md.add_bundle_age());
        assert!(md.reassemble().is_none());
    }

    #[test]
    fn clear_classification_wipes_slots_and_stamps_the_epoch() {
        let h = handle::<u32>("vendor.x");
        let mut md = BundleMetadata::originated();

        let mut delta = MetadataDelta::default();
        delta.set(&h, &42u32);
        md.apply(delta);

        md.clear_classification(PolicyEpoch(3));

        assert_eq!(md.slot(&h), None);
        assert_eq!(md.classification.epoch, PolicyEpoch(3));
    }

    #[test]
    fn stale_bytes_of_another_type_read_as_unset() {
        let h_writer = handle::<u32>("vendor.x");
        let h_reader = handle::<bool>("vendor.x");
        let mut md = BundleMetadata::originated();

        // A registration that changed type across a restart: the stored
        // bytes decode as the old type, not the new one.
        let mut delta = MetadataDelta::default();
        delta.set(&h_writer, &42u32);
        md.apply(delta);

        assert_eq!(md.slot(&h_reader), None);
    }

    // `previous_node` prefers the CLA's peer to the Previous Node block's
    // node ID, which stands only where the CLA announced none, and that to
    // the bundle's source, and leaves both raw facts readable.
    #[test]
    fn previous_node_prefers_the_cla_peer() {
        let peer = NodeId::Ipn(IpnNodeId {
            allocator_id: 0,
            node_number: 3,
        });
        let block: Eid = "ipn:0.4.0".parse().unwrap();

        let bundle = test_bundle("ipn:0.99.1", "ipn:0.5.1");
        let primary = bundle.primary();

        let mut md = BundleMetadata::ingress("test".into(), Some(peer.clone()), None);
        md.per_hop.previous_node = ExtensionBlock::Decoded(block.clone());
        assert_eq!(md.previous_node(primary), peer.clone().into());
        assert!(matches!(
            md.origin(),
            Origin::Ingress { peer_node: Some(p), .. } if *p == peer
        ));
        assert_eq!(
            md.per_hop.previous_node,
            ExtensionBlock::Decoded(block.clone())
        );

        let mut md = BundleMetadata::ingress("test".into(), None, None);
        md.per_hop.previous_node = ExtensionBlock::Decoded(block.clone());
        assert_eq!(md.previous_node(primary), block);

        assert_eq!(
            BundleMetadata::originated().previous_node(primary),
            primary.id.source
        );
    }
}
