# Test Plan: PostgreSQL Metadata Storage

| Document Info | Details |
| :--- | :--- |
| **Functional Area** | Persistence Layer (PostgreSQL Backend) |
| **Module** | `postgres-storage` |
| **Implements** | `hardy_bpa::storage::MetadataStorage` |
| **Requirements Ref** | [REQ-8](../../docs/requirements.md#req-8-support-for-postgresql-for-bundle-metadata-storage), Part 4 ref 8.1, 8.2 |
| **Parent Plan** | [`PLAN-STORE-01`](../../tests/storage/docs/test_plan.md) |
| **Test Suite ID** | PLAN-PG-01 |
| **Version** | 1.0 |

## 1. Introduction

This document defines the backend-specific tests for the `postgres-storage` crate. This crate provides a persistent implementation of the `MetadataStorage` trait using PostgreSQL, enabling shared metadata storage across multiple BPA instances.

Trait-level contract testing (CRUD, polling, ordering, state transitions, recovery) is covered by the generic storage harness — see [`PLAN-STORE-01`](../../tests/storage/docs/test_plan.md) §4 for test scenarios and §6 for the coverage boundary. This plan covers only what falls outside that boundary.

## 2. Requirements Mapping

| Ref | Description | Verified By |
| :--- | :--- | :--- |
| **8.1** | Store additional metadata in a remote PostgreSQL database instance | [`PLAN-STORE-01`](../../tests/storage/docs/test_plan.md) Suite A–C (META-01..16) |
| **8.2** | Restart the system and recover state from a remote PostgreSQL instance | [`PLAN-STORE-01`](../../tests/storage/docs/test_plan.md) META-05, META-12, META-13 |

## 3. Generic Harness Coverage

This backend is registered in the storage harness with `storage_meta_tests_async!(postgres, ...)` plus a dedicated `meta_05_confirm_exists` recovery test. The following suites run against PostgreSQL:

- Suite A: Basic CRUD Operations (META-01..04, META-15)
- Suite B: Polling & Ordering (META-06..10, META-14)
- Suite C: State Transitions & Bulk Ops (META-05, META-11..13, META-16)

Requires `--features postgres` and a running PostgreSQL instance (default: `postgresql://hardy:hardy@localhost:5432`).

## 4. Backend-Specific Test Rationale

No unit tests are planned for this crate. The `MetadataStorage` trait contract is fully verified by the generic harness against a real PostgreSQL instance (17 tests, feature-gated behind `--features postgres`). The backend-specific scenarios listed below are inherently integration concerns — connection pooling, migration, concurrent access, and connection failure all depend on a live database and are effectively testing `sqlx` and PostgreSQL behaviour rather than Hardy code. Adding crate-level unit tests would duplicate the harness coverage or test third-party library semantics.

If backend-specific integration tests are needed in future (e.g. for schema upgrade verification across releases), they should be added to the storage harness as new feature-gated tests, reusing the existing per-test database isolation infrastructure.

### 4.1 Connection Configuration from libpq Environment Variables

The user documentation states that connection parameters omitted from the database URL are taken from the standard libpq environment variables, and that parameters in the URL take precedence. These tests pin that documented behaviour, so a change to how the backend builds its connection options cannot silently drop it. They live in `tests/storage/tests/postgres_libpq_env.rs`, a separate test binary because they set process environment variables, and each runs against its own role (with a password containing URI-reserved characters) and database.

| Test ID | Scenario | Expected Result |
| :--- | :--- | :--- |
| **PG-ENV-01** | URL `postgres://`; `PGHOST`, `PGPORT`, `PGUSER`, `PGPASSWORD`, `PGDATABASE` set. | `build()` connects and applies migrations. |
| **PG-ENV-02** | URL names host, port and database; `PGUSER`, `PGPASSWORD` set. | `build()` connects and applies migrations. |
| **PG-ENV-03** | URL names the role with a wrong password; `PGPASSWORD` holds the right one. | `build()` fails with SQLSTATE `28P01` (`invalid_password`). |

The tests need a PostgreSQL instance with password authentication; `TEST_POSTGRES_URL` must name a role allowed to create roles and databases.

## 5. Execution

```sh
# Generic harness (covers trait contract) and PG-ENV-01..03 — requires running PostgreSQL
TEST_POSTGRES_URL=postgresql://hardy:hardy@localhost:5432 \
  cargo test -p storage-tests --features postgres
```
