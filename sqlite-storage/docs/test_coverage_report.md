# SQLite Storage Test Coverage Report

| Document Info | Details |
| :--- | :--- |
| **Module** | `hardy-sqlite-storage` |
| **Crate version** | `0.6.0` |
| **Standard** | — |
| **Test Plans** | [`PLAN-SQLITE-01`](test_plan.md), [`PLAN-STORE-01`](../../tests/storage/docs/test_plan.md) |

## 1. LLR Coverage Summary (Requirements Verification Matrix)

The `MetadataStorage` trait contract is verified by the shared storage harness (17 tests, all pass). Recovery is verified end to end: the harness checks that `MetadataStorage::start_recovery()` leaves every record unchanged and marks it once (META-12), that `confirm_exists()` returns a marked record (META-05), and that `remove_unconfirmed()` reports and removes only the records nobody confirmed, with their stored status (META-13). The BPA's `storage/recover.rs` orchestrates these trait methods during restart.

| Part 4 Ref | Requirement | Result | Verified By |
| :--- | :--- | :--- | :--- |
| 7.2 | Metadata storage | **Pass** | META-01..17 ([`PLAN-STORE-01`](../../tests/storage/docs/test_plan.md) §4) |
| 7.2.1 | Store/retrieve metadata | **Pass** | META-01 (insert and get), META-03 (status update by compare-and-swap) |
| 7.2.2 | Configurable database location | **Pass** | SQL-01 (`test_configuration_custom_db_dir`) |
| 7.3 | Recovery after restart | **Pass** | META-05 (confirm_exists) + META-12 (start_recovery) + META-13 (remove_unconfirmed) |

## 2. Test Inventory

### Generic harness tests (via `tests/storage/`)

17 integration tests run against SQLite: 14 via `storage_meta_tests!(sqlite, ...)` and the three recovery tests (META-05, META-12, META-13) via `storage_recovery_tests!`. See [`PLAN-STORE-01`](../../tests/storage/docs/test_plan.md) §3.2 for registration details and §4 for test scenarios.

All 17 pass. No failures or skips.

### Backend-specific tests (`migrate.rs`, `storage.rs`, `writer.rs`, `reader_pool.rs`, `checkpoint.rs`, `wal.rs`, `retry.rs`, `thread.rs`)

78 unit tests. 69 cover the 49 planned scenarios (SQL-01..49); the other 9 pin the status encoding and the query plans of the queue polls and the recovery sweep's claim, which the plan does not list as scenarios.

| Test Function | Plan Ref | Scope |
| :--- | :--- | :--- |
| `test_configuration_custom_db_dir` | SQL-01 | DB file created at configured path |
| `test_migration_creates_schema` | SQL-02 | Fresh DB: schema + version record created |
| `test_migration_reopen_is_noop` | SQL-02 | Re-migration: no new rows added |
| `test_migration_upgrade_required` | SQL-02 | upgrade=false on fresh DB returns error |
| `test_migration_detects_missing_historic` | SQL-03 | Renamed version row detected as missing |
| `test_migration_detects_extra_historic` | SQL-03 | Inserted fake version row detected |
| `test_migration_detects_altered_historic` | SQL-03 | Corrupted hash detected |
| `test_concurrency_no_sqlite_busy` | SQL-04 | 10 concurrent writers, all succeed |
| `get_fails_at_a_bundle_that_does_not_decode` | SQL-05 | `get` fails at a record whose bundle does not decode, naming it; the record stays |
| `test_waiting_queue_invalidation` | SQL-06 | Status change clears waiting queue |
| `a_failing_write_rolls_back_alone` | SQL-07 | A failing write in a batch rolls back alone |
| `a_failed_commit_fails_its_whole_batch` | SQL-08 | A failed commit fails every write in the batch |
| `an_abandoned_write_is_not_run` | SQL-09 | A dropped caller's write is skipped |
| `a_reader_refuses_to_write` | SQL-10 | Reader connections are query-only |
| `a_cycle_copies_the_wal_in_the_background` | SQL-11 | The checkpoint thread copies the WAL |
| `the_wal_is_left_alone_below_the_cycle_threshold` | SQL-12 | SQLite's automatic checkpoint is off |
| `the_writer_finishes_a_cycle_past_the_restart_bound` | SQL-13 | The writer finishes a cycle and the WAL restarts |
| `the_writer_leaves_the_remainder_below_the_restart_bound` | SQL-14 | No writer checkpoint below the restart bound |
| `the_writer_waits_for_the_cycle_at_the_limit` | SQL-15 | The writer waits at the WAL size limit |
| `the_writer_carries_on_below_the_limit` | SQL-15 | The writer does not wait below the limit |
| `the_limit_is_noted_once_until_the_wal_shrinks` | SQL-15 | Reaching the limit warns once |
| `the_database_file_syncs_through_its_own_handle` | SQL-16 | The database file syncs through SQLite's handle |
| `test_tombstones_leave_the_secondary_indexes` | SQL-17 | A tombstone leaves both secondary indexes |
| `poll_expiry_plan_uses_the_live_row_index` | SQL-18 | The expiry poll is served by the live-row index |
| `bundles_has_only_the_live_row_indexes` | SQL-19 | No other secondary index exists |
| `a_write_that_loses_the_transaction_fails_its_whole_batch` | SQL-20 | A write that makes SQLite roll back the transaction fails its whole batch |
| `test_migration_applies_the_pending_migration` | SQL-21 | A store one migration behind is upgraded |
| `test_migration_applies_every_pending_migration` | SQL-21 | A store several migrations behind is upgraded |
| `test_migration_refuses_a_store_behind_without_upgrade` | SQL-21 | Without upgrade: `UpdateRequired`, store unchanged |
| `a_panicking_worker_aborts_the_process` | SQL-22 | A worker thread's panic aborts the process |
| `a_worker_that_returns_is_joined` | SQL-22 | A worker that returns is joined, with no abort |
| `a_panicking_write_aborts_the_process` | SQL-22 | A panic inside a write aborts the process |
| `a_panicking_read_aborts_the_process` | SQL-22 | A panic inside a read aborts the process |
| `a_busy_checkpoint_step_is_deferred` | SQL-23 | A step that lost a lock race is deferred |
| `the_writer_defers_a_checkpoint_step_that_may_clear` | SQL-23 | The writer defers, not retries, a step that may clear |
| `the_writer_fails_on_a_checkpoint_step_that_will_not_clear` | SQL-23 | The writer panics on a failed sync |
| `a_failing_cycle_is_retried_until_the_policy_gives_up` | SQL-23 | The checkpoint thread retries a failing cycle, then returns the failure |
| `a_failed_checkpoint_aborts_the_process` | SQL-23 | A checkpoint that keeps failing aborts the process |
| `a_recoverable_failure_is_retried_until_it_clears` | SQL-24 | A failure that may clear is retried until it does |
| `a_failure_that_outlasts_max_elapsed_time_stands` | SQL-24 | The failure stands once the maximum elapsed time is spent |
| `an_unrecoverable_failure_is_not_retried` | SQL-24 | A failure that will not clear runs once |
| `a_failed_sync_is_unrecoverable` | SQL-24 | Which failures may clear |
| `a_batch_that_fails_until_the_failure_clears_runs_again` | SQL-24 | The batch runs again; each write takes effect once |
| `remove_unconfirmed_sweeps_past_a_page_tombstoned_since_marking` | SQL-25 | The orphan behind a tombstoned page is still reported, with its status |
| `poll_waiting_reads_past_a_page_tombstoned_since_queueing` | SQL-26 | The bundle queued behind a tombstoned page is still returned |
| `remove_unconfirmed_fails_on_a_status_it_cannot_read_and_changes_nothing` | SQL-27 | An orphan with an unreadable status fails the sweep; nothing is reported or removed |
| `remove_unconfirmed_reports_every_page_in_order` | SQL-28 | A sweep over several pages reports every orphan in order and removes it |
| `confirm_exists_fails_on_a_status_it_cannot_read_and_keeps_the_mark` | SQL-29 | Confirming a record with an unreadable status fails; the record and its mark stay |
| `get_fails_at_a_record_with_no_status_code` | SQL-30 | `get` fails at a live record with no status code |
| `poll_expiry_sends_up_to_a_status_it_cannot_read_then_fails` | SQL-31 | The expiry poll sends the record before an unreadable status, then fails |
| `poll_waiting_fails_at_a_bundle_that_does_not_decode` | SQL-32 | The waiting poll fails at a bundle that does not decode, having sent nothing |
| `poll_service_waiting_fails_at_a_bundle_that_does_not_decode` | SQL-33 | The service poll does the same |
| `poll_adu_fragments_fails_at_a_bundle_that_does_not_decode` | SQL-34 | The fragment poll does the same |
| `poll_pending_fails_at_a_bundle_that_does_not_decode` | SQL-35 | The pending poll does the same |
| `poll_pending_fails_at_a_forward_pending_adjacency_that_is_not_utf8` | SQL-36 | A forwarding adjacency that is not UTF-8 is the record's status failing |
| `remove_unconfirmed_fails_at_a_bundle_that_does_not_decode_and_changes_nothing` | SQL-37 | An orphan whose bundle does not decode fails the sweep; nothing is reported or removed |
| `confirm_exists_fails_at_a_bundle_that_does_not_decode_and_keeps_the_mark` | SQL-38 | Confirming a record whose bundle does not decode fails; the mark stays |
| `a_status_that_does_not_decode_names_the_record_and_the_cause` | SQL-39 | Each way a status fails: no code, an unknown code, a missing parameter, a parameter out of range, a missing EID, an EID that is not UTF-8, an EID that does not parse |
| `a_stored_bundle_that_does_not_decode_names_the_record` | SQL-39 | A stored bundle that is not JSON; the error's `Debug` reads as its `Display` |
| `poll_waiting_skips_a_queued_record_that_is_no_longer_waiting` | SQL-40 | A queue entry for a record that moved on is dropped, not handed out |
| `a_migrated_store_has_the_live_row_schema` | SQL-41 | A migrated store has 01's tables and the two live-row indexes |
| `upgrading_a_v0_2_0_store_keeps_only_its_tombstones` | SQL-42 | Upgrading a v0.2.0 store, with foreign keys on, keeps its tombstone and nothing else |
| `a_store_with_a_foreign_history_is_refused_unchanged` | SQL-43 | An unreleased build's history is refused, unchanged, with the remedy in the message |
| `poll_expiry_fails_at_a_bundle_that_does_not_decode` | SQL-44 | The expiry poll fails at a bundle that does not decode, having sent nothing |
| `poll_expiry_fails_at_a_record_with_no_status_code` | SQL-45 | The expiry poll meets a record with no status code, which `IS NOT` lets through, and fails |
| `start_recovery_returns_a_failure_to_mark` | SQL-46 | A failure to mark the records comes back from `start_recovery` as SQLite's error |
| `opening_a_store_behind_this_build_returns_the_refusal` | SQL-47 | Opening a store behind this build without upgrading returns the refusal, with the remedy in its text |
| `received_at_is_stored_in_utc` | SQL-48 | Arrival times are stored in UTC, so the waiting queue is in arrival order whatever offset they carried |
| `remove_unconfirmed_claims_one_page_per_write` | SQL-49 | A sweep claims exactly one page per write; a consumer that goes leaves the records behind the page for the next sweep |
| `remove_unconfirmed_claim_plan_uses_the_mark_index` | — | The sweep's claim walks and deletes the marks through their index, with no sort step |
| `test_journal_mode_is_wal` | — | The database is in WAL mode |
| `test_forward_ack_pending_roundtrip_and_reset` | — | `ForwardAckPending` round trip and peer reset |
| `test_swap_status_is_conditional` | — | `swap_status` applies only from the expected status |
| `test_tombstone_if_is_conditional` | — | `tombstone_if` applies only from the expected status |
| `test_dispatch_pending_round_trip_and_poll` | — | `DispatchPending` round trip and poll |
| `test_delivery_statuses_roundtrip_poll_and_reset` | — | Delivery statuses: round trip, poll and service reset |
| `poll_pending_plan_has_no_temp_btree` | — | The queue polls sort in index order |
| `status_codec_numbering_is_frozen` | — | The on-disk status numbering is unchanged |

## 3. Coverage vs Plan

Coverage is measured against [`PLAN-SQLITE-01`](test_plan.md) (backend-specific) and [`PLAN-STORE-01`](../../tests/storage/docs/test_plan.md) (trait contract).

| Source | Scope | Planned | Implemented | Status |
| :--- | :--- | :--- | :--- | :--- |
| `PLAN-STORE-01` Suite A (META-01..04, 15, 17) | CRUD & tombstone semantics | 6 | 6 | Complete |
| `PLAN-STORE-01` Suite B (META-06..10, 14) | Polling & ordering | 6 | 6 | Complete |
| `PLAN-STORE-01` Suite C (META-05, 11..13, 16) | State transitions & bulk ops | 5 | 5 | Complete |
| `PLAN-SQLITE-01` §4 (SQL-01..49) | Backend-specific | 49 | 49 | Complete (69 tests) |
| **Total** | | **66** | **66** | **100%** |

## 4. Line Coverage

> Current figures are generated — see the [coverage summary](../../docs/coverage_summary.md) (refreshed by `scripts/run_lcov.sh`) and the live coverage dashboards (CFLite fuzz coverage on gh-pages; CI-published coverage planned). The snapshot below is from the crate version in the header.

```
cargo llvm-cov test --package hardy-sqlite-storage --lcov --output-path lcov.info
lcov --summary lcov.info
```

```
  lines......: 90.0% (1514 of 1683 lines)
  functions..: 83.1% (374 of 450 functions)
```

The 78 unit tests exercise the writer thread, the checkpoint thread, the readers, migrations, the status encoding and the trait methods that have backend-specific tests. The lines left uncovered are mostly `MetadataStorage` methods exercised only by the generic storage harness (17 tests), which runs in a separate crate and is not captured by `llvm-cov`. The function-coverage figure varies with monomorphisation counting; line coverage is the reliable signal.

## 5. Conclusion

95 tests (17 integration + 78 unit) verify both the `MetadataStorage` trait contract and all backend-specific scenarios (100% of planned scenarios). All trait-level operations pass: CRUD, polling with FIFO ordering, exact-match filtering, peer queue reset, recovery protocol, and fragment handling. Backend-specific tests cover migration logic, tamper detection and the upgrade of an existing store; concurrent writer safety; batched-write isolation, commit failure, a batch that loses its transaction, and the retry of a failure that may clear; the abort when a store thread panics or a checkpoint fails; query-only readers; background checkpoints and the WAL's restart and size limit; the live-row indexes; corrupt data resilience; configuration; waiting queue cache correctness; an unconfirmed sweep and a waiting poll that reach the records behind a page tombstoned since it was marked or queued, and a waiting poll that drops a record no longer waiting; a record that cannot be read failing every call that meets it, with the store left as it was; the upgrade of a v0.2.0 store, and the refusal of a store with a foreign schema history; and the storage of arrival times in UTC.
