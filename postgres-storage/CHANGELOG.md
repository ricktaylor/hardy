# Changelog

All notable changes to `hardy-postgres-storage` are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this crate adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- TLS connections to the database, through `sqlx`'s `tls-rustls-aws-lc-rs` feature with the bundled public CAs as roots. `sslmode` `require`, `verify-ca` and `verify-full` connect, and the default `prefer` uses TLS when the server offers it; previously TLS was never attempted. `SslMode` and the builder methods `ssl_mode()` and `ssl_root_cert()` set the TLS mode and an extra PEM file of trusted CAs, overriding the URL and `PGSSLMODE`/`PGSSLROOTCERT`. `build()` reads the root certificate file once, and fails with `Error::RootCertNotVerified`, `Error::RootCertRead` or `Error::RootCertPem` if it is set with a mode below `VerifyCa`, cannot be read, or holds no PEM certificate.
- `PostgresStorage` and `PostgresStorageBuilder` implement `Debug`. The builder shows whether a connection URL is set, never the URL, which carries the password.
- Migration `0002_reingest_and_statuses`, which `--upgrade-store` applies and follows with recovery. It removes every live record with its identity row and keeps the tombstones: a store written by v0.2.0 holds records in the old format, which cannot be rewritten in place, so recovery rebuilds each from the bundle data as a newly received bundle. Statuses start again, so bundles are routed again, and a service may receive a delivery it already had. A reception report is sent again for each bundle that asked for one, a bundle larger than the current `max_bundle_size` is deleted with a warning, and `bpa.restart.orphan` counts every rebuilt bundle; the upgrade cannot be undone, so back up the database first. The migration also adds the `forward_ack_pending`, `dispatch_pending`, `deliver_pending` and `delivery_ack_pending` statuses, with partial indexes for the `reset_peer_ack_pending` sweep, the per-service delivery queue and the dispatch queue; drops the `dispatching` index, which nothing polls; and adds the nullable `next_hop` column, in which a `forward_pending` status persists its resolved adjacency EID. The pending-poll for a forwarding queue matches on queue identity (`peer_id`/`queue_id`) and emits each row's own adjacency, and the peer-queue sweeps clear it.
- `Error::UpgradeRequired` for a store that needs a migration when upgrading is not enabled, and `Error::History` for a store whose applied migrations do not match this build's, such as one an unreleased build migrated; it is refused before anything changes, and the error says to wipe the metadata store or run the build that wrote it.
- The status-conditioned `swap_status`/`tombstone_if`, and the `reset_peer_ack_pending` and `reset_service_queue` sweeps, for the deferred CLA transfer outcome and the dispatch and delivery queues.

### Changed
- Records (de)serialize through `hardy-bpa`'s `StoredBundle`/`StoredBundleRef` — the on-disk format is unchanged, and the status is re-imposed from the typed columns by construction.
- `MetadataStorage::update_status` is gone (removed from the `hardy-bpa` trait): every persisted status transition after first dispatch is a conditional compare-and-swap.
- `MetadataStorage::replace` is gone (removed from the `hardy-bpa` trait): a record's non-status metadata is fixed at insert.
- `poll_expiry` streams keyset pages until the consumer closes the stream, per the revised `hardy-bpa` trait contract (the `limit` parameter is gone); the page budget no longer caps the scan.
- **BREAKING:** the persisted record format changed in `hardy-bpa` (the wire-bundle key rename `bundle` → `bpv7` and the new required `origin` provenance key). Records written by earlier versions no longer deserialize, and the first read of one, recovery's included, stops the BPA with an error naming it. Migration 0002 removes the records v0.2.0 wrote, so upgrade a populated store with `--upgrade-store`, whose recovery rebuilds them from the bundle data.
- **BREAKING:** the serde `Config` struct and the free `new()` function are replaced by `PostgresStorage::builder()`, with the pool defaults owned privately by the builder; config-file schemas belong to the server crates. Timeouts are `Duration`s, `poll_page_size` and `max_connections` are `NonZeroU32` (a zero-connection pool is unrepresentable), and a missing database URL is the dedicated `Error::NoDatabaseUrl`.

### Fixed
- A record whose stored bundle or status does not decode fails every read that meets it (`get`, the polls, and recovery's `confirm_exists` and sweep) with an error naming the record and what failed, and the BPA stops. Such a record means the database is damaged, and it is left as it is for the operator to repair. `get` and the polls used to treat it as absent or skip it with a warning. `confirm_exists` left it unconfirmed, so the re-ingest of the bundle's data lost to it as a duplicate, the data was deleted, and the sweep then deleted the record without counting or reporting it.
- The recovery sweep decodes each page inside its transaction and commits only once every record has decoded, so a failure leaves the page and its marks untouched, as does `confirm_exists` for its record's mark. The orphans of each page are reported in id order.
- A failure to mark the records for recovery is returned from `start_recovery`, and the BPA stops on it. It used to log an error and carry on, so the sweep found no marks and every orphan stayed in place.

## [0.2.0]

### Changed
- **BREAKING:** adopt the `hardy_bpa::stream::Sender` push-trait — the streaming `MetadataStorage` methods (`remove_unconfirmed`, `poll_expiry`, `poll_waiting`, `poll_service_waiting`) take `&dyn Sender<Bundle>` instead of a `flume::Sender`; requires `hardy-bpa` 0.2.
- Bumped `sqlx` 0.8 → 0.9 (internal; adapted to the new `Migrate::ensure_migrations_table`/`list_applied_migrations` API).
- Raised the minimum supported Rust version (MSRV) to 1.95.

Releases before this version predate this changelog; see the git history for details.
