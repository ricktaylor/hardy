# hardy-sqlite-storage Design

SQLite-based metadata storage implementing the MetadataStorage trait.

## Design Goals

- **Serverless operation.** Use an embedded database that requires no separate server process. SQLite provides ACID guarantees in a single-file format.

- **Efficient queries.** Support fast lookup by bundle ID, polling by status, and ordering by expiry time. Index the fields used in frequent queries.

- **Concurrent access.** Allow multiple readers while supporting serialised writes. The BPA's parallel processing model requires concurrent metadata access.

- **A non-blocking runtime.** Keep SQLite's blocking I/O off the async runtime's worker threads, so a slow write or checkpoint never stalls unrelated tasks.

- **Schema evolution.** Support database migrations when the schema changes between versions without requiring manual intervention.

## Architecture Overview

The storage layer sits between the BPA and a SQLite database file:

```mermaid
flowchart LR
    BPA --> writes["Writes: insert(), swap_status(), tombstone*(), resets, recovery, poll_waiting()"]
    BPA --> reads["Reads: get(), the other poll_*()"]
    writes --> writer["Writer thread (one connection, batched transactions)"]
    reads --> readers["Reader pool (query-only connections, blocking thread pool)"]
    writer -. "WAL size" .-> checkpoint["Checkpoint thread (own connection)"]
    writer & readers & checkpoint --> sqlite["SQLite (WAL mode)"]
```

Bundle metadata is serialised as JSON and stored alongside indexed columns that enable efficient querying without deserialising every row. Every write runs on a single dedicated writer thread that owns the only writing connection; reads run on a bounded pool of query-only connections on Tokio's blocking thread pool; and a checkpoint thread copies the write-ahead log into the database file. Once the store is open, no SQLite call runs on an async worker thread. Opening and dropping it are the exceptions: `SqliteStorage::new` opens the database and applies any pending migration on the calling thread, and dropping the store blocks while the writer thread commits what is queued, runs a final checkpoint and is joined.

## Key Design Decisions

### Embedded SQLite vs External Database

SQLite was chosen over external databases (PostgreSQL, Redis) for several reasons.

It's serverless and file-based. No database server needs to be deployed, configured, or monitored. The database is a single file that can be backed up by copying.

It's embeddable. The SQLite library compiles directly into the application. There's no network communication overhead or connection establishment latency.

It has excellent tooling. Standard tools can inspect and modify the database for debugging or maintenance. The file format is stable and well-documented.

### WAL Mode for Concurrent Access

The database uses Write-Ahead Logging (WAL) mode rather than the default rollback journal, applied at connection setup — journal mode cannot be changed inside the migration transaction, so it cannot live in the schema files. This choice directly supports the BPA's access pattern where the dispatcher reads metadata frequently while the store writes updates.

In WAL mode, readers don't block writers and writers don't block readers. Readers see a consistent snapshot even during writes. This is critical because bundle processing involves frequent metadata lookups that shouldn't stall behind write operations.

The trade-off is additional disk space for the WAL file and slightly more complex recovery, but these are acceptable given the concurrency benefits.

### Indexed Status Fields with Serialised Metadata

Bundle metadata is stored as a serialised JSON blob, but key fields (status, expiry, received_at) are duplicated in indexed columns. This duplication is intentional.

The alternative would be to deserialise every row when querying by status or expiry. For a store with thousands of bundles, this would be prohibitively slow. By extracting queryable fields into indexed columns, the database can filter efficiently and only deserialise the rows that match.

The status is encoded as a numeric code with parameters rather than as a string or JSON. Numeric comparisons are faster and indexes on integers are more compact.

### Indexes Hold Live Bundles Only

Deleting a bundle leaves a tombstone: the row stays, with its bundle and status columns set to NULL, so that its bundle ID still refuses a replay. Tombstones outnumber live bundles on any node that has been running for a while, and no query looks for one by expiry or by status. The two secondary indexes are therefore partial indexes, which hold an entry only for a row that satisfies a condition: the expiry index holds rows with a bundle, and the status index holds rows with a status. The row's own `bundle_id` uniqueness index still covers every row.

This matters on the write path. A bundle's last write turns its row into a tombstone, and with full indexes that write also moved the row's status entry into the run of NULLs at the front of the status index and kept its expiry entry for ever. With partial indexes it removes both entries, so the indexes stay the size of the live backlog instead of growing with every bundle the node has ever handled. That, not the count of index operations per write, is what moves the throughput: a bundle's lifetime writes about half as many pages to the WAL, because each index page it touches is in a smaller index. It matters to the reaper too: its expiry poll reads the expiry index from the front, and no longer walks every tombstone older than the first live bundle. With 200,000 tombstones ahead of the first live bundle, the poll takes 0.8 ms instead of 360 ms.

SQLite uses a partial index only for a query whose own conditions imply the index's. The expiry poll and the recovery scan state `bundle IS NOT NULL` outright, and every status-keyed query compares `status_code` with `=`, which a NULL never satisfies. A test pins the expiry poll's query plan, alongside the existing one for the queue polls, so that a change to either query that loses its index fails the build.

### Status Columns as Source of Truth

The processing status is stored only in the indexed columns: the serialised blob is the BPA's `StoredBundle` record — the wire bundle and its `BundleMetadata` — which carries no status. Every read path (`get`, `confirm_exists`, `poll_expiry`, `poll_waiting`, `poll_pending`, `poll_adu_fragments`, `poll_service_waiting`) re-imposes the status through `StoredBundle::into_bundle`, either decoding the columns with `to_status()` or taking the status the query filtered on, so the blob and the columns cannot disagree about it.

This matters most for status transitions, which touch only the columns. `swap_status` is a conditional compare-and-swap on the status columns, and the queue sweeps (`reset_peer_queue`, `reset_peer_ack_pending`, `reset_service_queue`) can touch many rows and may be called frequently (whenever a peer connection drops); each is a single `UPDATE … SET status_code = …` rather than a deserialise and re-serialise of every matching bundle.

The trade-off is a small amount of extra work on every read (extracting and mapping the status columns), but this cost is negligible compared to the I/O already involved in reading the row. The benefit is that status transitions remain simple SQL updates with no serialisation overhead.

### A Single Writer Thread with Opportunistic Batching

SQLite allows one writer at a time, so writes must be serialised somewhere. They are serialised on a dedicated OS thread that owns the store's only writing connection. Each trait method submits its write to the thread as a closure over a queue and awaits the reply. The thread runs in arrival order, so writers never race for SQLite's write lock or retry on `SQLITE_BUSY`.

Running the writes on their own thread keeps them off Tokio's async workers. A SQLite write is blocking I/O, and on a worker thread it would stall every task scheduled there.

The writer batches without a timer. It blocks until a write arrives, then takes whatever else has queued meanwhile (up to 64 writes) and runs the batch in one transaction, with each write in its own savepoint. An idle store therefore commits each write on its own with no added latency, while under load the batches grow by themselves and the per-transaction cost is shared. The savepoints keep each write atomic and independent: a write that fails rolls back alone and the rest of the batch commits. Every caller is answered only after its batch's commit has completed, so no caller acts on a write that did not commit, and if the commit itself fails, every write in the batch reports the failure. A write whose caller has already gone by the time its turn comes is skipped.

Not every failure stops at a savepoint. On a full disk, an I/O error or an out-of-memory condition, SQLite rolls back the whole transaction, not just the statement that failed. The writer checks for this after each write. If the transaction has gone, the batch stops there. No later write in the batch is run: with no transaction around it, it would commit on its own while its caller was told the batch had failed.

What happens next depends on whether the failure may clear by itself, as described under the failure rules below. If it may, the writer rolls the batch back and runs it again, every write included, and keeps doing so under the retry policy. A write that fails that way, inside its own savepoint, stops and reruns its batch the same way, even though SQLite left the transaction open. Each run starts from the state the rollback restored, so a write that does the same thing each time it runs takes effect once, and the writes are written to allow it: each only reads the values it captured. Once the failure outlasts the retries, or at once if it cannot clear, every write in the batch fails with the error that caused it, including the writes that had already succeeded, because none of them took effect.

The trade-off is one cross-thread hand-off per operation, which adds roughly a tenth of a millisecond of latency. A strictly sequential caller is therefore slower than running SQLite inline. The BPA's workload is concurrent, and a bundle's metadata writes sit beside bundle-data I/O that costs far more, so the design favours throughput under load and an unblocked runtime. The figures are under [Performance](#performance).

Rejected alternatives:

- **A Tokio mutex around a pooled connection.** It serialises writes but runs them, and their checkpoints, on async workers, and every write pays its own transaction.
- **A batching window.** Waiting a few milliseconds to collect writes adds that delay to every write on a lightly loaded node, where nothing would have joined the batch anyway.
- **Batching only inserts.** After ingress, a bundle's writes are mostly conditional status swaps and tombstones, so insert-only batching would leave most of the traffic unbatched.

### Checkpoints on Their Own Thread

Under `synchronous = NORMAL` a commit only appends to the WAL; the fsyncs happen at a checkpoint, which copies the WAL's pages into the database file and syncs it. SQLite's default runs the checkpoint inside whichever commit takes the WAL past 1000 pages, so the writer stops for it, and every write queued behind it waits: on the order of 20 ms, several times a second under load.

The store turns that default off. Between batches the writer reads the WAL's backlog, the pages no checkpoint has yet copied, and once that passes 1000 pages (4 MiB) it wakes a checkpoint thread. That thread has its own connection. It copies the WAL in passive checkpoints, which never wait for the writer or for a reader, and syncs the database file after each one that copied anything. The writer carries on committing throughout.

Two things a background checkpoint cannot do are left to the writer, at thresholds chosen so that they are rare:

- **Restarting the WAL.** SQLite reuses the WAL file from its beginning only once every page in it has been copied, and a checkpoint racing the writer never quite gets there. So once the WAL passes 8000 pages (32 MiB), the writer copies the remainder itself, between two batches. By then the checkpoint thread has copied and synced nearly all of it, so the writer's share is the few pages written since, an eighth as often as the default's checkpoints. Below the threshold the WAL is left to grow and the writer never stops for a checkpoint.
- **Bounding the WAL.** A writer faster than the checkpoint thread would grow the WAL without limit. At 16000 pages (64 MiB) the writer waits for the checkpoint in flight before taking its next batch, which holds the write rate to the checkpoint rate. This is reached only at sustained saturation, and holds a batch up for as long as the cycle in flight takes to finish. The limit holds the WAL to about 64 MiB only while no reader keeps a snapshot open, because a checkpoint cannot copy past the oldest snapshot still in use. No read holds one across calls: each runs in its own implicit transaction, and the polls page with a cursor.

The database file is synced through the file handle SQLite already holds, reached with `sqlite3_file_control`. Opening a second handle to sync is not an option on POSIX systems: closing any descriptor of a file releases every lock the process holds on that file, including the ones SQLite relies on. That call is the crate's one use of `unsafe`.

When the store closes, the writer thread stops the checkpoint thread and copies what is left of the WAL itself, once its last batch has committed. SQLite would otherwise checkpoint as the last connection closes, and with the pool's readers still open after the writer that would be a reader, on whichever thread dropped the store.

The trade-off is disk space and recovery time: the WAL holds up to about 64 MiB instead of about 4 MiB, while no reader holds an old snapshot open, and the next open after a crash replays whatever it holds. If the WAL does pass the limit, the store logs a warning once.

Rejected alternatives:

- **Raising SQLite's automatic checkpoint threshold.** The checkpoint still runs on the writer. It runs less often, but each one copies more and stalls the writer for longer.
- **Checkpointing from a reader connection.** Readers are query-only and pooled on Tokio's blocking pool, which is the wrong place for a periodic sync of the whole database file.

### A Store That Cannot Write Stops the Process

The store keeps trying while a failure may clear, and a failure that will not clear ends the process. This is the rule `hardy-async`'s task pools apply to a panicking task, for the same reason: a broken invariant or failed infrastructure is not something a graceful shutdown gets past.

A failure may clear if it comes from the store's surroundings, not from the database or the statement: a full disk, a shortage of memory, a file the store cannot open for the moment (out of file descriptors, say), or an I/O error other than a failed sync, which on network storage can be brief. The store retries the step that hit it every 100 ms, for a minute of pauses in all. It logs a warning when the failure first appears, and an error if it is still there when the minute is up; the failure is then treated as one that will not clear. A failure that does clear holds the step up for at most 100 ms longer than it lasted. The pause is fixed: nothing retried is contended, so spacing the retries out would not help the failure clear. These do not clear:

- **A failed sync.** The operating system may have discarded the pages it could not write, so a later sync that succeeds proves nothing about them.
- **A lock held by another process, or the WAL's locking protocol failing.** The store's own connections never wait on each other for a lock: only the writer thread writes, readers never wait on it, and the checkpoint steps that race the writer for one of the WAL's locks are deferred instead. A write that finds the database locked has found another process using the store. It waits out SQLite's five-second busy timeout once, and then fails. A protocol failure has already been retried inside SQLite for seconds, and means the same.
- **A database that has become read-only,** through a remount or a change of permissions, which takes an operator to undo.
- **Corruption, or a database file that has been moved or deleted.**
- **A failure the statement causes,** such as a constraint violation, which fails the same way every time. This is the write's own result, returned to its caller, and its batch commits around it.

While the writer thread retries a batch, every metadata write waits behind it. Ingress waits on its insert, and the dispatcher's processing pool on its status swaps, so the pipeline stalls for as long as the failure lasts; reads carry on. The retries are bounded so that a store that does not recover ends the process instead of stalling it, and so that a stuck store does not hold up a graceful shutdown for ever: the BPA's tasks await their writes without watching for cancellation. A node whose disk stays full for longer than that stops, and starts again with the same disk.

Checkpoint steps the writer runs itself, reading the WAL's size and finishing a cycle, are not retried on the writer: one that fails in a way that may clear is left for a later batch, and the WAL grows meanwhile. The checkpoint thread retries the cycles it runs. The writer waits for that thread only once the WAL reaches its 64 MiB limit, so a checkpoint failure holds up writes only there.

Reads are not retried. A reader takes no write lock, so the five-second busy timeout every connection has already covers its lock waits, and a read cannot fill the disk.

- **A panic on the writer thread, on the checkpoint thread, or in a read** aborts the process. Without this, a panic on the writer thread would leave the process running while every later write failed, and a panic in a read would reach only the one caller waiting on it. The abort comes once the panic has unwound to the top of the thread, so for that interval the writer thread's queued writes, and any that arrive meanwhile, are failed as the store shutting down; the BPA treats that as fatal too, so either way the process ends.
- **A checkpoint that fails** in a way that will not clear, or that outlasts the retries, panics its thread, and so aborts: no caller waits on a checkpoint to be handed the error. A checkpoint step that loses a race for one of the WAL's locks is not a failure; it is left for the writer's next batch.
- **A write that fails** in a way that will not clear, or that outlasts the retries, is returned to its caller, as before, with its whole batch if SQLite rolled the transaction back. The BPA treats every storage error as fatal, so this too ends the process, by way of the caller, a failure to mark the records in `start_recovery` included.

One consequence of batching is that a failed commit fails up to 64 callers at once, where each write used to fail alone. Since any one of those failures is fatal to the BPA, the outcome is the same.

### Pooled Readers off the Async Runtime

Reads run on Tokio's blocking thread pool, each on a connection taken from a pool bounded at one connection per hardware thread. The connections are query-only (`PRAGMA query_only`), so a write routed through them by mistake fails rather than racing the writer. Under WAL a reader sees a consistent snapshot and never blocks or waits on the writer. Because the writer answers a caller only after the commit, a read issued after a write's reply always sees that write.

Tokio's blocking pool already provides the threads, so the store keeps no reader threads of its own. Reader connections are separate from the writing connection, so each commit invalidates a reader's page cache and the next read re-fetches its pages from the WAL. That cost is accepted to keep reads concurrent with writes.

### Flyway-Inspired Migration

Schema migrations follow the pattern established by Flyway: numbered SQL files applied in sequence, with checksums to detect tampering.

Migration files are embedded at compile time, so there's no risk of missing migration scripts at runtime. Each migration's hash is stored in the database; if a hash doesn't match on startup, opening the store fails with an error (the schema was modified outside the migration system).

The `upgrade` argument to `SqliteStorage::new` (hardy-bpa-server's `--upgrade-store` flag) allows administrators to control when migrations run. In production, this prevents unexpected schema changes during routine restarts. A store that is behind this build is refused without the flag, and the error names it. A store whose history does not match this build's, such as one an unreleased build migrated, is refused before anything changes, and the error says to wipe the store or run the build that wrote it. `SqliteStorage::new` returns either refusal as `Error::Migration`, like every other reason the store won't open, rather than stopping the process itself: the caller decides what a store that won't open means, and `hardy-bpa-server` prints the error's text and exits with status 1.

| Migration | Change |
|---|---|
| `01_setup` | The tables and the first indexes, as v0.2.0 shipped them |
| `02_reingest_and_live_row_indexes` | Removes every live record, with its mark and queue entry, for recovery to rebuild, and keeps the tombstones; replaces the indexes on `bundles` with the live-row expiry and status indexes |

## Performance

`tests/throughput.rs` is an `#[ignore]`d benchmark of the store through the `MetadataStorage` trait; its module documentation says how to run it. Each simulated bundle makes the metadata calls of one forwarding lifecycle: an insert, two status swaps, a get, a conditional tombstone and a tombstone. That is five writes and one read. The figures below compare this design with the one it replaced (a Tokio mutex around a pooled connection, with SQLite's own checkpoints), from the same benchmark on one machine: 4 vCPU (Intel Xeon, 2.20 GHz), the database on an ext4 cloud persistent disk, 4 runtime worker threads, SQLite 3.54.1. Absolute figures depend on the disk; the comparison is what carries over.

Bundles per second, with each task running its bundles back to back:

| Concurrent tasks | Previous design | This design |
| :--- | ---: | ---: |
| 1 | 1,400–1,500 | 800–1,200 |
| 4 | 1,260–1,300 | 2,700–2,800 |
| 16 | 1,100–1,130 | 4,800–4,850 |
| 64 | 980–1,030 | 6,600–6,800 |

The previous design slowed as callers were added, because every write paid its own transaction and every queued write waited behind each checkpoint. This one speeds up, because a batch shares one transaction. A single sequential caller is the one case that is slower, by the thread hand-off on every call.

At a steady 600 bundles per second (3,000 writes per second) from 64 tasks, 99th-percentile write latency falls from 18–19 ms to under 0.7 ms, and no write takes over 20 ms, against about 700 of 96,000 before. The runtime stays responsive throughout: a task that wakes every millisecond is never more than 5 ms late, where the previous design's checkpoints held runtime threads for up to 42 ms. Saturated for 20 seconds, the slowest single write takes 38 ms against 550 ms before.


The MetadataStorage trait requires a recovery protocol to synchronise metadata with bundle data after crashes. The implementation uses an "unconfirmed" table to track entries during recovery:

1. **start_recovery()** - All existing entries are marked unconfirmed
2. **confirm_exists()** - As the BPA finds bundle data on disk, it confirms each entry
3. **remove_unconfirmed()** - Entries without corresponding data are reported and removed

This protocol handles the case where a crash occurred after writing bundle data but before updating metadata, or vice versa.

A recovery that stops partway, an upgrade's included, leaves its marks behind for the next one: `start_recovery` marks again with `INSERT OR IGNORE`, and the next sweep removes whatever is still unconfirmed. So a node whose recovery stopped is started with `--recover-store` again, and the marks it left cost nothing.

Each page of the sweep is a write of its own, committed before the next begins. A page holds the database's write lock for roughly 1 ms per 64 records (one measurement, on one host), so a writer in another process waits for at most one page at a time, not for the whole sweep.

A tombstone is an `UPDATE` that sets the row's bundle and status to NULL, not a `DELETE`, so the `ON DELETE CASCADE` on `unconfirmed_bundles` and `waiting_queue` never fires: a mark or a queue entry outlives its row's tombstone. `remove_unconfirmed` and `poll_waiting` therefore page through their tables until no entries remain, rather than stopping at a page that holds no live record. PostgreSQL tombstones with a `DELETE`, so its cascade removes the mark with the row, and its sweep can stop at an empty page.

A record whose stored bundle or status does not decode means the database is damaged. Every read that meets one, recovery's included, fails with an error naming the record's `id` and the cause: the bundle's decode error, or which status column is missing, out of range, not UTF-8 or not an EID, or an unknown status code. The BPA stops on it. Nothing skips such a record, invents a status for it, or tombstones it: skipping strands the bundle, and tombstoning a record whose data is on disk makes the re-ingest of that data lose to the tombstone, deleting it unreported. `confirm_exists` decodes the record before it deletes the mark, and `remove_unconfirmed` decodes a whole page before it tombstones any of it, so a failed call leaves the store as it was. If the mark step itself fails, `start_recovery` panics, since a sweep without marks would leave every orphan in place.

An undecodable record means damage only if no build writes a record that another build cannot read. So a change to how a status or a bundle is stored must ship with a schema migration, even one that changes no table: the migration check then refuses the store to an older build with a clear error, instead of that build failing on the first record it reads. A migration that leaves records this build cannot decode removes them, and the recovery that follows an upgrade rebuilds them from the bundle data: migration 02 does so for a store written by v0.2.0, whose records predate the current format. Status codes are append-only. The store keeps no codec version of its own: the migration list already versions the format, and a separate gate on the codec would only repeat the migration check.

Two engine facts that the recovery tables rest on are not enforced by the schema. `bundles.id` has no `AUTOINCREMENT`, so SQLite hands the id of a deleted row with the highest id to the next insert. Nothing deletes from `bundles` today — a tombstone is an `UPDATE` — so a mark or a queue entry can never name a different bundle from the one it was made for; the first thing that does delete from `bundles` must clear the row's entries in `unconfirmed_bundles` and `waiting_queue` first, or make the cascades live. And the cascades depend on `PRAGMA foreign_keys`, which SQLite sets per connection: the store turns it on for its writing connection, but the `sqlite3` shell does not by default, so a hand edit can insert an entry for a row that does not exist, or delete a row and leave its entries behind. The repair steps in the recovery guide delete a record's entries before the record for that reason.

Migration 04 dropped `idx_bundles_received_at` with the comment that no query orders by `received_at` alone. One does: `poll_waiting` reads the page it has claimed from `bundles` with `ORDER BY received_at ASC`. The index could go anyway — that query finds its rows by id through `rarray`, so it sorts at most one page in a temp B-tree, and its plan is the same four steps with the index present as without. The claim that feeds it sorts the whole queue, but on `waiting_queue`, which keeps `idx_waiting_queue_received_at`.

Three schema changes were considered for the sweep and left for the next migration, since a shipped migration cannot be edited. A `CHECK ((bundle IS NULL) = (status_code IS NULL))` on `bundles` would make the tombstone invariant the schema's; SQLite can only add it by rebuilding the table, every tombstone statement already nulls both columns in one `UPDATE`, and a read that meets a live row with no status code fails with an error naming it. An `AFTER UPDATE OF bundle` trigger that deletes a tombstoned row's entries would let `poll_waiting` stop at an empty page, but not the sweep, whose loop also covers the marks an interrupted sweep leaves behind. And `unconfirmed_bundles.id` as a rowid alias measured 5,000 marks at 10 pages instead of 27.

## Configuration

| Option | Default | Purpose |
|--------|---------|---------|
| `db_dir` | Platform-specific | Directory containing the database file |
| `db_name` | `metadata.db` | Database filename |

Default directories follow platform conventions: `~/.cache/` on Linux, `~/Library/Caches/` on macOS, `%LOCALAPPDATA%` on Windows. Fallback paths are used when user directories aren't available.

## Integration

### With hardy-bpa

Implements the `MetadataStorage` trait. The BPA calls trait methods for bundle lifecycle management without knowing the underlying storage mechanism.

### With hardy-bpa-server

The server instantiates sqlite-storage based on configuration and injects it into the BPA.

## Dependencies

| Crate | Purpose |
|-------|---------|
| hardy-bpa | `MetadataStorage` trait definition |
| rusqlite | SQLite database access (bundled SQLite) |
| serde_json | Bundle serialisation |
| directories | Platform-specific default paths |
| tokio | Writer queue and replies; the blocking thread pool for reads |

## Testing

- [Test Plan](test_plan.md) - SQLite metadata persistence verification
