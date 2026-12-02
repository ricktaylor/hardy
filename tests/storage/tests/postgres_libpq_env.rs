//! PG-ENV-01..03 (PLAN-PG-01 §4): the PostgreSQL backend takes connection
//! parameters omitted from the database URL from the standard libpq
//! environment variables, and parameters present in the URL take precedence.
//!
//! This is its own test binary because the tests set process environment
//! variables: no other test runs in this process, and `#[serial]` orders the
//! tests in it.
//!
//! Requires `--features postgres` and a running PostgreSQL instance with
//! password authentication. `TEST_POSTGRES_URL` (default:
//! `postgresql://hardy:hardy@localhost:5432`) must name a role allowed to
//! create roles and databases.
#![cfg(feature = "postgres")]

use std::{env, ffi::OsString, thread};

use hardy_postgres_storage::{Error, PostgresStorage};
use serial_test::serial;
use sqlx::{
    AssertSqlSafe, Connection, Error as SqlxError,
    postgres::{PgConnectOptions, PgConnection},
};
use uuid::Uuid;

// Every libpq variable sqlx reads: each test clears them all so the ambient
// environment cannot leak into the connection under test.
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

// PostgreSQL SQLSTATE `invalid_password`.
const INVALID_PASSWORD: &str = "28P01";

/// Sets the libpq environment for one test and restores the previous values
/// on drop.
struct LibpqEnv {
    saved: Vec<(&'static str, Option<OsString>)>,
}

impl LibpqEnv {
    fn set(vars: &[(&str, &str)]) -> Self {
        let saved = LIBPQ_VARS
            .iter()
            .map(|&name| (name, env::var_os(name)))
            .collect();
        // SAFETY: this binary runs only `#[serial]` tests, so no other thread
        // reads or writes the environment concurrently.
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
        // SAFETY: as in `LibpqEnv::set`.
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

/// A login role with a password containing URI-reserved characters, owning a
/// fresh database. Both are dropped on drop, even if the test panics.
struct TestRole {
    admin: PgConnectOptions,
    host: String,
    port: String,
    role: String,
    password: String,
    database: String,
}

impl TestRole {
    async fn create() -> Self {
        let base_url = env::var("TEST_POSTGRES_URL")
            .unwrap_or_else(|_| "postgresql://hardy:hardy@localhost:5432".to_string());
        let admin = base_url
            .parse::<PgConnectOptions>()
            .expect("invalid TEST_POSTGRES_URL")
            .database("postgres");

        let id = Uuid::new_v4().simple();
        let role = format!("hardy_test_role_{id}");
        let database = format!("hardy_test_{id}");
        // A random part plus every character that needs escaping in a URL
        // userinfo, and a quote to exercise the SQL literal escaping below.
        let password = format!("{}@:/%?#&= '\"", Uuid::new_v4().simple());

        let mut conn = PgConnection::connect_with(&admin)
            .await
            .unwrap_or_else(|e| panic!("connect to postgres ({base_url}/postgres): {e}"));
        sqlx::query(AssertSqlSafe(format!(
            "CREATE ROLE \"{role}\" LOGIN PASSWORD '{}'",
            password.replace('\'', "''")
        )))
        .execute(&mut conn)
        .await
        .expect("create test role");
        sqlx::query(AssertSqlSafe(format!(
            "CREATE DATABASE \"{database}\" OWNER \"{role}\""
        )))
        .execute(&mut conn)
        .await
        .expect("create test database");
        conn.close().await.expect("close maintenance connection");

        Self {
            host: admin.get_host().to_string(),
            port: admin.get_port().to_string(),
            admin,
            role,
            password,
            database,
        }
    }
}

impl Drop for TestRole {
    fn drop(&mut self) {
        let admin = self.admin.clone();
        let statements = [
            format!("DROP DATABASE IF EXISTS \"{}\" (FORCE)", self.database),
            format!("DROP ROLE IF EXISTS \"{}\"", self.role),
        ];
        // Drop runs inside the test's runtime, so clean up on a fresh one.
        let _ = thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("cleanup runtime")
                .block_on(async move {
                    if let Ok(mut conn) = PgConnection::connect_with(&admin).await {
                        for statement in statements {
                            let _ = sqlx::query(AssertSqlSafe(statement))
                                .execute(&mut conn)
                                .await;
                        }
                        let _ = conn.close().await;
                    }
                });
        })
        .join();
    }
}

async fn open(database_url: &str) -> Result<PostgresStorage, Error> {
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
    let db = TestRole::create().await;
    let _env = LibpqEnv::set(&[
        ("PGHOST", &db.host),
        ("PGPORT", &db.port),
        ("PGUSER", &db.role),
        ("PGPASSWORD", &db.password),
        ("PGDATABASE", &db.database),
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
    let db = TestRole::create().await;
    let _env = LibpqEnv::set(&[("PGUSER", &db.role), ("PGPASSWORD", &db.password)]);

    open(&format!(
        "postgres://{}:{}/{}",
        db.host, db.port, db.database
    ))
    .await
    .expect("connect with credentials from libpq environment variables");
}

/// PG-ENV-03: a password in the URL takes precedence over `PGPASSWORD`.
#[tokio::test]
#[serial]
async fn pg_env_03_url_overrides_environment() {
    let db = TestRole::create().await;
    let _env = LibpqEnv::set(&[("PGPASSWORD", &db.password)]);

    let result = open(&format!(
        "postgres://{}:not-the-password@{}:{}/{}",
        db.role, db.host, db.port, db.database
    ))
    .await;

    match result {
        Err(Error::Sqlx(SqlxError::Database(e))) => {
            assert_eq!(e.code().as_deref(), Some(INVALID_PASSWORD), "{e}");
        }
        Err(e) => panic!("expected an invalid_password error, got {e}"),
        Ok(_) => panic!("the URL password must override PGPASSWORD"),
    }
}
