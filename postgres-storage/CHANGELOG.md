# Changelog

All notable changes to `hardy-postgres-storage` are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this crate adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- `forward_ack_pending` bundle status (migration 0002), the `reset_peer_ack_pending` sweep, and the status-conditioned `swap_status`/`tombstone_if`, for the deferred CLA transfer-outcome extension.
- The nullable `next_hop` column (migration `0007_forward_pending_next_hop`), tracking the `hardy-bpa` forwarding-queue change: a `forward_pending` status persists the resolved next-hop adjacency EID, the pending-poll for a forwarding queue matches on queue identity (`peer_id`/`queue_id`) and emits each row's own adjacency, and the peer-queue sweeps clear it. A `forward_pending` row written before the column existed has no recoverable queue assignment, so the migration re-parks it to `waiting` — letting it surface adjacency-less would have the restart consistency sweep destroy the bundle; the next dispatch pass re-routes it instead.
- `dispatch_pending`, `deliver_pending`, and `delivery_ack_pending` bundle statuses (migration 0004) with the `deliver_pending` per-service partial index (migration 0005), and the `reset_service_queue` sweep, for the BPA's dispatch/delivery queue rationalisation. Migration 0006 adds the `dispatch_pending` partial index the dispatch queue's storage poller pages by, and drops the read-dead `dispatching` index it succeeds.

### Changed
- Records (de)serialize through `hardy-bpa`'s `StoredBundle`/`StoredBundleRef` — the on-disk format is unchanged, and the status is re-imposed from the typed columns by construction.
- `MetadataStorage::update_status` is gone (removed from the `hardy-bpa` trait): every persisted status transition after first dispatch is a conditional compare-and-swap.
- `MetadataStorage::replace` is gone (removed from the `hardy-bpa` trait): a record's non-status metadata is fixed at insert.
- `poll_expiry` streams keyset pages until the consumer closes the stream, per the revised `hardy-bpa` trait contract (the `limit` parameter is gone); the page budget no longer caps the scan.
- **BREAKING:** the persisted record format changed in `hardy-bpa` (the wire-bundle key rename `bundle` → `bpv7` and the new required `origin` provenance key). Records written by earlier versions no longer deserialize, and the first read of one, recovery's included, stops the BPA with an error naming it. The schema-checksum validation cannot catch this — the blob inside the schema is unversioned. Wipe the metadata database when upgrading a node with a populated store — restart then re-ingests the bundle store cleanly.
- **BREAKING:** the serde `Config` struct and the free `new()` function are replaced by `PostgresStorage::builder()`, with the pool defaults owned privately by the builder; config-file schemas belong to the server crates. Timeouts are `Duration`s, `poll_page_size` and `max_connections` are `NonZeroU32` (a zero-connection pool is unrepresentable), and a missing database URL is the dedicated `Error::NoDatabaseUrl`.

### Fixed
- A record whose stored bundle or status does not decode fails every read that meets it (`get`, the polls, and recovery's `confirm_exists` and sweep) with an error naming the record and what failed, and the BPA stops. Such a record means the database is damaged, and it is left as it is for the operator to repair. `get` and the polls used to treat it as absent or skip it with a warning. `confirm_exists` left it unconfirmed, so the re-ingest of the bundle's data lost to it as a duplicate, the data was deleted, and the sweep then deleted the record without counting or reporting it.
- The recovery sweep decodes each page inside its transaction and commits only once every record has decoded, so a failure leaves the page and its marks untouched, as does `confirm_exists` for its record's mark. The orphans of each page are reported in id order.
- A failure to mark the records for recovery stops the BPA. It used to log an error and carry on, so the sweep found no marks and every orphan stayed in place.

## [0.2.0]

### Changed
- **BREAKING:** adopt the `hardy_bpa::stream::Sender` push-trait — the streaming `MetadataStorage` methods (`remove_unconfirmed`, `poll_expiry`, `poll_waiting`, `poll_service_waiting`) take `&dyn Sender<Bundle>` instead of a `flume::Sender`; requires `hardy-bpa` 0.2.
- Bumped `sqlx` 0.8 → 0.9 (internal; adapted to the new `Migrate::ensure_migrations_table`/`list_applied_migrations` API).
- Raised the minimum supported Rust version (MSRV) to 1.95.

Releases before this version predate this changelog; see the git history for details.
