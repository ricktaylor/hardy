use std::sync::Arc;

use bytes::Bytes;
use hardy_bpa::{
    bundle::{self, BundleMetadata, BundleStatus},
    storage::{BundleStorage, MetadataStorage},
    stream::{SendError, Sender},
};
use hardy_bpv7::creation_timestamp::CreationTimestamp;

pub mod bundle_suite;
pub mod fixtures;
pub mod metadata_suite;

// ---------------------------------------------------------------------------
// Test sink: collects items into a Vec for assertions.
// ---------------------------------------------------------------------------

/// A `Sender<T>` implementation that collects items into a `Vec` for
/// the test suites to assert against.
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

// ---------------------------------------------------------------------------
// Backend setup functions
// ---------------------------------------------------------------------------

pub fn memory_meta_setup() -> ((), Arc<dyn MetadataStorage>) {
    (
        (),
        Arc::new(hardy_bpa::storage::MetadataMemStorage::new(None)),
    )
}

pub fn sqlite_meta_setup() -> (tempfile::TempDir, Arc<dyn MetadataStorage>) {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(hardy_sqlite_storage::SqliteStorage::new(
        Some(dir.path().into()),
        None,
        true,
    ));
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

// ---------------------------------------------------------------------------
// PostgreSQL backend setup (feature = "postgres")
// ---------------------------------------------------------------------------
//
// Each call creates a fresh database with a random name so tests are fully
// isolated and can run in parallel. The returned guard drops the database
// when the test completes (even on panic).

#[cfg(feature = "postgres")]
pub struct PostgresTestGuard {
    maintenance_url: String,
    db_name: String,
}

#[cfg(feature = "postgres")]
impl Drop for PostgresTestGuard {
    fn drop(&mut self) {
        let url = self.maintenance_url.clone();
        let db_name = self.db_name.clone();
        // Spawn a dedicated OS thread + runtime so we can run async cleanup
        // from a synchronous Drop context (we may be inside a tokio executor).
        let _ = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("cleanup runtime")
                .block_on(async move {
                    use sqlx::Connection as _;
                    if let Ok(mut conn) = sqlx::postgres::PgConnection::connect(&url).await {
                        let _ = sqlx::query(sqlx::AssertSqlSafe(format!(
                            "DROP DATABASE IF EXISTS \"{db_name}\" (FORCE)"
                        )))
                        .execute(&mut conn)
                        .await;
                        let _ = conn.close().await;
                    }
                });
        })
        .join();
    }
}

/// Creates a fresh PostgreSQL database for one test.
///
/// Reads `TEST_POSTGRES_URL` (default: `postgresql://hardy:hardy@localhost:5432`)
/// — this should be the base URL **without** a database name. A unique database
/// is created for each call and dropped when the returned guard is dropped.
#[cfg(feature = "postgres")]
pub async fn postgres_meta_setup() -> (PostgresTestGuard, Arc<dyn MetadataStorage>) {
    use sqlx::postgres::PgConnectOptions;

    let base_url = std::env::var("TEST_POSTGRES_URL")
        .unwrap_or_else(|_| "postgresql://hardy:hardy@localhost:5432".to_string());

    let base_opts: PgConnectOptions = base_url.parse().expect("invalid TEST_POSTGRES_URL");

    let db_name = format!("hardy_test_{}", uuid::Uuid::new_v4().simple());

    // Create the test database via a single connection (not a pool) to avoid
    // exhausting connection slots when many tests run in parallel.
    {
        use sqlx::Connection as _;
        let mut conn =
            sqlx::postgres::PgConnection::connect_with(&base_opts.clone().database("postgres"))
                .await
                .unwrap_or_else(|e| panic!("connect to postgres ({base_url}/postgres): {e}"));
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE DATABASE \"{db_name}\""
        )))
        .execute(&mut conn)
        .await
        .expect("create test database");
        conn.close().await.expect("close maintenance connection");
    }

    let store = Arc::new(
        hardy_postgres_storage::PostgresStorage::builder()
            .database_url(format!("{base_url}/{db_name}"))
            .max_connections(core::num::NonZeroU32::new(5).unwrap())
            .min_connections(1)
            .connect_timeout(std::time::Duration::from_secs(10))
            .build(true)
            .await
            .unwrap_or_else(|e| panic!("open test database ({base_url}/{db_name}): {e}")),
    );

    (
        PostgresTestGuard {
            maintenance_url: format!("{base_url}/postgres"),
            db_name,
        },
        store,
    )
}

// ---------------------------------------------------------------------------
// S3-compatible backend setup (feature = "s3")
// ---------------------------------------------------------------------------
//
// Each call uses a unique key prefix so tests are isolated within the bucket
// and can run in parallel. Credentials are read from the standard AWS env vars.

/// Creates an S3 bundle storage backed by a unique key prefix.
///
/// Reads:
/// - `TEST_S3_ENDPOINT` (default: `http://localhost:9000`) — MinIO or any
///   S3-compatible endpoint. Leave unset for real AWS.
/// - `TEST_S3_BUCKET` (default: `hardy-test`) — bucket name.
/// - `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY` — credentials.
#[cfg(feature = "s3")]
pub async fn s3_blob_setup() -> ((), Arc<dyn BundleStorage>) {
    let endpoint = std::env::var("TEST_S3_ENDPOINT").ok();
    let bucket = std::env::var("TEST_S3_BUCKET").unwrap_or_else(|_| "hardy-test".to_string());
    let prefix = format!("test-{}", uuid::Uuid::new_v4().simple());

    let region = std::env::var("AWS_DEFAULT_REGION")
        .or_else(|_| std::env::var("AWS_REGION"))
        .ok()
        .or_else(|| endpoint.as_ref().map(|_| "us-east-1".to_string()));

    let mut builder = hardy_s3_storage::S3Storage::builder(bucket.clone())
        .prefix(prefix)
        .force_path_style();
    if let Some(region) = region {
        builder = builder.region(region);
    }
    if let Some(endpoint) = &endpoint {
        builder = builder.endpoint_url(endpoint);
    }
    let store = Arc::new(builder.build().await.unwrap_or_else(|e| {
        let endpoint = endpoint.as_deref().unwrap_or("(AWS default)");
        panic!("connect to S3/MinIO (bucket={bucket}, endpoint={endpoint}): {e}")
    }));
    ((), store)
}

// ---------------------------------------------------------------------------
// Test generation macros
// ---------------------------------------------------------------------------

#[macro_export]
macro_rules! storage_meta_tests {
    ($mod_name:ident, $setup:path) => {
        mod $mod_name {
            use super::*;

            macro_rules! meta_test {
                ($name:ident) => {
                    #[tokio::test]
                    async fn $name() {
                        let (_cleanup, store) = $setup();
                        storage_tests::metadata_suite::$name(store).await;
                    }
                };
            }

            meta_test!(meta_01_insert_and_get);
            meta_test!(meta_15_metadata_roundtrip);
            meta_test!(meta_02_duplicate_insert);
            meta_test!(meta_03_update_status);
            meta_test!(meta_04_tombstone);
            meta_test!(meta_06_poll_waiting_fifo);
            meta_test!(meta_07_poll_expiry);
            meta_test!(meta_08_poll_pending_limit);
            meta_test!(meta_09_poll_pending_exact_match);
            meta_test!(meta_10_poll_adu_fragments);
            meta_test!(meta_11_reset_peer_queue);
            meta_test!(meta_14_poll_service_waiting);
            meta_test!(meta_16_reset_service_queue);
            meta_test!(meta_12_recovery);
        }
    };
}

#[macro_export]
macro_rules! storage_blob_tests {
    ($mod_name:ident, $setup:path) => {
        mod $mod_name {
            use super::*;

            macro_rules! blob_test {
                ($name:ident) => {
                    #[tokio::test]
                    async fn $name() {
                        let (_cleanup, store) = $setup();
                        storage_tests::bundle_suite::$name(store).await;
                    }
                };
            }

            blob_test!(blob_01_save_and_load);
            blob_test!(blob_02_delete);
            blob_test!(blob_03_missing_load);
            blob_test!(blob_04_recovery_scan);
            blob_test!(blob_05_repeatable_load);
        }
    };
}

/// Like [`storage_meta_tests!`] but for async setup functions (e.g. postgres).
#[macro_export]
macro_rules! storage_meta_tests_async {
    ($mod_name:ident, $setup:path) => {
        mod $mod_name {
            use super::*;

            macro_rules! meta_test {
                ($name:ident) => {
                    #[tokio::test]
                    async fn $name() {
                        let (_cleanup, store) = $setup().await;
                        storage_tests::metadata_suite::$name(store).await;
                    }
                };
            }

            meta_test!(meta_01_insert_and_get);
            meta_test!(meta_15_metadata_roundtrip);
            meta_test!(meta_02_duplicate_insert);
            meta_test!(meta_03_update_status);
            meta_test!(meta_04_tombstone);
            meta_test!(meta_06_poll_waiting_fifo);
            meta_test!(meta_07_poll_expiry);
            meta_test!(meta_08_poll_pending_limit);
            meta_test!(meta_09_poll_pending_exact_match);
            meta_test!(meta_10_poll_adu_fragments);
            meta_test!(meta_11_reset_peer_queue);
            meta_test!(meta_14_poll_service_waiting);
            meta_test!(meta_16_reset_service_queue);
            meta_test!(meta_12_recovery);
        }
    };
}

/// The recovery protocol's tests, for a persistent backend: a memory backend
/// treats recovery as a no-op, so they could never fail against one.
#[macro_export]
macro_rules! storage_recovery_tests {
    ($mod_name:ident, $setup:path) => {
        mod $mod_name {
            use super::*;

            macro_rules! meta_test {
                ($name:ident) => {
                    #[tokio::test]
                    async fn $name() {
                        let (_cleanup, store) = $setup();
                        storage_tests::metadata_suite::$name(store).await;
                    }
                };
            }

            meta_test!(meta_05_confirm_exists);
            meta_test!(meta_13_remove_unconfirmed);
        }
    };
}

/// Like [`storage_recovery_tests!`] but for async setup functions (e.g.
/// postgres).
#[macro_export]
macro_rules! storage_recovery_tests_async {
    ($mod_name:ident, $setup:path) => {
        mod $mod_name {
            use super::*;

            macro_rules! meta_test {
                ($name:ident) => {
                    #[tokio::test]
                    async fn $name() {
                        let (_cleanup, store) = $setup().await;
                        storage_tests::metadata_suite::$name(store).await;
                    }
                };
            }

            meta_test!(meta_05_confirm_exists);
            meta_test!(meta_13_remove_unconfirmed);
        }
    };
}

/// Like [`storage_blob_tests!`] but for async setup functions (e.g. s3).
#[macro_export]
macro_rules! storage_blob_tests_async {
    ($mod_name:ident, $setup:path) => {
        mod $mod_name {
            use super::*;

            macro_rules! blob_test {
                ($name:ident) => {
                    #[tokio::test]
                    async fn $name() {
                        let (_cleanup, store) = $setup().await;
                        storage_tests::bundle_suite::$name(store).await;
                    }
                };
            }

            blob_test!(blob_01_save_and_load);
            blob_test!(blob_02_delete);
            blob_test!(blob_03_missing_load);
            blob_test!(blob_04_recovery_scan);
            blob_test!(blob_05_repeatable_load);
        }
    };
}
