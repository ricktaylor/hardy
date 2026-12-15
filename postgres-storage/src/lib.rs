/*!
PostgreSQL-backed metadata storage for the Hardy BPA.

This crate implements the [`hardy_bpa::storage::MetadataStorage`] trait using
PostgreSQL as the persistent store.  Bundle metadata is stored as JSON blobs
alongside typed, indexed columns for status, expiry, and keyset-paginated
polling.  Schema migrations are managed by `sqlx::migrate!` and can be
applied automatically on startup or validated against the running database.
*/

mod builder;
mod ssl_mode;
mod status;
mod storage;

use sqlx::migrate::MigrateError;

pub use self::builder::PostgresStorageBuilder;
pub use self::ssl_mode::SslMode;
pub use self::storage::PostgresStorage;

/// Errors returned by the PostgreSQL metadata storage layer.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// No database URL was configured.
    #[error(
        "no database URL configured: chain `database_url()` or set the DATABASE_URL environment variable"
    )]
    NoDatabaseUrl,
    /// The database contains a migration version not known to this binary,
    /// indicating the schema is newer than the code (downgrade scenario).
    #[error("database has migration version {0} not known to this binary; binary may be too old")]
    Downgrade(i64),
    /// The database lacks a migration this binary needs, and upgrading
    /// was not enabled.
    #[error(
        "database schema needs migration {0}, which has not been applied; open the store with upgrading enabled"
    )]
    UpgradeRequired(i64),
    /// The migrations the database has applied do not match this binary's:
    /// one it applied is missing here, or its checksum differs.
    #[error(
        "database schema history does not match this build ({0}); wipe the metadata store, or run the build that wrote it"
    )]
    History(MigrateError),
    /// A schema migration failed.
    #[error(transparent)]
    Migration(#[from] MigrateError),
    /// An underlying `sqlx` database error.
    #[error(transparent)]
    Sqlx(#[from] sqlx::Error),
}
