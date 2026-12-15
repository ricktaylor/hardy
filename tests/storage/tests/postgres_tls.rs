//! PG-TLS-01..05 (PLAN-PG-01 §4.2): the PostgreSQL backend connects over TLS
//! to a server that accepts TCP connections over TLS only, the builder's
//! `ssl_mode` and `ssl_root_cert` override the URL, and a connection that
//! cannot be verified, or would be plaintext, is refused.
//!
//! Requires `--features postgres` and the `postgres-tls` compose service.
//! `TEST_POSTGRES_TLS_URL` (default: `postgresql://hardy:hardy@localhost:5433`)
//! names the server, and `TEST_POSTGRES_TLS_ROOT_CERT` (default:
//! `tests/storage/certs/ca.crt`) the CA that signed its certificate.
#![cfg(feature = "postgres")]

use std::{io::ErrorKind, time::Duration};

use hardy_postgres_storage::{Error, PostgresStorage, PostgresStorageBuilder, SslMode};
use sqlx::{AssertSqlSafe, Connection as _, Error as SqlxError};
use storage_tests::{
    PostgresTestGuard, postgres_tls_maintenance_options, test_postgres_tls_root_cert,
    test_postgres_tls_url,
};
use uuid::Uuid;

// PostgreSQL SQLSTATE `invalid_authorization_specification`, which the
// server returns when no `pg_hba.conf` line admits the connection.
const INVALID_AUTHORIZATION_SPECIFICATION: &str = "28000";

// A fresh database on the TLS test server, dropped with the guard.
async fn create_database() -> PostgresTestGuard {
    let guard = PostgresTestGuard::new(
        postgres_tls_maintenance_options(),
        format!("hardy_test_{}", Uuid::new_v4().simple()),
        None,
    );
    let mut conn = guard.connect_maintenance().await;
    sqlx::query(AssertSqlSafe(format!(
        "CREATE DATABASE \"{}\"",
        guard.database()
    )))
    .execute(&mut conn)
    .await
    .expect("create test database");
    conn.close().await.expect("close maintenance connection");
    guard
}

fn builder(database_url: String) -> PostgresStorageBuilder {
    // A regression bound on the connection, not a synchronisation point.
    PostgresStorage::builder()
        .database_url(database_url)
        .connect_timeout(Duration::from_secs(10))
}

fn database_url(guard: &PostgresTestGuard) -> String {
    format!("{}/{}", test_postgres_tls_url(), guard.database())
}

#[tokio::test]
async fn pg_tls_01_require_connects() {
    let guard = create_database().await;

    builder(database_url(&guard))
        .ssl_mode(SslMode::Require)
        .build(true)
        .await
        .expect("connect with ssl_mode require");
}

#[tokio::test]
async fn pg_tls_02_verify_full_with_root_cert_connects() {
    let guard = create_database().await;

    builder(database_url(&guard))
        .ssl_mode(SslMode::VerifyFull)
        .ssl_root_cert(test_postgres_tls_root_cert())
        .build(true)
        .await
        .expect("connect with ssl_mode verify-full and the test CA");
}

#[tokio::test]
async fn pg_tls_03_builder_mode_overrides_url_and_plaintext_is_refused() {
    let guard = create_database().await;

    let result = builder(format!("{}?sslmode=require", database_url(&guard)))
        .ssl_mode(SslMode::Disable)
        .build(true)
        .await;

    match result {
        Err(Error::Sqlx(SqlxError::Database(e))) => {
            assert_eq!(
                e.code().as_deref(),
                Some(INVALID_AUTHORIZATION_SPECIFICATION)
            );
        }
        other => panic!("expected the server to refuse plaintext, got {other:?}"),
    }
}

#[tokio::test]
async fn pg_tls_04_verify_full_without_the_ca_is_refused() {
    let guard = create_database().await;

    let result = builder(database_url(&guard))
        .ssl_mode(SslMode::VerifyFull)
        .build(true)
        .await;

    assert!(
        matches!(result, Err(Error::Sqlx(SqlxError::Tls(_)))),
        "{result:?}"
    );
}

#[tokio::test]
async fn pg_tls_05_missing_root_cert_file_is_an_error() {
    let guard = create_database().await;
    let dir = tempfile::tempdir().unwrap();

    let result = builder(database_url(&guard))
        .ssl_mode(SslMode::VerifyFull)
        .ssl_root_cert(dir.path().join("absent.crt"))
        .build(true)
        .await;

    match result {
        Err(Error::Sqlx(SqlxError::Io(e))) => assert_eq!(e.kind(), ErrorKind::NotFound),
        other => panic!("expected the CA file to be missing, got {other:?}"),
    }
}
