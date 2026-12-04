# S3 Storage Test Coverage Report

| Document Info | Details |
| :--- | :--- |
| **Module** | `hardy-s3-storage` |
| **Crate version** | `0.2.0` |
| **Standard** | — |
| **Test Plans** | [`PLAN-S3-01`](test_plan.md), [`PLAN-STORE-01`](../../tests/storage/docs/test_plan.md) |

## 1. LLR Coverage Summary (Requirements Verification Matrix)

The `BundleStorage` trait contract is verified by the shared storage harness (5 tests, all pass when an S3-compatible endpoint is available). Recovery requirements are satisfied by the harness test exercising `BundleStorage::recover()` (BLOB-04), with the BPA's `storage/recover.rs` orchestrating trait methods during restart.

| Part 4 Ref | Requirement | Result | Verified By |
| :--- | :--- | :--- | :--- |
| 9.1 | Bundle storage | **Pass** | BLOB-01..05 ([`PLAN-STORE-01`](../../tests/storage/docs/test_plan.md) §5) |
| **9.1.1** | Configurable location/credentials | **Pass** | Harness setup ([`PLAN-S3-01`](test_plan.md) §5) — every run supplies the endpoint and credentials via configuration; CI runs against RustFS |
| **9.1.2** | Withdrawn in requirements 1.3 (capacity moves to the BPA, LLR 7.3.7) | — | — |
| **9.1.4** | Common S3 APIs | **Pass** | By design (`aws-sdk-s3`) |
| 9.2 | Recovery after restart | **Pass** | BLOB-04 (recovery scan) |

## 2. Test Inventory

### Generic harness tests (via `tests/storage/`)

4 integration tests run against S3/MinIO via `storage_blob_tests!(s3, async ...)`. See [`PLAN-STORE-01`](../../tests/storage/docs/test_plan.md) §3.5 for registration details and §5 for test scenarios.

Each test uses a unique key prefix (`test-{uuid}`) for isolation within the shared bucket. All 4 pass. No failures or skips.

### Configuration tests (`tests/config.rs`)

4 tests of the builder's bounds, through the public API: `multipart_threshold_holds_the_s3_bound`, `part_size_holds_the_s3_bounds`, `empty_bucket_is_refused`, `threshold_below_part_size_is_refused`.

No further unit tests are planned — backend-specific scenarios would test `aws-sdk-s3` behaviour rather than Hardy code. See [`PLAN-S3-01` §4](test_plan.md) for rationale.

## 3. Coverage vs Plan

Coverage is measured against [`PLAN-S3-01`](test_plan.md) and [`PLAN-STORE-01`](../../tests/storage/docs/test_plan.md) (trait contract).

| Source | Scope | Planned | Implemented | Status |
| :--- | :--- | :--- | :--- | :--- |
| `PLAN-STORE-01` Suite D (BLOB-01..05) | BundleStorage trait contract | 5 | 5 | Complete |
| **Total** | | **5** | **5** | **100%** |

## 4. Line Coverage

Line coverage is not measurable for this crate. All verification runs through the external `tests/storage/` harness, and tests additionally require a running S3-compatible endpoint, so coverage instrumentation is not practical in CI.

## 5. Conclusion

4 integration tests verify the full `BundleStorage` trait contract through the shared storage harness (100% of planned scenarios). All payload operations (save, load, delete, recovery scan) pass against a real S3-compatible endpoint with per-test prefix isolation. No backend-specific unit tests are planned — see [`PLAN-S3-01` §4](test_plan.md) for rationale.
