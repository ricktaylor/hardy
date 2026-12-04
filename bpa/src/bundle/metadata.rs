use alloc::sync::Arc;
use core::{str::from_utf8, time::Duration};

use hardy_bpv7::{
    eid::{Eid, NodeId},
    hop_info::HopInfo,
    primary_block::PrimaryBlock,
};
use hardy_cbor::decode::{Head, Marker, parse, parse_exact};
#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::{
    cla::ClaAddress,
    filter::slots::{
        Blob, MetadataDelta, Slot, SlotValue,
        state::{PolicyEpoch, SlotMap},
    },
    routing::{RoutingKey, TableId},
};

/// The origin of a bundle in this BPA's custody; write-once.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub enum Origin {
    /// Received from a peer through a convergence-layer adapter.
    Ingress {
        /// The peer's node ID, from the CLA handshake.
        #[cfg_attr(
            feature = "serde",
            serde(default, skip_serializing_if = "Option::is_none")
        )]
        peer_node: Option<NodeId>,
        /// The peer's convergence-layer address.
        #[cfg_attr(
            feature = "serde",
            serde(default, skip_serializing_if = "Option::is_none")
        )]
        peer_addr: Option<ClaAddress>,
        /// The name of the CLA that received the bundle, which need not
        /// exist any more.
        cla: Arc<str>,
    },
    /// Sourced at this node: a service hand-in or a BPA-generated bundle.
    Originated,
    /// Recovered from bundle storage without a metadata record.
    Recovered,
}

// Private fields and no `&mut` accessor keep the arrival facts write-once.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
struct Provenance {
    received_at: OffsetDateTime,
    origin: Origin,
}

/// The decoded well-known extension-block fields, a cache of the bundle's
/// bytes as received: the per-attempt rewrites at the output doors never
/// touch it, and the expiry arithmetic reads the as-received Bundle Age.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct ExtensionFields {
    /// The Previous Node block.
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub previous_node: Option<Eid>,
    /// The Bundle Age block.
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub age: Option<Duration>,
    /// The Hop Count block.
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub hop_count: Option<HopInfo>,
}

// The Classifier chain's output; see bpa/docs/filter_subsystem_design.md.
// The skip predicates keep a record without classification byte-identical
// to the serde shape that predates it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
struct Classification {
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "SlotMap::is_empty")
    )]
    slots: SlotMap,
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "RoutingKey::is_unset")
    )]
    routing: RoutingKey,
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "PolicyEpoch::is_initial")
    )]
    epoch: PolicyEpoch,
}

/// A bundle's BPA-local processing metadata: the write-once arrival facts,
/// the [`extensions`](Self::extensions) cache, and the Classifier chain's
/// output. There is no `Default`: a defaulted provenance would fabricate an
/// arrival.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct BundleMetadata {
    #[cfg_attr(feature = "serde", serde(flatten))]
    provenance: Provenance,
    /// The decoded extension-block fields.
    #[cfg_attr(feature = "serde", serde(flatten))]
    pub extensions: ExtensionFields,
    #[cfg_attr(feature = "serde", serde(flatten))]
    classification: Classification,
    // The blocks ingress scheduled for removal (RFC 9172 Section 5.1.1
    // failure-drops, honoured `delete_block_on_failure` unknowns). The
    // bundle is stored as received, so the removals ride the record and are
    // applied per attempt at the output doors.
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Vec::is_empty")
    )]
    pub(crate) to_remove: Vec<u64>,
    pub(crate) storage_name: Option<Arc<str>>,
}

impl BundleMetadata {
    /// Creates a record from explicit arrival facts; live traffic uses
    /// [`ingress`](Self::ingress) or [`originated`](Self::originated).
    pub fn new(received_at: OffsetDateTime, origin: Origin) -> Self {
        Self {
            provenance: Provenance {
                received_at,
                origin,
            },
            extensions: ExtensionFields::default(),
            classification: Classification::default(),
            to_remove: Vec::new(),
            storage_name: None,
        }
    }

    /// Creates the record of a bundle arriving from a peer now.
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

    /// Creates the record of a bundle sourced at this node now.
    pub fn originated() -> Self {
        Self::new(OffsetDateTime::now_utc(), Origin::Originated)
    }

    /// Sets the decoded extension fields.
    #[must_use]
    pub fn with_extensions(mut self, extensions: ExtensionFields) -> Self {
        self.extensions = extensions;
        self
    }

    /// The instant the bundle entered this BPA's custody.
    pub fn received_at(&self) -> OffsetDateTime {
        self.provenance.received_at
    }

    /// The bundle's creation time: the primary block's timestamp, or for an
    /// unclocked source [`received_at`](Self::received_at) less the Bundle
    /// Age (RFC 9171 Section 4.2.2).
    pub fn creation_time(&self, primary: &PrimaryBlock) -> OffsetDateTime {
        super::creation_time(primary, self.extensions.age, self.received_at())
    }

    /// The instant the bundle's lifetime ends:
    /// [`creation_time`](Self::creation_time) plus the primary block's
    /// lifetime, saturating.
    pub fn expiry(&self, primary: &PrimaryBlock) -> OffsetDateTime {
        super::expiry(primary, self.extensions.age, self.received_at())
    }

    /// Returns `true` if [`expiry`](Self::expiry) has passed.
    pub fn has_expired(&self, primary: &PrimaryBlock) -> bool {
        self.expiry(primary) <= OffsetDateTime::now_utc()
    }

    /// The way the bundle entered this BPA's custody.
    pub fn origin(&self) -> &Origin {
        &self.provenance.origin
    }

    pub(crate) fn routing_key(&self) -> &RoutingKey {
        &self.classification.routing
    }

    /// The Classifier-derived routing key, which the RIB walks in place of
    /// the destination.
    pub fn route_key(&self) -> Option<&Eid> {
        self.classification.routing.key.as_ref()
    }

    /// The Classifier-derived routing table.
    pub fn route_table(&self) -> Option<&TableId> {
        self.classification.routing.table.as_ref()
    }

    /// Reads an annotation slot; `None` when it is unset, or when the stored
    /// bytes no longer decode as `T` after a declaration changed type.
    pub fn slot<T: SlotValue>(&self, slot: &Slot<T>) -> Option<T> {
        parse_exact(self.classification.slots.get(slot.name())?).ok()
    }

    /// Reads a text slot as a borrow of the stored bytes; `None` when it is
    /// unset or not exactly one untagged definite-length text string.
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

    /// Reads a blob slot as a borrow of the stored bytes; `None` when it is
    /// unset or not exactly one untagged definite-length byte string.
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

    /// Applies a Classifier's delta, the only write path into the
    /// classification: last writer wins per slot and per routing field, and
    /// a `None` routing field preserves the stored value.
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
    }

    /// Clears the classification for re-derivation under `epoch`.
    #[allow(
        dead_code,
        reason = "called by the restart re-admission path of filter_subsystem_design.md Phase 3, and until then only by the tests"
    )]
    pub(crate) fn clear_classification(&mut self, epoch: PolicyEpoch) {
        self.classification.slots.clear();
        self.classification.routing = RoutingKey::default();
        self.classification.epoch = epoch;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The stale-type tests need two slots sharing a name, which `slot!`
    // cannot declare.
    fn handle<T: SlotValue>(name: &'static str) -> Slot<T> {
        Slot::__declare(name)
    }

    #[cfg(feature = "serde")]
    #[test]
    fn populated_metadata_round_trips_through_serde() {
        let mut metadata = BundleMetadata::originated();
        let mut delta = MetadataDelta::default();
        delta.set(&handle::<u32>("vendor.mark"), &7);
        delta.route_table = Some(TableId::new(3));
        delta.route_key = Some("ipn:9.0".parse().unwrap());
        metadata.apply(delta);
        metadata.to_remove = vec![4, 5];

        let json = serde_json::to_string(&metadata).unwrap();
        let loaded: BundleMetadata = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded, metadata);

        // A row written before `WritableMetadata` was removed carries a
        // `flow_label` of null.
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
        let slot = handle::<u32>("vendor.x");
        let mut metadata = BundleMetadata::originated();

        let mut delta = MetadataDelta::default();
        delta.set(&slot, &42u32);
        metadata.apply(delta);

        assert_eq!(metadata.slot(&slot), Some(42));
    }

    #[test]
    fn owned_container_slot_values_round_trip() {
        let text = handle::<String>("vendor.text");
        let blob = handle::<Blob>("vendor.blob");
        let mut metadata = BundleMetadata::originated();

        let mut delta = MetadataDelta::default();
        delta.set(&text, &"parsed-at-ingress".to_string());
        delta.set(&blob, &Blob(Box::from(&[0xDEu8, 0xAD, 0xBE, 0xEF][..])));
        metadata.apply(delta);

        assert_eq!(metadata.slot(&text), Some("parsed-at-ingress".to_string()));
        assert_eq!(
            metadata.slot(&blob),
            Some(Blob(Box::from(&[0xDEu8, 0xAD, 0xBE, 0xEF][..])))
        );
        assert_eq!(metadata.slot_str(&text), Some("parsed-at-ingress"));
        assert_eq!(
            metadata.slot_bytes(&blob),
            Some(&[0xDEu8, 0xAD, 0xBE, 0xEF][..])
        );
    }

    #[test]
    fn borrowed_slot_views_read_stale_types_as_unset() {
        let writer = handle::<u32>("vendor.x");
        let text = handle::<String>("vendor.x");
        let blob = handle::<Blob>("vendor.x");
        let mut metadata = BundleMetadata::originated();

        let mut delta = MetadataDelta::default();
        delta.set(&writer, &42u32);
        metadata.apply(delta);

        assert_eq!(metadata.slot_str(&text), None);
        assert_eq!(metadata.slot_bytes(&blob), None);
    }

    #[test]
    fn later_write_wins_within_and_across_deltas() {
        let slot = handle::<u32>("vendor.x");
        let mut metadata = BundleMetadata::originated();

        let mut delta = MetadataDelta::default();
        delta.set(&slot, &1u32);
        delta.set(&slot, &2u32);
        metadata.apply(delta);
        assert_eq!(metadata.slot(&slot), Some(2));

        let mut delta = MetadataDelta::default();
        delta.set(&slot, &3u32);
        metadata.apply(delta);
        assert_eq!(metadata.slot(&slot), Some(3));
    }

    #[test]
    fn routing_delta_applies_per_field() {
        let key_a: Eid = "ipn:0.2.1".parse().unwrap();
        let key_b: Eid = "ipn:0.3.1".parse().unwrap();
        let mut metadata = BundleMetadata::originated();
        assert_eq!(metadata.route_key(), None);
        assert_eq!(metadata.route_table(), None);

        metadata.apply(MetadataDelta {
            route_key: Some(key_a.clone()),
            ..Default::default()
        });
        assert_eq!(metadata.route_key(), Some(&key_a));
        assert_eq!(metadata.route_table(), None);

        metadata.apply(MetadataDelta {
            route_table: Some(TableId::new(7)),
            ..Default::default()
        });
        assert_eq!(metadata.route_table(), Some(&TableId::new(7)));
        assert_eq!(metadata.route_key(), Some(&key_a));

        metadata.apply(MetadataDelta {
            route_key: Some(key_b.clone()),
            ..Default::default()
        });
        assert_eq!(metadata.route_key(), Some(&key_b));
        assert_eq!(metadata.route_table(), Some(&TableId::new(7)));
    }

    #[test]
    fn clear_classification_resets_the_routing_inputs() {
        let mut metadata = BundleMetadata::originated();

        metadata.apply(MetadataDelta {
            route_table: Some(TableId::new(1)),
            route_key: Some("ipn:0.2.1".parse().unwrap()),
            ..Default::default()
        });

        metadata.clear_classification(PolicyEpoch(2));

        assert_eq!(metadata.route_key(), None);
        assert_eq!(metadata.route_table(), None);
    }

    #[test]
    fn clear_classification_wipes_slots_and_stamps_the_epoch() {
        let slot = handle::<u32>("vendor.x");
        let mut metadata = BundleMetadata::originated();

        let mut delta = MetadataDelta::default();
        delta.set(&slot, &42u32);
        metadata.apply(delta);

        metadata.clear_classification(PolicyEpoch(3));

        assert_eq!(metadata.slot(&slot), None);
        assert_eq!(metadata.classification.epoch, PolicyEpoch(3));
    }

    #[test]
    fn stale_bytes_of_another_type_read_as_unset() {
        let writer = handle::<u32>("vendor.x");
        let reader = handle::<bool>("vendor.x");
        let mut metadata = BundleMetadata::originated();

        let mut delta = MetadataDelta::default();
        delta.set(&writer, &42u32);
        metadata.apply(delta);

        assert_eq!(metadata.slot(&reader), None);
    }
}
