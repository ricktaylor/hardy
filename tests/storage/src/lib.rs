use std::sync::Arc;
#[cfg(any(feature = "postgres", feature = "s3"))]
use std::{env::var, thread::spawn, time::Duration};
#[cfg(feature = "postgres")]
use std::{num::NonZeroU32, path::PathBuf};

use bytes::Bytes;
use hardy_bpa::{
    bundle::{self, BundleMetadata, BundleStatus},
    storage::{BundleStorage, MetadataStorage},
    stream::{SendError, Sender},
};
use hardy_bpv7::creation_timestamp::CreationTimestamp;
#[cfg(feature = "postgres")]
use hardy_postgres_storage::PostgresStorage;
#[cfg(feature = "s3")]
use hardy_s3_storage::{Error, S3Storage};
use hardy_sqlite_storage::SqliteStorage;
#[cfg(feature = "postgres")]
use sqlx::{
    AssertSqlSafe, Connection as _,
    postgres::{PgConnectOptions, PgConnection, PgSslMode},
};
#[cfg(any(feature = "postgres", feature = "s3"))]
use tokio::runtime::Builder;
#[cfg(feature = "s3")]
use tokio::time::timeout;
#[cfg(any(feature = "postgres", feature = "s3"))]
use uuid::Uuid;

pub mod bundle_suite;
pub mod fixtures;
pub mod metadata_suite;

/// A `Sender<T>` that collects what it is sent, for the suites to assert on.
pub struct VecSink<T>(std::sync::Mutex<Vec<T>>);

impl<T> VecSink<T> {
    pub fn new() -> Self {
        Self(std::sync::Mutex::new(Vec::new()))
    }

    pub fn into_inner(self) -> Vec<T> {
        self.0.into_inner().unwrap()
    }
}

impl<T> Default for VecSink<T> {
    fn default() -> Self {
        Self::new()
    }
}

#[hardy_bpa::async_trait]
impl<T: Send + Sync + 'static> Sender<T> for VecSink<T> {
    async fn send(&self, item: T) -> Result<(), SendError<T>> {
        self.0.lock().unwrap().push(item);
        Ok(())
    }
}

/// A sink that closes after accepting `cap` items: the consumer-driven
/// termination of the streaming polls, in test form.
pub struct CappedSink<T> {
    items: std::sync::Mutex<Vec<T>>,
    cap: usize,
}

impl<T> CappedSink<T> {
    pub fn new(cap: usize) -> Self {
        Self {
            items: std::sync::Mutex::new(Vec::new()),
            cap,
        }
    }

    pub fn into_inner(self) -> Vec<T> {
        self.items.into_inner().unwrap()
    }
}

#[hardy_bpa::async_trait]
impl<T: Send + Sync + 'static> Sender<T> for CappedSink<T> {
    async fn send(&self, item: T) -> Result<(), SendError<T>> {
        let mut items = self.items.lock().unwrap();
        if items.len() >= self.cap {
            return Err(SendError(item));
        }
        items.push(item);
        Ok(())
    }
}

pub fn memory_meta_setup() -> ((), Arc<dyn MetadataStorage>) {
    (
        (),
        Arc::new(hardy_bpa::storage::MetadataMemStorage::new(None)),
    )
}

pub fn sqlite_meta_setup() -> (tempfile::TempDir, Arc<dyn MetadataStorage>) {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(SqliteStorage::new(Some(dir.path().into()), None, true).unwrap());
    (dir, store)
}

pub fn memory_blob_setup() -> ((), Arc<dyn BundleStorage>) {
    (
        (),
        Arc::new(hardy_bpa::storage::BundleMemStorage::new(None, None)),
    )
}

pub fn localdisk_blob_setup() -> (tempfile::TempDir, Arc<dyn BundleStorage>) {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(hardy_localdisk_storage::LocalDiskStorage::new(
        Some(dir.path().into()),
        None,
        false,
    ));
    (dir, store)
}

/// The default for `TEST_POSTGRES_URL`.
#[cfg(feature = "postgres")]
const DEFAULT_TEST_POSTGRES_URL: &str = "postgresql://hardy:hardy@localhost:5432";

/// Reads `TEST_POSTGRES_URL` (default: `postgresql://hardy:hardy@localhost:5432`),
/// the base URL of the test server **without** a database name.
#[cfg(feature = "postgres")]
pub fn test_postgres_url() -> String {
    var("TEST_POSTGRES_URL").unwrap_or_else(|_| DEFAULT_TEST_POSTGRES_URL.to_string())
}

/// Options for the maintenance database (`postgres`) of the server named by
/// `TEST_POSTGRES_URL`, used to create and drop per-test objects.
#[cfg(feature = "postgres")]
pub fn postgres_maintenance_options() -> PgConnectOptions {
    test_postgres_url()
        .parse::<PgConnectOptions>()
        .expect("invalid TEST_POSTGRES_URL")
        .database("postgres")
}

/// The default for `TEST_POSTGRES_TLS_URL`.
#[cfg(feature = "postgres")]
const DEFAULT_TEST_POSTGRES_TLS_URL: &str = "postgresql://hardy:hardy@localhost:5433";

/// Reads `TEST_POSTGRES_TLS_URL` (default:
/// `postgresql://hardy:hardy@localhost:5433`), the base URL of the test
/// server that accepts TCP connections over TLS only, **without** a
/// database name.
#[cfg(feature = "postgres")]
pub fn test_postgres_tls_url() -> String {
    var("TEST_POSTGRES_TLS_URL").unwrap_or_else(|_| DEFAULT_TEST_POSTGRES_TLS_URL.to_string())
}

/// Reads `TEST_POSTGRES_TLS_ROOT_CERT` (default: `certs/ca.crt` in this
/// crate, where the `postgres-tls` compose service writes it), the CA that
/// signed the TLS test server's certificate.
#[cfg(feature = "postgres")]
pub fn test_postgres_tls_root_cert() -> PathBuf {
    var("TEST_POSTGRES_TLS_ROOT_CERT")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/certs/ca.crt")))
}

/// Options for the maintenance database (`postgres`) of the server named by
/// `TEST_POSTGRES_TLS_URL`, verifying its certificate against
/// [`test_postgres_tls_root_cert`].
#[cfg(feature = "postgres")]
pub fn postgres_tls_maintenance_options() -> PgConnectOptions {
    test_postgres_tls_url()
        .parse::<PgConnectOptions>()
        .expect("invalid TEST_POSTGRES_TLS_URL")
        .database("postgres")
        .ssl_mode(PgSslMode::VerifyFull)
        .ssl_root_cert(test_postgres_tls_root_cert())
}

/// Drops its test database, and its test role if it has one, when dropped,
/// even when the test panics.
///
/// Construct it before creating the objects it names: `DROP ... IF EXISTS`
/// makes cleanup correct whether or not creation got that far.
#[cfg(feature = "postgres")]
pub struct PostgresTestGuard {
    maintenance: PgConnectOptions,
    database: String,
    role: Option<String>,
}

#[cfg(feature = "postgres")]
impl PostgresTestGuard {
    /// A guard for `database`, and for `role` if given, on the server
    /// reached through `maintenance`.
    pub fn new(maintenance: PgConnectOptions, database: String, role: Option<String>) -> Self {
        Self {
            maintenance,
            database,
            role,
        }
    }

    /// Options for the maintenance database the guard cleans up through.
    pub fn maintenance(&self) -> &PgConnectOptions {
        &self.maintenance
    }

    /// Name of the guarded database.
    pub fn database(&self) -> &str {
        &self.database
    }

    /// Name of the guarded role, if any.
    pub fn role(&self) -> Option<&str> {
        self.role.as_deref()
    }

    /// Opens a connection to the maintenance database, panicking with the
    /// server location (never its credentials) on failure.
    pub async fn connect_maintenance(&self) -> PgConnection {
        PgConnection::connect_with(&self.maintenance)
            .await
            .unwrap_or_else(|e| {
                panic!(
                    "connect to postgres ({}:{}/postgres): {e}",
                    self.maintenance.get_host(),
                    self.maintenance.get_port()
                )
            })
    }
}

#[cfg(feature = "postgres")]
impl Drop for PostgresTestGuard {
    fn drop(&mut self) {
        let maintenance = self.maintenance.clone();
        let mut statements = vec![format!(
            "DROP DATABASE IF EXISTS \"{}\" (FORCE)",
            self.database
        )];
        if let Some(role) = &self.role {
            statements.push(format!("DROP ROLE IF EXISTS \"{role}\""));
        }
        let database = self.database.clone();
        // `drop` is synchronous and may run inside a tokio runtime, so the
        // cleanup runs on a thread and runtime of its own. A failure is
        // reported, not raised, and a leaked database or role stays visible.
        let result = spawn(move || {
            let runtime = match Builder::new_current_thread().enable_all().build() {
                Ok(runtime) => runtime,
                Err(e) => {
                    eprintln!("warning: no cleanup runtime for test database {database}: {e}");
                    return;
                }
            };
            runtime.block_on(async move {
                let mut conn = match PgConnection::connect_with(&maintenance).await {
                    Ok(conn) => conn,
                    Err(e) => {
                        eprintln!("warning: cannot connect to drop test database {database}: {e}");
                        return;
                    }
                };
                for statement in statements {
                    if let Err(e) = sqlx::query(AssertSqlSafe(statement.as_str()))
                        .execute(&mut conn)
                        .await
                    {
                        eprintln!("warning: test cleanup `{statement}` failed: {e}");
                    }
                }
                let _ = conn.close().await;
            });
        })
        .join();
        if result.is_err() {
            eprintln!(
                "warning: the cleanup thread for test database {} panicked",
                self.database
            );
        }
    }
}

/// Creates a fresh PostgreSQL database for one test.
///
/// Uses the server named by `TEST_POSTGRES_URL` (see [`test_postgres_url`]).
/// A unique database is created for each call and dropped when the returned
/// guard is dropped.
#[cfg(feature = "postgres")]
pub async fn postgres_meta_setup() -> (PostgresTestGuard, Arc<dyn MetadataStorage>) {
    let base_url = test_postgres_url();
    let guard = PostgresTestGuard::new(
        postgres_maintenance_options(),
        format!("hardy_test_{}", Uuid::new_v4().simple()),
        None,
    );
    let db_name = guard.database();

    // Create the test database via a single connection (not a pool) to avoid
    // exhausting connection slots when many tests run in parallel.
    let mut conn = guard.connect_maintenance().await;
    sqlx::query(AssertSqlSafe(format!("CREATE DATABASE \"{db_name}\"")))
        .execute(&mut conn)
        .await
        .expect("create test database");
    conn.close().await.expect("close maintenance connection");

    let store = Arc::new(
        PostgresStorage::builder()
            .database_url(format!("{base_url}/{db_name}"))
            .max_connections(NonZeroU32::new(5).unwrap())
            .min_connections(1)
            .connect_timeout(Duration::from_secs(10))
            .build(true)
            .await
            .unwrap_or_else(|e| panic!("open test database {db_name}: {e}")),
    );

    (guard, store)
}

/// The S3 tests' bucket, per-test prefix and endpoint.
#[cfg(feature = "s3")]
#[derive(Clone)]
struct S3Target {
    endpoint: Option<String>,
    bucket: String,
    region: Option<String>,
    prefix: String,
}

#[cfg(feature = "s3")]
impl S3Target {
    fn from_env() -> Self {
        let endpoint = var("TEST_S3_ENDPOINT").ok();
        let region = var("AWS_DEFAULT_REGION")
            .or_else(|_| var("AWS_REGION"))
            .ok()
            .or_else(|| endpoint.as_ref().map(|_| "us-east-1".to_string()));
        Self {
            endpoint,
            bucket: var("TEST_S3_BUCKET").unwrap_or_else(|_| "hardy-test".to_string()),
            region,
            prefix: format!("test-{}", Uuid::new_v4().simple()),
        }
    }

    async fn open(&self) -> Result<S3Storage, Error> {
        let mut builder = S3Storage::builder(self.bucket.clone())
            .prefix(self.prefix.clone())
            .force_path_style();
        if let Some(region) = &self.region {
            builder = builder.region(region.clone());
        }
        if let Some(endpoint) = &self.endpoint {
            builder = builder.endpoint_url(endpoint);
        }
        builder.build().await
    }
}

/// Removes the objects under its test prefix when dropped, even when the
/// test panics.
///
/// The cleanup opens a store of its own, on a runtime of its own: a client
/// built on the test's runtime holds connections that only that runtime's
/// reactor can drive, and `drop` blocks that runtime while it waits, so a
/// request on the test's client from here would never complete.
#[cfg(feature = "s3")]
pub struct S3TestGuard {
    target: S3Target,
}

#[cfg(feature = "s3")]
impl Drop for S3TestGuard {
    fn drop(&mut self) {
        let target = self.target.clone();
        // The cleanup's own runtime and store: see the type's docs. A failure
        // is reported, not raised, and a leaked prefix stays visible.
        let result = spawn(move || {
            let runtime = match Builder::new_current_thread().enable_all().build() {
                Ok(runtime) => runtime,
                Err(e) => {
                    eprintln!(
                        "warning: no cleanup runtime for S3 test prefix {}: {e}",
                        target.prefix
                    );
                    return;
                }
            };
            runtime.block_on(async {
                let prefix = &target.prefix;
                let cleanup = async {
                    let store = match target.open().await {
                        Ok(store) => store,
                        Err(e) => {
                            eprintln!(
                                "warning: cannot open S3 test prefix {prefix} to clean it up: {e}"
                            );
                            return;
                        }
                    };
                    let sink = VecSink::new();
                    if let Err(e) = store.recover(&sink).await {
                        eprintln!("warning: failed to list S3 test prefix {prefix}: {e}");
                        return;
                    }
                    for (name, _) in sink.into_inner() {
                        if let Err(e) = store.delete(&name).await {
                            eprintln!(
                                "warning: failed to delete S3 test object {prefix}/{name}: {e}"
                            );
                        }
                    }
                };
                // The timeout only bounds a regression. A cleanup completes in
                // seconds.
                if timeout(Duration::from_secs(60), cleanup).await.is_err() {
                    eprintln!("warning: cleaning up S3 test prefix {prefix} timed out");
                }
            });
        })
        .join();
        if result.is_err() {
            eprintln!(
                "warning: the cleanup thread for S3 test prefix {} panicked",
                self.target.prefix
            );
        }
    }
}

/// Creates an S3 bundle storage backed by a unique key prefix, and the guard
/// that removes the prefix's objects when the test completes.
///
/// Reads:
/// - `TEST_S3_ENDPOINT` (default: `http://localhost:9000`) — MinIO or any
///   S3-compatible endpoint. Leave unset for real AWS.
/// - `TEST_S3_BUCKET` (default: `hardy-test`) — bucket name.
/// - `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY` — credentials.
#[cfg(feature = "s3")]
pub async fn s3_blob_setup() -> (S3TestGuard, Arc<dyn BundleStorage>) {
    let target = S3Target::from_env();
    let store: Arc<dyn BundleStorage> = Arc::new(target.open().await.unwrap_or_else(|e| {
        let endpoint = target.endpoint.as_deref().unwrap_or("(AWS default)");
        panic!(
            "connect to S3/MinIO (bucket={}, endpoint={endpoint}): {e}",
            target.bucket
        )
    }));
    (S3TestGuard { target }, store)
}

/// The `MetadataStorage` suite for one backend. Pass `async` before the
/// setup path for an async setup function.
#[macro_export]
macro_rules! storage_meta_tests {
    ($mod_name:ident, async $setup:path) => {
        $crate::storage_meta_tests!(@tests $mod_name, $setup().await);
    };
    ($mod_name:ident, $setup:path) => {
        $crate::storage_meta_tests!(@tests $mod_name, $setup());
    };
    (@tests $mod_name:ident, $store:expr) => {
        mod $mod_name {
            use super::*;
            $crate::storage_meta_tests!(@test $store,
                meta_01_insert_and_get, meta_15_metadata_roundtrip, meta_02_duplicate_insert,
                meta_03_update_status, meta_04_tombstone, meta_06_poll_waiting_fifo,
                meta_07_poll_expiry, meta_08_poll_pending_limit, meta_09_poll_pending_exact_match,
                meta_10_poll_adu_fragments, meta_11_reset_peer_queue, meta_14_poll_service_waiting,
                meta_16_reset_service_queue, meta_17_unknown_scheme_eids_roundtrip);
        }
    };
    (@test $store:expr, $($name:ident),+) => {
        $(
            #[tokio::test]
            async fn $name() {
                let (_cleanup, store) = $store;
                $crate::metadata_suite::$name(store).await;
            }
        )+
    };
}

/// The `BundleStorage` suite for one backend, as [`storage_meta_tests!`]
/// is for metadata.
#[macro_export]
macro_rules! storage_blob_tests {
    ($mod_name:ident, async $setup:path) => {
        $crate::storage_blob_tests!(@tests $mod_name, $setup().await);
    };
    ($mod_name:ident, $setup:path) => {
        $crate::storage_blob_tests!(@tests $mod_name, $setup());
    };
    (@tests $mod_name:ident, $store:expr) => {
        mod $mod_name {
            use super::*;
            $crate::storage_blob_tests!(@test $store,
                blob_01_save_and_load, blob_02_delete, blob_03_missing_load,
                blob_04_recovery_scan, blob_05_repeatable_load);
        }
    };
    (@test $store:expr, $($name:ident),+) => {
        $(
            #[tokio::test]
            async fn $name() {
                let (_cleanup, store) = $store;
                $crate::bundle_suite::$name(store).await;
            }
        )+
    };
}

/// The recovery protocol's tests (META-05, META-12, META-13), for a
/// persistent backend: a memory backend treats recovery as a no-op, so they
/// could never fail against one. Pass `async` for an async setup function.
#[macro_export]
macro_rules! storage_recovery_tests {
    ($mod_name:ident, async $setup:path) => {
        $crate::storage_recovery_tests!(@tests $mod_name, $setup().await);
    };
    ($mod_name:ident, $setup:path) => {
        $crate::storage_recovery_tests!(@tests $mod_name, $setup());
    };
    (@tests $mod_name:ident, $store:expr) => {
        mod $mod_name {
            use super::*;
            $crate::storage_recovery_tests!(@test $store,
                meta_05_confirm_exists, meta_12_recovery, meta_13_remove_unconfirmed);
        }
    };
    (@test $store:expr, $($name:ident),+) => {
        $(
            #[tokio::test]
            async fn $name() {
                let (_cleanup, store) = $store;
                $crate::metadata_suite::$name(store).await;
            }
        )+
    };
}
