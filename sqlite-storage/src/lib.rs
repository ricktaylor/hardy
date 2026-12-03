/*!
SQLite-backed metadata storage for the Hardy BPA.

This crate provides a persistent [`MetadataStorage`](hardy_bpa::storage::MetadataStorage)
implementation that stores bundle metadata in a SQLite database. It handles
schema migrations, a single writer thread that batches concurrent writes
into shared transactions, write-ahead log checkpoints on a thread of their
own, pooled readers kept off the async runtime, and the startup recovery
protocol (mark-unconfirmed / confirm / sweep).

# Key types

- [`SqliteStorage`] -- the [`MetadataStorage`](hardy_bpa::storage::MetadataStorage) implementation.
*/

mod checkpoint;
mod migrate;
mod reader_pool;
mod retry;
mod storage;
mod thread;
mod wal;
mod writer;

use std::{io, path::PathBuf};

use thiserror::Error;

pub use self::storage::SqliteStorage;

/// Why [`SqliteStorage::new`] could not open a store.
///
/// The backend returns these rather than stopping the process, so that the
/// caller, or a backend that manages several stores, decides what a store
/// that won't open means.
#[derive(Debug, Error)]
pub enum Error {
    /// The directory that holds the database could not be created.
    #[error("failed to create the metadata store directory {}", dir.display())]
    CreateDir {
        /// The directory.
        dir: PathBuf,
        /// Why it could not be created.
        #[source]
        source: io::Error,
    },
    /// The database could not be opened or created.
    #[error("failed to open the metadata store database {}", path.display())]
    Open {
        /// The database file.
        path: PathBuf,
        /// Why it could not be opened.
        #[source]
        source: rusqlite::Error,
    },
    /// The connection's settings could not be applied.
    #[error("failed to prepare the metadata store database")]
    Prepare(#[source] rusqlite::Error),
    /// SQLite's `rarray` table-valued function could not be loaded.
    #[error("failed to load SQLite's array module")]
    ArrayModule(#[source] rusqlite::Error),
    /// The schema check refused the store, or a migration failed.
    #[error(transparent)]
    Migration(#[from] MigrationError),
    /// The thread that checkpoints the write-ahead log could not start.
    #[error("failed to start the metadata checkpoint thread")]
    Checkpointer(#[source] rusqlite::Error),
    /// The thread that runs every write could not start.
    #[error("failed to start the metadata writer thread")]
    WriterThread(#[source] io::Error),
}

/// The result of opening a store.
pub type Result<T> = core::result::Result<T, Error>;

/// Why the schema check refused a store, or a migration failed.
///
/// A store whose recorded migrations do not match this build is refused
/// before anything changes, and so is one behind this build when upgrading
/// is not enabled. Each message names the remedy.
#[derive(Debug, Error)]
pub enum MigrationError {
    /// SQLite failed while checking or applying the migrations.
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),

    /// The store lacks one of this build's migrations up to the newest one
    /// it records.
    #[error(
        "database schema history does not match this build: it lacks migration '{0}'; wipe the metadata store, or run the build that wrote it"
    )]
    MissingHistoric(String),

    /// The store records a migration this build does not have.
    #[error(
        "database schema history does not match this build: it has unknown migration '{0}'; wipe the metadata store, or run the build that wrote it"
    )]
    ExtraHistoric(String),

    /// A migration the store records differs from this build's.
    #[error(
        "database schema history does not match this build: migration '{0}' differs; wipe the metadata store, or run the build that wrote it"
    )]
    AlteredHistoric(String),

    /// The store is behind this build, and upgrading was not enabled.
    #[error(
        "database schema requires updating: open it with upgrading enabled (hardy-bpa-server's --upgrade-store)"
    )]
    UpdateRequired,
}
