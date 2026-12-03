# Test Plan: SQLite Metadata Storage

| Document Info | Details |
| :--- | :--- |
| **Functional Area** | Persistence Layer (SQLite Backend) |
| **Module** | `sqlite-storage` |
| **Implements** | `hardy_bpa::storage::MetadataStorage` |
| **Requirements Ref** | [REQ-7](../../docs/requirements.md#req-7-support-for-local-filesystem-for-bundle-and-metadata-storage), [LLR 7.2.x](../../docs/requirements.md#sqlite-storage-72) |
| **Parent Plan** | [`PLAN-STORE-01`](../../tests/storage/docs/test_plan.md) |
| **Test Suite ID** | PLAN-SQLITE-01 |
| **Version** | 1.6 |

## 1. Introduction

This document defines the backend-specific tests for the `sqlite-storage` crate. This crate provides a persistent implementation of the `MetadataStorage` trait using SQLite.

Trait-level contract testing (CRUD, polling, ordering, state transitions, recovery) is covered by the generic storage harness — see [`PLAN-STORE-01`](../../tests/storage/docs/test_plan.md) §4–§5 for test scenarios and §6 for the coverage boundary. This plan covers only what falls outside that boundary.

## 2. Requirements Mapping

| LLR ID | Description | Verified By |
| :--- | :--- | :--- |
| **7.2.1** | Store/retrieve metadata | [`PLAN-STORE-01`](../../tests/storage/docs/test_plan.md) Suite A (META-01..05) |
| **7.2.2** | Configurable filesystem location for SQLite database | SQL-01 |

## 3. Generic Harness Coverage

This backend is registered in the storage harness with `storage_meta_tests!(sqlite, ...)` and `storage_recovery_tests!`, which runs the recovery tests META-05, META-12 and META-13. The following suites run against SQLite:

- Suite A: Basic CRUD Operations (META-01..04, META-15)
- Suite B: Polling & Ordering (META-06..10, META-14)
- Suite C: State Transitions & Bulk Ops (META-05, META-11..13, META-16)

Persistence across restart (META-05) is explicitly tested — the harness inserts data, triggers recovery, and verifies the entry survives. This is not duplicated here.

## 4. Backend-Specific Test Cases

*Objective: Verify SQLite-specific behaviour not observable through the `MetadataStorage` trait interface.*

| Test ID | Scenario | Source | Procedure | Expected Result |
| :--- | :--- | :--- | :--- | :--- |
| **SQL-01** | **Configuration** | `config.rs` | 1. Create storage with custom `db_dir`.<br>2. Verify database file created at path. | File exists at configured location. |
| **SQL-02** | **Migration logic** | `migrate.rs` | 1. Create storage (empty DB).<br>2. Verify schema tables exist.<br>3. Reopen (simulate upgrade). | Schema created on first run; no-op on reopen. |
| **SQL-03** | **Migration errors** | `migrate.rs` | 1. Create storage.<br>2. Manually alter `schema_versions` table.<br>3. Reopen. | Error returned (missing/extra/altered migration detected). |
| **SQL-04** | **Concurrency (SQLITE_BUSY)** | `storage.rs` | 1. Spawn N concurrent async writers.<br>2. All insert different bundles. | No `SQLITE_BUSY` errors; all inserts succeed. |
| **SQL-05** | **Record whose bundle does not decode** | `storage.rs` | 1. Insert a record and overwrite its stored bundle with bytes that do not decode.<br>2. Call `get()`. | The call fails with an error naming the record and the decode error. The record stays live. |
| **SQL-06** | **Waiting queue invalidation** | `storage.rs` | 1. Insert bundle (Status=`Waiting`).<br>2. Claim it to `Dispatching` via `swap_status()`.<br>3. Call `poll_waiting()`. | Bundle not returned (cache correctly invalidated). |
| **SQL-07** | **Batched write isolation** | `writer.rs` | 1. Hold the writer thread inside one write.<br>2. Queue three writes, the middle one failing after its first statement.<br>3. Release the writer. | The failing write reports its own error and leaves no trace; the other two commit. |
| **SQL-08** | **Batch commit failure** | `writer.rs` | 1. Hold the writer thread.<br>2. Queue a valid insert and a write that violates a deferred foreign key.<br>3. Release the writer. | Both writes report the batch's transaction failure; neither takes effect. |
| **SQL-09** | **Abandoned write** | `writer.rs` | 1. Hold the writer thread.<br>2. Queue a write, then drop its caller.<br>3. Release the writer. | The write is never run. |
| **SQL-10** | **Query-only readers** | `reader_pool.rs` | 1. Route an `INSERT` through the reader pool. | Fails with `SQLITE_READONLY`. |
| **SQL-11** | **Background checkpoint** | `checkpoint.rs` | 1. Write past the cycle threshold.<br>2. Let the writer request a cycle.<br>3. Wait for the checkpoint thread. | The whole WAL is copied into the database file with no checkpoint on the writer. |
| **SQL-12** | **No automatic checkpoint** | `checkpoint.rs` | 1. Write 1200 pages with the cycle threshold out of reach. | Nothing is copied: SQLite's own checkpoint at 1000 pages is off. |
| **SQL-13** | **WAL restart** | `checkpoint.rs` | 1. Hold a reader's snapshot so the background cycle stops short.<br>2. Release it and pass the restart bound.<br>3. Write again. | The writer copies the remainder, and the next write restarts the WAL from its beginning. |
| **SQL-14** | **No writer checkpoint below the restart bound** | `checkpoint.rs` | 1. As SQL-13, with the restart bound out of reach. | The writer copies nothing; the remainder waits for the next cycle. |
| **SQL-15** | **WAL size limit** | `checkpoint.rs` | 1. Write past the limit and let the writer request a cycle.<br>2. Call the writer's checkpoint step again.<br>3. Repeat with the limit out of reach.<br>4. Report WAL sizes either side of the limit. | At the limit the writer blocks on the cycle once and returns with the whole WAL copied; below it the writer never blocks. Reaching the limit is noted once and cleared once the WAL is back under it. |
| **SQL-16** | **Database file sync** | `wal.rs` | 1. Sync the database file through SQLite's own file handle. | Succeeds. |
| **SQL-17** | **Tombstones leave the indexes** | `storage.rs` | 1. Insert two bundles.<br>2. Tombstone one.<br>3. Count each secondary index's entries, and re-insert the tombstoned bundle. | Each index drops from two entries to one; the row stays and refuses the replay. |
| **SQL-18** | **Expiry poll plan** | `storage.rs` | 1. `EXPLAIN QUERY PLAN` the expiry poll's SQL. | A search of `idx_bundles_expiry`, with no table scan and no sort. |
| **SQL-19** | **Secondary index set** | `storage.rs` | 1. List the indexes on `bundles`. | Exactly the two live-row indexes, both partial. |
| **SQL-20** | **Batch loses its transaction** | `writer.rs` | 1. Cap the database's size.<br>2. Queue a small write, a write that fills the database, and another small write.<br>3. Release the writer. | All three report the batch's failure with `SQLITE_FULL`; no row is written; the writer's next write succeeds. |
| **SQL-21** | **Upgrade of an existing store** | `migrate.rs` | 1. Migrate a store with all but the newest migration (and, separately, with only the first).<br>2. Reopen with `upgrade`.<br>3. Reopen a store one behind without `upgrade`. | Every pending migration runs and is recorded, and the newest one's schema change is present; without `upgrade` the store is refused with `UpdateRequired` and left unchanged. |
| **SQL-22** | **Abort on a store thread's panic** | `thread.rs`, `writer.rs`, `reader_pool.rs` | In a child process:<br>1. Panic on a worker thread.<br>2. Panic inside a write.<br>3. Panic inside a read. | Each child is killed by `SIGABRT`. A worker whose work returns is joined without aborting. |
| **SQL-23** | **Failed checkpoint** | `checkpoint.rs`, `wal.rs` | 1. Give a step the `SQLITE_BUSY` error.<br>2. On the writer, give a step `SQLITE_BUSY`, an I/O error, and a failed sync.<br>3. Run a cycle on a connection that opened the database read-only.<br>4. In a child process, have the checkpoint thread run that cycle. | The busy step is deferred. The writer defers a step that may clear and panics on a failed sync. The failing cycle is retried until the policy gives up, then returns its I/O error. The child aborts. |
| **SQL-24** | **Retry of a failure that may clear** | `retry.rs`, `writer.rs` | 1. Run steps that fail with a full disk until it clears, keep failing with a full disk, and fail with corruption.<br>2. Classify a full disk, a shortage of memory, a file that cannot be opened, I/O errors, a failed sync, a lock held by another connection, a protocol failure, a read-only database, corruption and a constraint violation.<br>3. Queue three writes, one failing once with an I/O error. | A recoverable failure is retried until it clears or the budget is spent; an unrecoverable one runs once. Only a full disk, a shortage of memory, a file that cannot be opened and non-sync I/O errors are recoverable. The batch runs again and every write takes effect once, each caller getting its own result. |
| **SQL-25** | **Unconfirmed sweep past a dead page** | `storage.rs` | 1. Insert a full page of records, then one more.<br>2. Start recovery.<br>3. Tombstone every record in the first page.<br>4. Remove unconfirmed records. | The sweep ends, and the last record is reported once, with its stored status, and removed. |
| **SQL-26** | **Waiting poll past a dead page** | `storage.rs` | 1. Insert two pages of waiting records, then one more, received in that order.<br>2. Poll waiting with a consumer that takes nothing: the poll claims the first page, leaving the second page and the last record queued.<br>3. Tombstone both pages.<br>4. Poll waiting. | The poll ends, and the last record is returned. |
| **SQL-27** | **Orphan with an unreadable status** | `storage.rs` | 1. Insert two records; give one a status code this build does not know.<br>2. Start recovery and remove unconfirmed records. | The sweep fails with an error naming the record and its status code. Nothing is reported, both records stay live, and both marks remain. |
| **SQL-28** | **Sweep over several pages** | `storage.rs` | 1. Insert one page of records and three more.<br>2. Start recovery and remove unconfirmed records. | The sweep ends, and every record is reported, in the order stored, and removed. |
| **SQL-29** | **Confirming a record with an unreadable status** | `storage.rs` | 1. Insert a record and give it a status code this build does not know.<br>2. Start recovery and confirm the record. | Confirmation fails with an error naming the record and its status code. The stored status is unchanged and the mark remains. |
| **SQL-30** | **Record with no status code** | `storage.rs` | 1. Insert a record and set its status code to NULL.<br>2. Call `get()`. | The call fails with an error naming the record. |
| **SQL-31** | **Poll over an unreadable status** | `storage.rs` | 1. Insert two records, neither `New`, and give the second a status code this build does not know.<br>2. Poll for expiry. | The poll sends the first record, then fails with an error naming the second and its status code. Both records stay live. |
| **SQL-32** | **Waiting poll over a bundle that does not decode** | `storage.rs` | 1. Insert a waiting record and overwrite its stored bundle with bytes that do not decode.<br>2. Poll waiting. | The poll fails with an error naming the record and the decode error, having sent nothing. The record stays live. |
| **SQL-33** | **Service poll over a bundle that does not decode** | `storage.rs` | As SQL-32, with a record waiting for a service, polled for that service. | As SQL-32. |
| **SQL-34** | **Fragment poll over a bundle that does not decode** | `storage.rs` | As SQL-32, with an ADU fragment, polled for its ADU. | As SQL-32. |
| **SQL-35** | **Pending poll over a bundle that does not decode** | `storage.rs` | As SQL-32, with a record pending dispatch, polled for its queue. | As SQL-32. |
| **SQL-36** | **Forwarding adjacency that is not UTF-8** | `storage.rs` | 1. Insert a record pending forwarding and overwrite its adjacency with text that is not UTF-8.<br>2. Poll its queue. | The poll fails with an error naming the record and its adjacency column, having sent nothing. The record stays live. |
| **SQL-37** | **Orphan whose bundle does not decode** | `storage.rs` | As SQL-27, overwriting the stored bundle instead of the status. | The sweep fails with an error naming the record and the decode error. Nothing is reported, both records stay live, and both marks remain. |
| **SQL-38** | **Confirming a record whose bundle does not decode** | `storage.rs` | As SQL-29, overwriting the stored bundle instead of the status. | Confirmation fails with an error naming the record and the decode error. The record stays live, and the mark remains. |
| **SQL-39** | **Status or bundle that does not decode** | `storage.rs` | Decode, as record 7: a status with no code, an unknown code, a missing parameter, a parameter out of range, a missing EID, an EID that is not UTF-8, an EID that does not parse, and a stored bundle that is not JSON. | Each fails with an error naming record 7 and that cause, and its `Debug` reads as its `Display`. |
| **SQL-40** | **Queued record no longer waiting** | `storage.rs` | 1. Insert a record pending dispatch.<br>2. Add a waiting-queue entry for it, as a poll whose consumer went away leaves behind.<br>3. Poll waiting. | The record is not returned, and its queue entry is gone. |
| **SQL-41** | **Migrated schema** | `migrate.rs` | 1. Migrate a new store.<br>2. Migrate another with migration 01 only. | The first has the second's tables and exactly two indexes on `bundles`, the live-row expiry and status indexes, pinned by their SQL. |
| **SQL-42** | **Upgrade of a v0.2.0 store** | `migrate.rs` | 1. Migrate a store with migration 01 only, as v0.2.0 did.<br>2. Add a live record in the v0.2.0 format, with a mark and a waiting-queue entry, and a tombstone.<br>3. Migrate it with `upgrade`, with foreign keys on, as the store opens them. | Only the tombstone remains, no mark or queue entry is left, and the schema equals a new store's. |
| **SQL-43** | **Store with a foreign history** | `migrate.rs` | 1. Record migrations 02 to 04 of an unreleased build in a store migrated with 01.<br>2. Migrate it with `upgrade`. | Refused with `MissingHistoric`, whose message says to wipe the store or run the build that wrote it. The history and the schema are unchanged. |
| **SQL-44** | **Expiry poll over a bundle that does not decode** | `storage.rs` | As SQL-32, polled for expiry. | As SQL-32. |
| **SQL-45** | **Expiry poll over a record with no status code** | `storage.rs` | 1. Insert a waiting record and set its status code to NULL.<br>2. Poll for expiry. | The poll fails with an error naming the record, having sent nothing: its status filter is `IS NOT`, which a NULL satisfies, so the record is not passed over. |
| **SQL-46** | **A failure to mark the records** | `storage.rs` | 1. Insert a record.<br>2. Drop the `unconfirmed_bundles` table.<br>3. Start recovery. | `start_recovery` returns SQLite's error, naming the missing table. |
| **SQL-47** | **Opening a store behind this build** | `storage.rs` | 1. Open a new store.<br>2. Remove its newest migration record.<br>3. Open it again without upgrading. | `SqliteStorage::new` returns `Error::Migration(MigrationError::UpdateRequired)`, whose text names `--upgrade-store`. |
| **SQL-48** | **Arrival time stored in UTC** | `storage.rs` | 1. Insert two waiting records, the earlier with an arrival time whose offset puts its local clock reading after the later one's.<br>2. Poll waiting. | The records come back in arrival order. |
| **SQL-49** | **Sweep claims a page per write** | `storage.rs` | 1. Insert one page of records and one more.<br>2. Start recovery and remove unconfirmed records with a consumer that has gone.<br>3. Remove unconfirmed records again. | The first sweep claims and tombstones exactly one page and stops; the record behind it is still live and marked. The second sweep reports and removes only that record. |

## 5. Execution

```sh
# Backend-specific tests (when implemented)
cargo test -p hardy-sqlite-storage

# Generic harness (covers trait contract)
cargo test -p storage-tests
```

`tests/throughput.rs` is a benchmark, not a test case: it is `#[ignore]`d, asserts only that each call succeeds, and is run by hand in release, as its module documentation describes. Its results are in the [design document](design.md#performance).
