# storage-tests

Generic integration harness for Hardy storage backends.

Part of the [Hardy](https://github.com/ricktaylor/hardy) DTN Bundle Protocol implementation.
Runs the same suite of `MetadataStorage` and `BundleStorage` trait tests against every
backend, ensuring uniform contract compliance. Backend-specific tests live in each
backend's own crate.

## Backends

| Backend | Type | Feature flag | Infrastructure |
|---------|------|-------------|----------------|
| Memory | Metadata + Bundle | *(default)* | None |
| SQLite | Metadata | *(default)* | None |
| Local disk | Bundle | *(default)* | None |
| PostgreSQL | Metadata | `postgres` | PostgreSQL 13+ |
| S3-compatible | Bundle | `s3` | RustFS or AWS S3 |

## Running

### Default backends (no setup)

```sh
cargo test -p storage-tests
```

### PostgreSQL

Start PostgreSQL:

```sh
docker compose -f tests/storage/compose.storage-tests.yml up -d --wait postgres postgres-tls
```

`TEST_POSTGRES_URL` must point to the server without a database name, over TCP rather than a Unix socket. Each test creates and drops its own isolated database automatically. The libpq environment variable tests (`tests/postgres_libpq_env.rs`) also create and drop their own role, so this role must be allowed to create roles, and the server must use password authentication.

The TLS tests (`tests/postgres_tls.rs`) run against `postgres-tls`, a second server that accepts TCP connections over TLS only. On start it generates a CA and a server certificate for `localhost` into `tests/storage/certs/` (gitignored, valid for 30 days and regenerated when within a day of expiry). `TEST_POSTGRES_TLS_URL` (default `postgresql://hardy:hardy@localhost:5433`) names the server and `TEST_POSTGRES_TLS_ROOT_CERT` (default `tests/storage/certs/ca.crt`) its CA.

```sh
TEST_POSTGRES_URL=postgresql://hardy:hardy@localhost:5432 \
  cargo test -p storage-tests --features postgres
```

### S3 / RustFS

Start RustFS and create the test bucket:

```sh
docker compose -f tests/storage/compose.storage-tests.yml up -d --wait
docker compose -f tests/storage/compose.storage-tests.yml run --rm rustfs-init
```

AWS credentials are read from the standard environment variables. Each test uses a unique key prefix within the `hardy-test` bucket for isolation.

```sh
TEST_S3_ENDPOINT=http://localhost:9000 \
AWS_ACCESS_KEY_ID=rustfsadmin \
AWS_SECRET_ACCESS_KEY=rustfsadmin \
  cargo test -p storage-tests --features s3
```

### All backends

```sh
docker compose -f tests/storage/compose.storage-tests.yml up -d --wait
docker compose -f tests/storage/compose.storage-tests.yml run --rm rustfs-init

TEST_POSTGRES_URL=postgresql://hardy:hardy@localhost:5432 \
TEST_S3_ENDPOINT=http://localhost:9000 \
AWS_ACCESS_KEY_ID=rustfsadmin \
AWS_SECRET_ACCESS_KEY=rustfsadmin \
  cargo test -p storage-tests --features postgres,s3
```

## Adding a new backend

1. Add the crate dependency (optionally feature-gated) to `Cargo.toml`.
2. Add a setup function in `src/lib.rs` returning `(Guard, Arc<dyn MetadataStorage>)` or `(Guard, Arc<dyn BundleStorage>)`.
3. Register it in `tests/storage_harness.rs` using `storage_meta_tests!` / `storage_blob_tests!`, with `async` before the setup path for an async setup function (`storage_meta_tests!(postgres, async storage_tests::postgres_meta_setup)`).
4. If the backend is persistent, also register it with `storage_recovery_tests!` (`async` before the setup path for an async setup). Its tests (META-05, META-12, META-13) only apply to persistent backends.

## Documentation

- [Test Plan](docs/test_plan.md)
- [Test Coverage](docs/test_coverage_report.md)

## Licence

Apache 2.0 -- see [LICENSE](../../LICENSE)
