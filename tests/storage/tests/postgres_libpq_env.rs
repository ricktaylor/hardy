//! PG-ENV-01..04 (PLAN-PG-01 §4.1): the PostgreSQL backend passes its database
//! URL to `sqlx` unchanged, so connection parameters omitted from the URL are
//! taken from the libpq environment variables, parameters present in the URL
//! take precedence, and a percent-encoded URL password is decoded once.
//!
//! This is its own test binary because the tests set process environment
//! variables: no other test runs in this process, and `#[serial]` orders the
//! tests in it.
//!
//! Requires `--features postgres` and a running PostgreSQL instance with
//! password authentication. `TEST_POSTGRES_URL` (default:
//! `postgresql://hardy:hardy@localhost:5432`) must be a TCP URL naming a role
//! allowed to create roles and databases.
#![cfg(feature = "postgres")]

use std::{env, ffi::OsString};

use hardy_postgres_storage::{Error, PostgresStorage};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serial_test::serial;
use sqlx::{AssertSqlSafe, Connection, Error as SqlxError};
use storage_tests::{PostgresTestGuard, postgres_maintenance_options};
use uuid::Uuid;

/// Every libpq variable `sqlx` reads: each test clears them all so the ambient
/// environment cannot leak into the connection under test.
const LIBPQ_VARS: &[&str] = &[
    "PGHOST",
    "PGHOSTADDR",
    "PGPORT",
    "PGUSER",
    "PGPASSWORD",
    "PGPASSFILE",
    "PGDATABASE",
    "PGSSLMODE",
    "PGSSLROOTCERT",
    "PGSSLCERT",
    "PGSSLKEY",
    "PGAPPNAME",
    "PGOPTIONS",
];

/// PostgreSQL SQLSTATE `invalid_password`.
const INVALID_PASSWORD: &str = "28P01";

/// Sets the libpq environment for one test and restores the previous values
/// on drop.
///
/// Declare it after the [`TestDatabase`] it uses, so that it drops first; see
/// the SAFETY comment in [`LibpqEnv::set`].
struct LibpqEnv {
    saved: Vec<(&'static str, Option<OsString>)>,
}

impl LibpqEnv {
    fn set(vars: &[(&str, &str)]) -> Self {
        let saved = LIBPQ_VARS
            .iter()
            .map(|&name| (name, env::var_os(name)))
            .collect();
        // SAFETY: the only readers of the environment are sqlx, on this
        // thread and on the DNS blocking thread it awaits, both strictly
        // between this call and the guard's drop; and the cleanup thread of
        // `PostgresTestGuard`, which the `TestDatabase` being declared before
        // the `LibpqEnv` starts only after the drop has restored the
        // environment. `#[serial]` keeps the other tests in this binary out.
        unsafe {
            for name in LIBPQ_VARS {
                env::remove_var(name);
            }
            for (name, value) in vars {
                env::set_var(name, value);
            }
        }
        Self { saved }
    }
}

impl Drop for LibpqEnv {
    fn drop(&mut self) {
        // SAFETY: as in `LibpqEnv::set`; this drop is the end of that window.
        unsafe {
            for (name, value) in &self.saved {
                match value {
                    Some(value) => env::set_var(name, value),
                    None => env::remove_var(name),
                }
            }
        }
    }
}

/// A fresh database owned by a fresh login role whose password contains
/// URI-reserved characters. Both are dropped on drop, even if the test
/// panics.
struct TestDatabase {
    guard: PostgresTestGuard,
    password: String,
}

impl TestDatabase {
    async fn create() -> Self {
        let maintenance = postgres_maintenance_options();
        assert!(
            maintenance.get_socket().is_none(),
            "the libpq env tests need a TCP TEST_POSTGRES_URL"
        );

        let id = Uuid::new_v4().simple();
        // The guard exists before the role and database do, so a failure
        // part-way through setup still cleans up what was created.
        let guard = PostgresTestGuard::new(
            maintenance,
            format!("hardy_test_{id}"),
            Some(format!("hardy_test_role_{id}")),
        );
        // A random part plus every character that needs escaping in a URL
        // userinfo, and a quote to exercise `sql_literal`.
        let password = format!("{}@:/%?#&= '\"", Uuid::new_v4().simple());

        let db = Self { guard, password };
        let mut conn = db.guard.connect_maintenance().await;
        sqlx::query(AssertSqlSafe(format!(
            "CREATE ROLE \"{}\" LOGIN PASSWORD {}",
            db.role(),
            sql_literal(&db.password)
        )))
        .execute(&mut conn)
        .await
        .expect("create test role");
        sqlx::query(AssertSqlSafe(format!(
            "CREATE DATABASE \"{}\" OWNER \"{}\"",
            db.name(),
            db.role()
        )))
        .execute(&mut conn)
        .await
        .expect("create test database");
        conn.close().await.expect("close maintenance connection");
        db
    }

    fn host(&self) -> &str {
        self.guard.maintenance().get_host()
    }

    fn port(&self) -> String {
        self.guard.maintenance().get_port().to_string()
    }

    fn name(&self) -> &str {
        self.guard.database()
    }

    fn role(&self) -> &str {
        self.guard.role().expect("TestDatabase always has a role")
    }
}

/// Quotes `value` as a SQL string literal. DDL takes no bind parameters, so
/// the password is inlined; doubling single quotes is the whole rule under
/// `standard_conforming_strings` (the default since PostgreSQL 9.1).
fn sql_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

async fn open(database_url: impl Into<String>) -> Result<PostgresStorage, Error> {
    PostgresStorage::builder()
        .database_url(database_url)
        .build(true)
        .await
}

/// PG-ENV-01: a URL naming no connection parameters connects using only
/// `PGHOST`, `PGPORT`, `PGUSER`, `PGPASSWORD` and `PGDATABASE`, with the
/// password taken verbatim.
#[tokio::test]
#[serial]
async fn pg_env_01_all_parameters_from_environment() {
    let db = TestDatabase::create().await;
    let port = db.port();
    let _env = LibpqEnv::set(&[
        ("PGHOST", db.host()),
        ("PGPORT", &port),
        ("PGUSER", db.role()),
        ("PGPASSWORD", &db.password),
        ("PGDATABASE", db.name()),
    ]);

    open("postgres://")
        .await
        .expect("connect with libpq environment variables only");
}

/// PG-ENV-02: a URL naming the host, port and database takes the
/// credentials from `PGUSER` and `PGPASSWORD`.
#[tokio::test]
#[serial]
async fn pg_env_02_credentials_from_environment() {
    let db = TestDatabase::create().await;
    let _env = LibpqEnv::set(&[("PGUSER", db.role()), ("PGPASSWORD", &db.password)]);

    let url = format!("postgres://{}:{}/{}", db.host(), db.port(), db.name());
    open(url)
        .await
        .expect("connect with credentials from libpq environment variables");
}

/// PG-ENV-03: a password in the URL takes precedence over `PGPASSWORD`.
///
/// This pins `sqlx`'s merge order rather than Hardy code; it is cheap and the
/// user documentation states the precedence.
#[tokio::test]
#[serial]
async fn pg_env_03_url_overrides_environment() {
    let db = TestDatabase::create().await;
    let _env = LibpqEnv::set(&[("PGPASSWORD", &db.password)]);

    let url = format!(
        "postgres://{}:not-the-password@{}:{}/{}",
        db.role(),
        db.host(),
        db.port(),
        db.name()
    );
    match open(url).await {
        Err(Error::Sqlx(SqlxError::Database(e))) => {
            assert_eq!(e.code().as_deref(), Some(INVALID_PASSWORD), "{e}");
        }
        Err(e) => panic!("expected an invalid_password error, got {e}"),
        Ok(_) => panic!("the URL password must override PGPASSWORD"),
    }
}

/// PG-ENV-04: with no libpq environment, a password containing URI-reserved
/// characters connects when percent-encoded in the URL, so the URL reaches
/// `sqlx` without being decoded or re-encoded on the way.
#[tokio::test]
#[serial]
async fn pg_env_04_percent_encoded_url_password() {
    let db = TestDatabase::create().await;
    let _env = LibpqEnv::set(&[]);

    let url = format!(
        "postgres://{}:{}@{}:{}/{}",
        db.role(),
        utf8_percent_encode(&db.password, NON_ALPHANUMERIC),
        db.host(),
        db.port(),
        db.name()
    );
    open(url)
        .await
        .expect("connect with a percent-encoded URL password");
}
