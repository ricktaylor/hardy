# Test Plan: PostgreSQL Metadata Storage

| Document Info | Details |
| :--- | :--- |
| **Functional Area** | Persistence Layer (PostgreSQL Backend) |
| **Module** | `postgres-storage` |
| **Implements** | `hardy_bpa::storage::MetadataStorage` |
| **Requirements Ref** | [REQ-8](../../docs/requirements.md#req-8-support-for-postgresql-for-bundle-metadata-storage), Part 4 ref 8.1, 8.2 |
| **Parent Plan** | [`PLAN-STORE-01`](../../tests/storage/docs/test_plan.md) |
| **Test Suite ID** | PLAN-PG-01 |
| **Version** | 1.1 |

## 1. Introduction

This document defines the backend-specific tests for the `postgres-storage` crate. This crate provides a persistent implementation of the `MetadataStorage` trait using PostgreSQL, enabling shared metadata storage across multiple BPA instances.

Trait-level contract testing (CRUD, polling, ordering, state transitions, recovery) is covered by the generic storage harness — see [`PLAN-STORE-01`](../../tests/storage/docs/test_plan.md) §4 for test scenarios and §6 for the coverage boundary. This plan covers only what falls outside that boundary.

## 2. Requirements Mapping

| Ref | Description | Verified By |
| :--- | :--- | :--- |
| **8.1** | Store additional metadata in a remote PostgreSQL database instance | [`PLAN-STORE-01`](../../tests/storage/docs/test_plan.md) Suite A–C (META-01..17) |
| **8.2** | Restart the system and recover state from a remote PostgreSQL instance | [`PLAN-STORE-01`](../../tests/storage/docs/test_plan.md) META-05, META-12, META-13 |

## 3. Generic Harness Coverage

This backend is registered in the storage harness with `storage_meta_tests!(postgres, async ...)` and `storage_recovery_tests!`, which runs the recovery tests META-05, META-12 and META-13. The following suites run against PostgreSQL:

- Suite A: Basic CRUD Operations (META-01..04, META-15)
- Suite B: Polling & Ordering (META-06..10, META-14)
- Suite C: State Transitions & Bulk Ops (META-05, META-11..13, META-16)

Requires `--features postgres` and a running PostgreSQL instance (default: `postgresql://hardy:hardy@localhost:5432`).

## 4. Backend-Specific Test Rationale

The `MetadataStorage` trait contract is fully verified by the generic harness against a real PostgreSQL instance (17 tests, feature-gated behind `--features postgres`). The backend-specific scenarios listed below are inherently integration concerns — connection pooling, migration, concurrent access, and connection failure all depend on a live database and are effectively testing `sqlx` and PostgreSQL behaviour rather than Hardy code. Adding crate-level unit tests for them would duplicate the harness coverage or test third-party library semantics.

The status codec and the record decoder need no database, so their decoding has unit tests:

| Test ID | Scenario | Source | Procedure | Expected Result |
| :--- | :--- | :--- | :--- | :--- |
| **PG-01** | **Status round trip** | `status.rs` | Encode every status as columns and decode them. | Each status decodes to itself. |
| **PG-02** | **Status that does not decode** | `status.rs` | Decode, as record 7: a status missing a column, a column out of range, a negative sequence number, and an EID that does not parse. | Each fails with an error naming record 7 and the column, and its `Debug` reads as its `Display`. |
| **PG-03** | **Stored bundle that does not decode** | `storage.rs` | Decode bytes that are not a stored bundle, as record 7. | Fails with an error naming record 7 and the decode error, and its `Debug` reads as its `Display`. |

§4.1 adds integration tests for one behaviour that does need a database and is Hardy's rather than `sqlx`'s: the backend passes its database URL to `sqlx` unchanged, and operators rely on that handoff. PG-ENV-01, PG-ENV-02 and PG-ENV-04 pin Hardy's contract that the URL reaches `sqlx` unmodified and the libpq environment is honoured; PG-ENV-03 pins `sqlx`'s own merge order, which the user documentation states, and is kept because it is cheap.

If backend-specific integration tests are needed in future (e.g. for schema upgrade verification across releases), they should be added to the storage harness as new feature-gated tests, reusing the existing per-test database isolation infrastructure.

### 4.1 Connection Configuration from libpq Environment Variables

The user documentation states that the database URL is passed to `sqlx` unchanged, that connection parameters omitted from it are taken from the libpq environment variables, and that parameters in the URL take precedence. These tests pin that documented behaviour, so a change to how the backend builds its connection options cannot silently drop it. They live in `tests/storage/tests/postgres_libpq_env.rs`, a separate test binary because they set process environment variables, and each runs against its own role (with a password containing URI-reserved characters) and database.

| Test ID | Scenario | Expected Result |
| :--- | :--- | :--- |
| **PG-ENV-01** | URL `postgres://`; `PGHOST`, `PGPORT`, `PGUSER`, `PGPASSWORD`, `PGDATABASE` set. | `build()` connects and applies migrations. |
| **PG-ENV-02** | URL names host, port and database; `PGUSER`, `PGPASSWORD` set. | `build()` connects and applies migrations. |
| **PG-ENV-03** | URL names the role with a wrong password; `PGPASSWORD` holds the right one. | `build()` fails with SQLSTATE `28P01` (`invalid_password`). |
| **PG-ENV-04** | No libpq variables set; URL names everything, with the role's password percent-encoded. | `build()` connects and applies migrations. |

The tests need a PostgreSQL instance with password authentication; `TEST_POSTGRES_URL` must be a TCP URL naming a role allowed to create roles and databases.

## 5. Execution

```sh
# Status codec unit tests
cargo test -p hardy-postgres-storage

# Generic harness (covers trait contract) and PG-ENV-01..04 — requires running PostgreSQL
TEST_POSTGRES_URL=postgresql://hardy:hardy@localhost:5432 \
  cargo test -p storage-tests --features postgres
```
