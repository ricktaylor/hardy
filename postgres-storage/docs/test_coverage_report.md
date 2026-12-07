# PostgreSQL Storage Test Coverage Report

| Document Info | Details |
| :--- | :--- |
| **Module** | `hardy-postgres-storage` |
| **Crate version** | `0.2.0` |
| **Standard** | — |
| **Test Plans** | [`PLAN-PG-01`](test_plan.md), [`PLAN-STORE-01`](../../tests/storage/docs/test_plan.md) |

## 1. LLR Coverage Summary (Requirements Verification Matrix)

The `MetadataStorage` trait contract is verified by the shared storage harness (17 tests, all pass when a PostgreSQL instance is available). Recovery is verified end to end: the harness checks that `MetadataStorage::start_recovery()` leaves every record unchanged and marks it once (META-12), that `confirm_exists()` returns a marked record (META-05), and that `remove_unconfirmed()` reports and removes only the records nobody confirmed, with their stored status (META-13). The BPA's `storage/recover.rs` orchestrates these trait methods during restart.

| Part 4 Ref | Requirement | Result | Verified By |
| :--- | :--- | :--- | :--- |
| 8.1 | Metadata storage | **Pass** | META-01..17 ([`PLAN-STORE-01`](../../tests/storage/docs/test_plan.md) §4) |
| 8.2 | Recovery after restart | **Pass** | META-05 (confirm_exists) + META-12 (start_recovery) + META-13 (remove_unconfirmed) |

## 2. Test Inventory

### Generic harness tests (via `tests/storage/`)

17 integration tests run against PostgreSQL: 14 via `storage_meta_tests!(postgres, async ...)` and the three recovery tests (META-05, META-12, META-13) via `storage_recovery_tests!`. See [`PLAN-STORE-01`](../../tests/storage/docs/test_plan.md) §3.2 for registration details and §4 for test scenarios.

Each test creates an isolated database with a random name (`hardy_test_{uuid}`) and drops it on completion. All 17 pass. No failures or skips.

### Backend-specific tests

Three unit tests cover the decoding, which needs no database: `every_status_round_trips` (PG-01); `a_status_that_does_not_decode_names_the_record_and_the_column` (PG-02), which decodes four statuses that don't and expects each error to name the record and the column; and `a_stored_bundle_that_does_not_decode_names_its_record` (PG-03). Other backend-specific scenarios would test `sqlx`/PostgreSQL behaviour rather than Hardy code, with the exception of the URL handoff to `sqlx` below; see [`PLAN-PG-01` §4](test_plan.md).

4 integration tests (PG-ENV-01..04, [`PLAN-PG-01` §4.1](test_plan.md)) in `tests/storage/tests/postgres_libpq_env.rs` pin the documented connection configuration from libpq environment variables, the URL's precedence over them, and the percent-decoding of a URL password. All 4 pass.

## 3. Coverage vs Plan

Coverage is measured against [`PLAN-PG-01`](test_plan.md) and [`PLAN-STORE-01`](../../tests/storage/docs/test_plan.md) (trait contract).

| Source | Scope | Planned | Implemented | Status |
| :--- | :--- | :--- | :--- | :--- |
| `PLAN-STORE-01` Suite A (META-01..04, 15, 17) | CRUD & tombstone semantics | 6 | 6 | Complete |
| `PLAN-STORE-01` Suite B (META-06..10, 14) | Polling & ordering | 6 | 6 | Complete |
| `PLAN-STORE-01` Suite C (META-05, 11..13, 16) | State transitions & bulk ops | 5 | 5 | Complete |
| `PLAN-PG-01` §4 (PG-01..03) | Status codec and record decoder | 3 | 3 | Complete (3 tests) |
| `PLAN-PG-01` §4.1 (PG-ENV-01..04) | Connection configuration from libpq environment variables | 4 | 4 | Complete |
| **Total** | | **24** | **24** | **100%** |

## 4. Line Coverage

Line coverage is not measured for this crate. Apart from the three decoding unit tests, verification runs through the external `tests/storage/` harness against a running PostgreSQL instance, so coverage instrumentation is not practical in CI.

## 5. Conclusion

17 integration tests verify the full `MetadataStorage` trait contract through the shared storage harness (100% of planned scenarios). All CRUD, polling, recovery, and state transition operations pass against a real PostgreSQL instance with per-test database isolation. Three unit tests cover the status codec and the record decoder (PG-01..03), and 4 further integration tests (PG-ENV-01..04) verify connection configuration from libpq environment variables; other backend-specific scenarios would test `sqlx` and PostgreSQL rather than Hardy code (see [`PLAN-PG-01` §4](test_plan.md)).
