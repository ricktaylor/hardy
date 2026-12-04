mod metadata;
mod status;

pub(crate) mod parse;

pub use self::metadata::{BundleMetadata, ExtensionFields, Origin};
pub use self::status::BundleStatus;

// Aliased: `time::Duration` is the arithmetic type of the results.
use core::time::Duration as CoreDuration;

use hardy_bpv7::{
    bundle::{Bundle as Bpv7Bundle, Id},
    eid::Eid,
    primary_block::PrimaryBlock,
};
#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};
use time::{Duration, OffsetDateTime};

/// A bundle together with its BPA-local processing metadata and status.
///
/// `Bundle` itself is never (de)serialized: persistence deals in
/// [`StoredBundle`] and [`StoredBundleRef`], which carry no status.
#[derive(Debug, Clone)]
pub struct Bundle {
    /// The parsed BPv7 bundle.
    pub bpv7: Bpv7Bundle,
    /// The BPA-local metadata.
    pub metadata: BundleMetadata,
    /// The processing status, which backends keep in typed columns of
    /// their own and re-impose through [`StoredBundle::into_bundle`].
    pub status: BundleStatus,
}

/// The persisted half of a [`Bundle`]: everything except the status.
///
/// [`into_bundle`](Self::into_bundle) is the only way back to a [`Bundle`],
/// so a backend cannot forget to re-impose the status: it is a missing
/// argument, not a defaulted `New`.
#[cfg(feature = "serde")]
#[derive(Deserialize)]
pub struct StoredBundle {
    bpv7: Bpv7Bundle,
    metadata: BundleMetadata,
}

#[cfg(feature = "serde")]
impl StoredBundle {
    /// Recomposes the bundle under the `status` the backend holds.
    pub fn into_bundle(self, status: BundleStatus) -> Bundle {
        Bundle {
            bpv7: self.bpv7,
            metadata: self.metadata,
            status,
        }
    }
}

/// The borrowing serializer of a [`Bundle`] into [`StoredBundle`]'s shape.
#[cfg(feature = "serde")]
#[derive(Serialize)]
pub struct StoredBundleRef<'a> {
    bpv7: &'a Bpv7Bundle,
    metadata: &'a BundleMetadata,
}

#[cfg(feature = "serde")]
impl<'a> From<&'a Bundle> for StoredBundleRef<'a> {
    fn from(bundle: &'a Bundle) -> Self {
        Self {
            bpv7: &bundle.bpv7,
            metadata: &bundle.metadata,
        }
    }
}

impl Bundle {
    /// Wraps a wire bundle with its metadata; the status starts
    /// [`New`](BundleStatus::New).
    pub fn new(bpv7: Bpv7Bundle, metadata: BundleMetadata) -> Self {
        Self {
            bpv7,
            metadata,
            status: BundleStatus::default(),
        }
    }

    /// The bundle's ID.
    pub fn id(&self) -> &Id {
        &self.bpv7.primary.id
    }

    /// The bundle's primary block.
    pub fn primary(&self) -> &PrimaryBlock {
        &self.bpv7.primary
    }

    /// The bundle's creation time: the primary block's timestamp, or for an
    /// unclocked source [`received_at`](BundleMetadata::received_at) less
    /// the Bundle Age (RFC 9171 Section 4.2.2).
    pub fn creation_time(&self) -> OffsetDateTime {
        creation_time(
            self.primary(),
            self.metadata.extensions.age,
            self.metadata.received_at(),
        )
    }

    /// The instant the bundle's lifetime ends:
    /// [`creation_time`](Self::creation_time) plus the primary block's
    /// lifetime, saturating.
    pub fn expiry(&self) -> OffsetDateTime {
        expiry(
            self.primary(),
            self.metadata.extensions.age,
            self.metadata.received_at(),
        )
    }

    /// Returns `true` if [`expiry`](Self::expiry) has passed.
    #[inline]
    pub fn has_expired(&self) -> bool {
        self.expiry() <= OffsetDateTime::now_utc()
    }

    /// The node that forwarded this bundle: the Previous Node block, or
    /// else the ingress peer's node ID (RFC 9171 Section 4.4.1).
    pub fn previous_node(&self) -> Option<Eid> {
        self.metadata
            .extensions
            .previous_node
            .clone()
            .or_else(|| match self.metadata.origin() {
                Origin::Ingress {
                    peer_node: Some(node),
                    ..
                } => Some(node.clone().into()),
                _ => None,
            })
    }
}

/// The creation-time rule shared by [`Bundle::creation_time`] and the
/// ingress gate. An out-of-range `age` saturates.
pub(crate) fn creation_time(
    primary: &PrimaryBlock,
    age: Option<CoreDuration>,
    received_at: OffsetDateTime,
) -> OffsetDateTime {
    primary.id.timestamp.as_datetime().unwrap_or_else(|| {
        received_at.saturating_sub(age.unwrap_or_default().try_into().unwrap_or(Duration::MAX))
    })
}

/// [`creation_time`] plus the primary block's lifetime, saturating.
pub(crate) fn expiry(
    primary: &PrimaryBlock,
    age: Option<CoreDuration>,
    received_at: OffsetDateTime,
) -> OffsetDateTime {
    creation_time(primary, age, received_at)
        .saturating_add(primary.lifetime.try_into().unwrap_or(Duration::MAX))
}

#[cfg(test)]
pub mod tests {
    use hardy_bpv7::creation_timestamp::CreationTimestamp;

    use super::*;

    pub fn test_bundle(source: &str, destination: &str) -> Bundle {
        test_bundle_with_id(
            Id {
                source: source.parse().unwrap(),
                timestamp: CreationTimestamp::now(),
                fragment_info: None,
            },
            destination,
        )
    }

    pub fn test_bundle_with_id(id: Id, destination: &str) -> Bundle {
        Bundle::new(
            Bpv7Bundle {
                primary: PrimaryBlock {
                    id,
                    flags: Default::default(),
                    crc_type: Default::default(),
                    destination: destination.parse().unwrap(),
                    report_to: Default::default(),
                    lifetime: CoreDuration::from_secs(3600),
                },
                blocks: Default::default(),
            },
            BundleMetadata::originated(),
        )
    }

    pub fn test_expired_bundle(source: &str, destination: &str) -> Bundle {
        let mut bundle = test_bundle(source, destination);
        bundle.bpv7.primary.lifetime = CoreDuration::ZERO;
        bundle.metadata = BundleMetadata::new(
            OffsetDateTime::now_utc() - Duration::seconds(10),
            Origin::Originated,
        );
        bundle
    }

    // RFC 9171 Section 4.2.2: an unclocked source's creation time is the
    // arrival time less the Bundle Age.
    #[test]
    fn an_unclocked_bundle_dates_from_received_at_less_its_age() {
        let received_at = OffsetDateTime::from_unix_timestamp(1_700_000_000).unwrap();
        let mut bundle = test_bundle("ipn:0.99.1", "ipn:0.1.99");
        bundle.bpv7.primary.id.timestamp = CreationTimestamp::default();
        bundle.bpv7.primary.lifetime = CoreDuration::from_secs(3600);
        bundle.metadata =
            BundleMetadata::new(received_at, Origin::Originated).with_extensions(ExtensionFields {
                age: Some(CoreDuration::from_secs(60)),
                ..Default::default()
            });

        let created = received_at - Duration::seconds(60);
        assert_eq!(bundle.creation_time(), created);
        assert_eq!(bundle.expiry(), created + Duration::seconds(3600));
    }

    #[test]
    fn a_clocked_bundle_expires_a_lifetime_after_its_timestamp() {
        let bundle = test_bundle("ipn:0.99.1", "ipn:0.1.99");
        let created = bundle.primary().id.timestamp.as_datetime().unwrap();

        assert_eq!(bundle.creation_time(), created);
        assert_eq!(bundle.expiry(), created + Duration::seconds(3600));
    }
}
