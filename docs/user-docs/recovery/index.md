# Recovery

Hardy is designed to recover gracefully from crashes, power failures, and unexpected restarts. This page explains what happens when the server restarts, how each storage backend handles failures, and what operator actions may be needed.

## Restart and Recovery

Hardy separates **metadata storage** (bundle state, timestamps, status) from **bundle data storage** (the raw bytes). These two stores can become inconsistent if the process crashes between writing to one and the other.

When started with `--recover-store`, or with `--upgrade-store`, which implies it, Hardy runs a three-phase recovery protocol to bring them back into sync:

1. **Mark** -- all metadata entries are marked as _unconfirmed_.
2. **Confirm** -- the bundle data store is walked. For each bundle found, the corresponding metadata entry is confirmed.
3. **Cleanup** -- any metadata entry still unconfirmed is deleted, because its bundle data is missing.

Recovery also restarts the bundles that were in progress when the server stopped. A bundle that was queued for routing, or being routed, is routed again. A bundle that was queued for a peer or a service, or part-way through a transfer or a delivery, goes back to waiting for a route or for its service. When recovery completes, every metadata entry has matching bundle data, and only then does the server start its CLAs and services. It logs `Starting store consistency check...` as it begins and `Store consistency check completed` when it ends.

This protocol is idempotent. If the server crashes during recovery itself, the next start with `--recover-store` runs the protocol again from the beginning.

### When to Use `--recover-store`

Start the server with `--recover-store` after any stop that was not an orderly shutdown (SIGTERM or Ctrl+C): a crash, a kill, or a power loss. Use it too after restoring a store from a backup or editing one by hand.

Without it, the server does not reconcile its stores, and these states remain after a crash:

- **Bundle data saved without its metadata** stays in the bundle store. It is never forwarded, and nothing deletes it.
- **Metadata whose data is gone** stays until the server next tries to forward or deliver the bundle, when it drops the bundle and reports it deleted, or until the bundle expires.
- **Bundles in progress** keep the state they were in. A bundle still queued for routing is routed when the server starts. One that was being routed waits until it expires. Peer IDs are assigned again each time the server starts, so a bundle queued for a peer can be sent to a different one, or wait until it expires. A bundle part-way through a transfer or a delivery may never be retried, and does not expire.

A supervisor that restarts the server after a crash (a systemd unit, a Docker Compose `restart:` policy) starts it the same way every time, so a supervised server recovers from a crash only if `--recover-store` is in its command line. In Docker Compose, add `-r` to the service's `command:`, unless it already passes `-u`, which implies it.

Recovery reads every stored bundle, so it lengthens the start in proportion to the size of the store. With the local disk backend it also depends on the system clock being right: see the recovery walk below.

## Bundle Data Backends

### Local Disk

The local disk backend stores each bundle as a file on the filesystem.

**Save operation:**

With `fsync` enabled (the default), saving a bundle is a five-step process designed so that a crash at any point leaves the system in a recoverable state:

1. Claim the bundle's final name by creating a 0-byte placeholder under a random name. The create fails if a file already has that name, and the save tries the next name.
2. Write the bundle data to a `.tmp` file beside the placeholder.
3. Sync the file data to disk (`fsync`).
4. Rename the `.tmp` file over the placeholder. This is an atomic operation on POSIX filesystems.
5. Sync the directory holding the file to make the rename durable.

A save that fails part-way removes its placeholder and its `.tmp` file. With `fsync` disabled, the save is different: see the `fsync` option below.

**What happens if the system crashes:**

| Crash point | State on disk | What happens on restart |
|---|---|---|
| During steps 1-3 | A 0-byte placeholder, and perhaps a `.tmp` file, exist | The files are deleted the next time recovery runs |
| After step 4, before step 5 | File has its final name but the directory is not synced | On most modern journaling filesystems the file will be visible. In rare cases it may be lost. |
| After step 5 | File is fully durable | Nothing to do |

A crash during the first three steps loses that bundle's data, but no metadata refers to it yet: the server records a bundle only after its save has completed.

**Recovery walk:** When recovery runs, the store directory is walked. All `.tmp` files and 0-byte placeholders are deleted. Empty directories are removed. A timestamp fence ensures that files being written by concurrent operations are not accidentally deleted. Surviving files are reported to the metadata store for confirmation.

The fence compares each file's time with the system clock when the walk starts, and skips any file that is newer. If the clock has been set backwards since files were written, those files look new and are not reported: recovery removes their metadata entries and reports those bundles deleted, and leaves their data files on disk with no metadata. Once the clock passes the files' times, a later recovery finds them and discards them as duplicates of the deleted bundles, so those bundles are lost. On a system with no battery-backed clock that starts at a fixed date, that is every bundle in the store. Make sure the clock is right before the server starts with `--recover-store`. Where `--recover-store` is in a supervisor's command line and the clock can be behind at boot, start the server only once the clock has been synchronised.

**The `fsync` option:**

- `fsync: true` (default): the save above. The file data is synced before the rename, and the directory after it. This is the safest option.
- `fsync: false`: the bundle is written straight to its final name through the file that claims it, with no `.tmp` file and no rename, and no sync calls are made. The OS may buffer writes. A crash can lose data that has not yet been flushed to disk, and can leave an empty or partly written file under a final name: recovery deletes an empty file, and deletes a file it cannot read as a bundle. Use this only when performance matters more than durability (e.g. in-memory tmpfs, or when bundles can be retransmitted).

**Delete:** A single `remove_file` call. If the file is already gone, the error is ignored.

**Operator actions:** Start the server with `--recover-store` after a crash, with the clock set correctly.

### S3

The S3 backend stores each bundle as an object in an S3-compatible object store.

**Small bundles** (below `multipart-threshold`, default 8 MiB):

A single `PutObject` call. From S3's perspective this is atomic. If the process crashes before the call completes, the object is never created. No cleanup is needed.

**Large bundles** (at or above `multipart-threshold`):

Large bundles use S3 multipart upload:

1. `CreateMultipartUpload` -- S3 returns an upload ID.
2. Upload each part sequentially with `UploadPart`.
3. `CompleteMultipartUpload` -- makes the object visible.

If the process crashes during step 2, Hardy attempts a best-effort `AbortMultipartUpload`. However, if the process is killed before the abort can execute, the incomplete multipart upload remains in S3.

**What happens if the system crashes:**

| Crash point | State in S3 | What happens on restart |
|---|---|---|
| Before `CreateMultipartUpload` | Nothing | Nothing to do |
| During part uploads | Incomplete multipart upload exists but is invisible to `ListObjects` | Hardy does not clean this up automatically |
| After `CompleteMultipartUpload` | Object is complete and visible | Nothing to do |

**Recovery walk:** Lists all objects with the configured prefix and reports each one to the metadata store for confirmation.

**Operator actions:**

Incomplete multipart uploads are invisible to Hardy's recovery protocol and will accumulate over time if not cleaned up. Configure an [S3 lifecycle rule](https://docs.aws.amazon.com/AmazonS3/latest/userguide/mpu-abort-incomplete-mpu-lifecycle-config.html) to automatically expire incomplete uploads. For example, a rule that aborts incomplete uploads after 1 day:

```json
{
  "Rules": [
    {
      "ID": "abort-incomplete-uploads",
      "Status": "Enabled",
      "Filter": { "Prefix": "" },
      "AbortIncompleteMultipartUpload": {
        "DaysAfterInitiation": 1
      }
    }
  ]
}
```

## Metadata Backends

### SQLite

SQLite uses Write-Ahead Logging (WAL) mode. All writes run on a single writer thread, which commits the writes that arrive together as one transaction. A write is reported as done only after its transaction has committed. If a write cannot be committed, or the writer fails, the node stops rather than carry on without its metadata store.

**Insert:** A single `INSERT OR IGNORE` statement. If the process crashes before the transaction commits, SQLite's WAL recovery rolls it back and the bundle is not in the database. If it crashes after commit, the data is durable.

**Tombstone** (bundle forwarded or expired): The bundle data column is set to `NULL` but the `bundle_id` row is preserved. This prevents duplicate bundles from being re-inserted. If the process crashes before commit, the tombstone is rolled back and the metadata remains intact.

**Recovery protocol:**

1. `start_recovery()` inserts all active bundle IDs into an `unconfirmed_bundles` table. This uses `INSERT OR IGNORE`, so it is safe to re-run if the process crashes during this step.
2. `confirm_exists()` is called for each bundle found in the bundle data store. It removes the bundle from the `unconfirmed_bundles` table and returns its metadata.
3. `remove_unconfirmed()` deletes any remaining entries from `unconfirmed_bundles` a page at a time. Each page's orphaned records are read and then tombstoned in one transaction, so a crash mid-page leaves the page either untouched or fully removed. Every orphan is reported to the BPA, which counts it and sends a deletion status report where one was requested.

**What happens if the system crashes during recovery:**

| Crash point | Effect | What happens on next restart |
|---|---|---|
| During `start_recovery()` | Partially populated `unconfirmed_bundles` table | Safe to re-run (`INSERT OR IGNORE`) |
| During `confirm_exists()` | Some bundles not yet confirmed | They remain in `unconfirmed_bundles` and will be cleaned up in the next cleanup phase |
| During `remove_unconfirmed()`, or a shutdown that cancels it | The pages already committed are removed. For a page committed before the BPA was told of its orphans, any deletion reports those orphans would have produced are not sent | The records left unconfirmed are marked again by the next `start_recovery()` and removed then |

**Operator actions:** Start the server with `--recover-store` (`-r`) after a crash: see [When to Use `--recover-store`](#when-to-use-recover-store). The `--upgrade-store` and `--recover-store` CLI flags upgrade or repair the SQLite database:

- `--upgrade-store` (`-u`): upgrades the database schema in place to this build's, then runs recovery. An upgrade cannot be undone, so back up the database first. Upgrading a store written by v0.2.0 removes its live records, and recovery rebuilds them from the bundle data as newly received bundles. Their statuses start again, so bundles are routed again and a service may receive a delivery it already had. A reception report is sent again for each bundle that asked for one, a bundle larger than the current `max_bundle_size` is deleted with a warning, and `bpa.restart.orphan` counts every rebuilt bundle.
- `--recover-store` (`-r`): reconciles the metadata store with the bundle store at startup.

A store whose schema is behind this build is refused at startup, before anything changes, until the node runs with `--upgrade-store`. The server prints the reason and exits with status 1:

```text
Error: database schema requires updating: open it with upgrading enabled (hardy-bpa-server's --upgrade-store)
```

### PostgreSQL

Uses standard PostgreSQL transactions. Write operations are single statements with implicit transactions at `READ COMMITTED` isolation. Read operations use `REPEATABLE READ READ ONLY` snapshot transactions for consistency.

**Insert:** An atomic CTE that creates both the `bundles` row and the `metadata` row in a single statement. `ON CONFLICT DO NOTHING` deduplicates by `bundle_id`. If the process crashes before the statement completes, nothing is written.

**Tombstone:** Deletes the `metadata` row but preserves the `bundles` row. The unique constraint on `bundle_id` prevents reinsertion of the same bundle.

**Recovery protocol:**

Same three-phase protocol as SQLite:

1. `start_recovery()` populates an `unconfirmed` table with `ON CONFLICT DO NOTHING`.
2. `confirm_exists()` runs within an explicit transaction to atomically select the metadata and delete the unconfirmed entry.
3. `remove_unconfirmed()` deletes unconfirmed entries a page at a time using atomic CTEs. The `unconfirmed` table uses `ON DELETE CASCADE` from `metadata`, so deleting a metadata row automatically removes the corresponding unconfirmed entry.

**What happens if the system crashes during recovery:** Same as SQLite. `start_recovery` is idempotent, `confirm_exists` leaves unconfirmed entries for cleanup, and `remove_unconfirmed` uses atomic CTEs.

**Operator actions:** Standard PostgreSQL backup and recovery procedures apply. Hardy does not manage PostgreSQL replication or backups. Consider:

- Configuring PostgreSQL WAL archiving for point-in-time recovery.
- Running regular `pg_dump` backups.
- Using a connection pooler (e.g. PgBouncer) if running multiple Hardy instances against the same database.

### A Record That Cannot Be Read

If a metadata record's stored bundle or status cannot be decoded, the database is damaged, and Hardy stops rather than guess. Any call that meets the record, recovery's included, fails, and the node stops with a message that names the record's `id` and what failed to decode, after what the node was doing at the time, such as:

```text
Failed to get metadata: metadata record 42 cannot be read: status code 99 is unknown
```

How the process ends depends on where the record was met, though the logged line is the same. Met on the main task, as recovery at startup is, the panic ends the process with exit status 101. Met in a task the node spawns, such as the expiry reaper, it aborts the process with SIGABRT, which a shell or container runtime reports as exit status 134. Treat both as the same fault.

The record is left as it was, with its recovery mark. If recovery's cleanup meets it, the rest of the page being removed with it is left too; pages removed before it stay removed. The same applies if recovery cannot mark the records it is to check: the node stops instead of finishing a recovery that removed nothing.

Restore the metadata database from a backup, or remove the record by hand and let recovery rebuild it from the bundle data. Before removing it, note the name of its bundle data, in case that has to go too (see below). The name is inside the stored bundle: a path under the store directory for local disk, or the object key without the configured prefix for S3. If the stored bundle is too damaged to read, the query fails, and recovery will treat the data as an orphan instead. For SQLite:

```sql
SELECT json_extract(CAST(bundle AS TEXT), '$.metadata.storage_name') FROM bundles WHERE id = 42;
```

For PostgreSQL:

```sql
SELECT convert_from(bundle, 'UTF8')::jsonb -> 'metadata' ->> 'storage_name' FROM metadata WHERE id = 42;
```

Then, for SQLite, stop the node and run, with the record's `id`:

```sql
PRAGMA foreign_keys = ON;
BEGIN;
DELETE FROM unconfirmed_bundles WHERE id = 42;
DELETE FROM waiting_queue WHERE id = 42;
DELETE FROM bundles WHERE id = 42;
COMMIT;
```

The record's recovery mark and queue entry are deleted first, so the repair is right even with foreign keys off: SQLite hands a deleted record's `id` to the next insert, and a leftover entry would then belong to that new record.

For PostgreSQL:

```sql
BEGIN;
DELETE FROM metadata WHERE id = 42;
DELETE FROM bundles WHERE id = 42;
COMMIT;
```

Then start the node with `--recover-store`. If the bundle's data is still in the bundle store, recovery finds it with no metadata and processes it again as a newly received bundle; if not, nothing of it remains. Delete the record rather than tombstoning it: a tombstone keeps the bundle's id, so recovery would discard the data as a duplicate. If the same failure comes back after recovery, the bundle's data is what rebuilt the record: delete it from the bundle store too, by the name noted above.

## Cross-Store Failures

Since metadata and bundle data live in separate stores, three inconsistent states are possible after a crash:

**Metadata exists, bundle data missing** (data lost from the bundle store or deleted from it outside Hardy, or a crash part-way through reassembling a fragmented bundle):

- The recovery walk does not find the bundle data.
- The metadata entry stays unconfirmed.
- The cleanup phase deletes the orphaned metadata, and the bundle is reported deleted.

**Bundle data exists, metadata missing** (crash after bundle save but before metadata insert):

- The recovery walk finds the bundle data.
- `confirm_exists` finds no matching metadata.
- Recovery processes the data again as a newly received bundle.

**Both exist and are consistent:**

- `confirm_exists` succeeds, the entry is removed from the unconfirmed set, and normal operation resumes.

Recovery handles every combination without further action, once the server is started with `--recover-store`.
