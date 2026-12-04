//! Storage backend contract.
//!
//! Everything in this module is the surface that a storage backend
//! implements against. Backend authors should be able to read this file
//! end-to-end without needing the rest of the storage subsystem.
//!
//! Re-exported from `crate::storage`, so external crates may equally
//! `use hardy_bpa::storage::{MetadataStorage, BundleStorage}` or
//! `use hardy_bpa::storage::backend::*`.

use alloc::sync::Arc;
use core::error;

use hardy_async::async_trait;
use hardy_bpv7::{bundle::Id, eid::Eid};
use time::OffsetDateTime;

use crate::{
    Bytes,
    bundle::{Bundle, BundleMetadata, BundleStatus},
    stream::Sender,
};

/// The boxed error a storage backend returns.
pub type Error = Box<dyn error::Error + Send + Sync>;
/// The result of a storage operation.
pub type Result<T> = core::result::Result<T, Error>;

/// The stored record halves [`MetadataStorage::confirm_exists`] returns: the
/// bundle's metadata and its typed status.
pub type ConfirmResponse = (BundleMetadata, BundleStatus);

/// The contract a bundle metadata backend implements.
///
/// # Streaming Results
///
/// Polling methods (`poll_*`, `remove_unconfirmed`) deliver results to the caller via a
/// [`Sender<Bundle>`] sink rather than returning them as a collection, so the trait depends on
/// no particular channel. Implementors stop iterating when `stream.send` returns
/// `Err(SendError(_))`: the consumer has gone away.
///
/// # Unreadable Records
///
/// A stored record whose bundle or status the backend cannot decode means the store is
/// damaged. Every call that decodes one, recovery's included, returns an error naming the
/// record and what failed, and changes nothing. A backend never skips such a record, invents a
/// status for it, or tombstones it: the record stays as it is for the operator to repair.
///
/// A change to how a backend stores a status or a bundle must come with a schema migration, so
/// that a build too old to decode a record refuses the store when it opens it, and a build that
/// can no longer read an older store's records removes or rewrites them as it upgrades it.
#[async_trait]
pub trait MetadataStorage: Send + Sync {
    /// Returns `None` when no entry exists.
    async fn get(&self, bundle_id: &Id) -> Result<Option<Bundle>>;

    /// Returns `false` when an entry already exists.
    async fn insert(&self, bundle: &Bundle) -> Result<bool>;

    /// Swaps the status only if the current status equals `expected`, and
    /// returns whether it did.
    ///
    /// The compare-and-swap must be atomic with respect to concurrent status
    /// writes and `tombstone`: callers use it to arbitrate between an
    /// out-of-band event (a CLA transfer outcome), the peer-loss sweeps, and
    /// bundle expiry. A missing or tombstoned bundle swaps nothing and
    /// returns `false`.
    async fn swap_status(
        &self,
        bundle_id: &Id,
        expected: &BundleStatus,
        status: &BundleStatus,
    ) -> Result<bool>;

    /// Tombstones the bundle only if its current status equals `expected`,
    /// and returns whether it did.
    ///
    /// The conditional, terminal form of `swap_status`, with the same
    /// atomicity requirement: callers use it when the resolution of a race is
    /// the deletion itself, so the bundle never transits an intermediate
    /// status that another queue's poller could recover.
    async fn tombstone_if(&self, bundle_id: &Id, expected: &BundleStatus) -> Result<bool>;

    /// Deletes unconditionally and leaves a tombstone, which refuses
    /// re-insertion and further processing. A missing bundle is not an error.
    ///
    /// Delete wins every race, so this is for a deletion whose authority does
    /// not depend on the bundle's current state: expiry, an operator drop, or
    /// completing a bundle the caller has already claimed. An authority that
    /// derives from the bundle still being in an expected state uses
    /// [`tombstone_if`](Self::tombstone_if).
    async fn tombstone(&self, bundle_id: &Id) -> Result<()>;

    /// Begins the startup recovery protocol by marking all existing metadata
    /// entries as unconfirmed. The BPA then calls `confirm_exists()` for each
    /// bundle it finds in the bundle store, and finally calls
    /// `remove_unconfirmed()` to clean up any orphaned metadata.
    ///
    /// A persistent backend that cannot mark its entries returns the error;
    /// a non-persistent backend treats this as a no-op.
    async fn start_recovery(&self) -> Result<()>;

    /// Confirms that the metadata entry for a bundle found in the bundle
    /// store is still wanted, and returns the stored record halves recovery
    /// needs — metadata and status — so the BPA can resume processing.
    ///
    /// Called once per bundle after `start_recovery()` as the BPA walks the
    /// bundle store. The wire bundle is not returned: the caller has already
    /// re-parsed the bytes on disk, which stay authoritative for the wire
    /// half.
    ///
    /// For persistent backends (e.g. SQLite), this removes the bundle from the
    /// "unconfirmed" set populated by `start_recovery()`. Any entries still in
    /// that set when `remove_unconfirmed()` is called are metadata records
    /// whose corresponding bundle data was lost.
    ///
    /// A record the backend cannot read fails the call and keeps its mark
    /// (see [Unreadable Records](MetadataStorage#unreadable-records)).
    ///
    /// Non-persistent backends (e.g. in-memory) have nothing to recover, so
    /// this returns `Ok(None)`.
    async fn confirm_exists(&self, bundle_id: &Id) -> Result<Option<ConfirmResponse>>;

    /// Removes all metadata entries that were not confirmed via
    /// `confirm_exists()` since the last `start_recovery()` call, and pushes
    /// each removed record to `stream` so the BPA can count it and send its
    /// deletion report. Stops early if `stream.send` returns
    /// `Err(SendError(_))`.
    ///
    /// The final step of the startup recovery protocol.
    ///
    /// A record the backend cannot read fails the call, leaving that record,
    /// its mark, and every record not yet pushed to `stream` as they were
    /// (see [Unreadable Records](MetadataStorage#unreadable-records)).
    ///
    /// Non-persistent backends should treat this as a no-op.
    async fn remove_unconfirmed(&self, stream: &dyn Sender<Bundle>) -> Result<()>;

    /// Resets all bundles with status `BundleStatus::ForwardPending { peer, .. }`
    /// to `Waiting`, so the dispatcher re-evaluates their forwarding decision.
    /// Returns the number of bundles reset.
    async fn reset_peer_queue(&self, peer: u32) -> Result<u64>;

    /// Resets all bundles with status `BundleStatus::ForwardAckPending { peer }`
    /// to `Waiting`: the peer is gone, so the outcome of each accepted transfer
    /// can never arrive and is resolved as outcome-unknown. Returns the number
    /// of bundles reset.
    async fn reset_peer_ack_pending(&self, peer: u32) -> Result<u64>;

    /// Resets all bundles with status `BundleStatus::DeliverPending { service }`
    /// to `WaitingForService { service }`: the service has unregistered, so its
    /// queued deliveries re-park to await the next registration (the local
    /// analogue of [`reset_peer_queue`](Self::reset_peer_queue)). In-flight
    /// deliveries (`DeliveryAckPending`) are untouched — they resolve
    /// themselves. Returns the number of bundles reset.
    async fn reset_service_queue(&self, service: &Eid) -> Result<u64>;

    /// Pushes live bundles other than `BundleStatus::New`, ordered by expiry
    /// ascending, to `stream`, until the rows are exhausted or `stream.send`
    /// returns `Err(SendError(_))`: the consumer closes the stream once it
    /// has what it needs, so the backend never decides how many rows matter.
    async fn poll_expiry(&self, stream: &dyn Sender<Bundle>) -> Result<()>;

    /// Pushes all `BundleStatus::Waiting` bundles, snapshotted at the time of
    /// the call and ordered by received time, to `stream`. Stops early if
    /// `stream.send` returns `Err(SendError(_))`.
    async fn poll_waiting(&self, stream: &dyn Sender<Bundle>) -> Result<()>;

    /// Pushes all `BundleStatus::WaitingForService` bundles for the given
    /// `source`, ordered by received time, to `stream`. Stops early if
    /// `stream.send` returns `Err(SendError(_))`.
    async fn poll_service_waiting(&self, source: Eid, stream: &dyn Sender<Bundle>) -> Result<()>;

    /// Pushes all bundles matching the given `BundleStatus::AduFragment`
    /// `status`, preferably ordered by fragment offset, to `stream`. Stops
    /// early if `stream.send` returns `Err(SendError(_))`.
    async fn poll_adu_fragments(
        &self,
        stream: &dyn Sender<Bundle>,
        status: &BundleStatus,
    ) -> Result<()>;

    /// Pushes the next `limit` bundles in the given `status`, ordered by
    /// received time, to `stream`. Stops early if `stream.send` returns
    /// `Err(SendError(_))`.
    async fn poll_pending(
        &self,
        stream: &dyn Sender<Bundle>,
        status: &BundleStatus,
        limit: usize,
    ) -> Result<()>;
}

/// A recovered bundle entry: `(storage_name, creation_time)`.
pub type RecoveryResponse = (Arc<str>, OffsetDateTime);

/// The contract a bundle data backend implements.
///
/// # Streaming Results
///
/// `recover` delivers entries to the caller via a [`Sender<RecoveryResponse>`] sink rather
/// than returning a collection. See the [`MetadataStorage`] trait docs for the rationale.
#[async_trait]
pub trait BundleStorage: Send + Sync {
    /// Pushes every stored bundle to `stream`, stopping early once
    /// `stream.send` returns `Err(SendError(_))`.
    async fn recover(&self, stream: &dyn Sender<RecoveryResponse>) -> Result<()>;

    /// Returns `None` when nothing is stored under `storage_name`.
    ///
    /// Loading is non-destructive: repeated loads of the same name return
    /// the same data until [`delete`](BundleStorage::delete). Stored data is
    /// never rewritten in place. The BPA re-loads on every forwarding retry.
    async fn load(&self, storage_name: &str) -> Result<Option<Bytes>>;

    async fn save(&self, data: Bytes) -> Result<Arc<str>>;

    async fn delete(&self, storage_name: &str) -> Result<()>;
}
