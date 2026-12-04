# Test Plan: S3 Bundle Storage

| Document Info | Details |
| :--- | :--- |
| **Functional Area** | Persistence Layer (S3 Backend) |
| **Module** | `s3-storage` |
| **Implements** | `hardy_bpa::storage::BundleStorage` |
| **Requirements Ref** | [REQ-9](../../docs/requirements.md#req-9-support-for-amazon-s3-storage-for-bundle-storage), Part 4 ref 9.1, 9.2, [LLR 9.1.x](../../docs/requirements.md#s3-storage-91) |
| **Parent Plan** | [`PLAN-STORE-01`](../../tests/storage/docs/test_plan.md) |
| **Test Suite ID** | PLAN-S3-01 |
| **Version** | 1.0 |

## 1. Introduction

This document defines the backend-specific tests for the `s3-storage` crate. This crate provides a persistent implementation of the `BundleStorage` trait using the Amazon S3 API, storing each bundle as a separate object.

Trait-level contract testing (save, load, delete, recovery scan) is covered by the generic storage harness — see [`PLAN-STORE-01`](../../tests/storage/docs/test_plan.md) §5 for test scenarios and §6 for the coverage boundary. This plan covers only what falls outside that boundary.

## 2. Requirements Mapping

| Ref | Description | Verified By |
| :--- | :--- | :--- |
| **9.1** | Store bundles on a remote system supporting the Amazon S3 API | [`PLAN-STORE-01`](../../tests/storage/docs/test_plan.md) Suite D (BLOB-01..05) |
| **9.1.1** | Configurable location and access credentials for the S3 instance | Harness setup (§5) — every run supplies the endpoint and credentials via configuration (`TEST_S3_ENDPOINT`, `AWS_ACCESS_KEY_ID`/`AWS_SECRET_ACCESS_KEY`); CI runs against RustFS |
| **9.1.2** | Withdrawn in requirements 1.3 (capacity moves to the BPA, LLR 7.3.7) | — |
| **9.1.4** | Use common S3 APIs, avoiding provider-specific extensions | By design (`aws-sdk-s3`) |
| **9.2** | Restart the system and recover state from S3 | [`PLAN-STORE-01`](../../tests/storage/docs/test_plan.md) BLOB-04 |

## 3. Generic Harness Coverage

This backend is registered in the storage harness with `storage_blob_tests!(s3, async ...)`. The following suite runs against S3:

- Suite D: Payload Operations (BLOB-01..05)

Requires `--features s3` and a running S3-compatible endpoint (default: RustFS at `http://localhost:9000`, bucket `hardy-test`).

## 4. Backend-Specific Test Rationale

The builder's configuration bounds (an empty bucket, the part size and multipart threshold limits, a threshold below the part size) have four tests in `tests/config.rs`. No further unit tests are planned for this crate. The `BundleStorage` trait contract is fully verified by the generic harness against a real S3-compatible endpoint (5 tests, feature-gated behind `--features s3`). The backend-specific scenarios listed below all require a live S3/MinIO service and are effectively testing `aws-sdk-s3` behaviour rather than Hardy code. Adding crate-level unit tests would duplicate the harness coverage or test third-party SDK semantics.

If backend-specific integration tests are needed in future (e.g. for multipart upload verification), they should be added to the storage harness as new feature-gated tests, reusing the existing per-test prefix isolation infrastructure.

## 5. Execution

```sh
# Generic harness (covers trait contract — requires running S3/RustFS)
TEST_S3_ENDPOINT=http://localhost:9000 \
AWS_ACCESS_KEY_ID=rustfsadmin \
AWS_SECRET_ACCESS_KEY=rustfsadmin \
  cargo test -p storage-tests --features s3
```
