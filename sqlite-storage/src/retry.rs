//! Retries for store operations whose failure may clear on its own.
//!
//! A full disk, a shortage of memory or file descriptors, or an I/O error
//! other than a failed sync is retried at a fixed delay until it clears or
//! the maximum elapsed time is reached. Any other failure is returned at
//! once.
//!
//! The delay is fixed because nothing retried here is contended: backing off
//! would not help the failure clear, and a short delay notices promptly when
//! it has.

use std::{
    thread::sleep,
    time::{Duration, Instant},
};

use rusqlite::{
    Error as SqliteError, ErrorCode, Result as SqliteResult,
    ffi::{SQLITE_IOERR_CORRUPTFS, SQLITE_IOERR_DATA, SQLITE_IOERR_DIR_FSYNC, SQLITE_IOERR_FSYNC},
};
use tracing::{debug, error, warn};

// A fixed-delay retry policy with a maximum elapsed time.
#[derive(Clone, Copy)]
pub struct Retry {
    // The delay before each retry.
    delay: Duration,
    // The total delay after which a failure is returned. Time spent in the
    // operation itself does not count.
    max_elapsed_time: Duration,
}

// A 100 ms delay, for up to a minute.
#[cfg(not(test))]
pub const RETRY: Retry = Retry {
    delay: Duration::from_millis(100),
    max_elapsed_time: Duration::from_secs(60),
};

// A 1 ms delay, for up to five retries. The writer and checkpoint tests
// sleep for real; this module's tests inject the sleep through `run_with`.
#[cfg(test)]
pub const RETRY: Retry = Retry {
    delay: Duration::from_millis(1),
    max_elapsed_time: Duration::from_millis(5),
};

impl Retry {
    // Runs `op` until it succeeds, fails unrecoverably, or has been delayed
    // for `max_elapsed_time` in total, and returns the last result. `name`
    // identifies the operation in log messages.
    pub fn run<T>(self, name: &str, op: impl FnMut() -> SqliteResult<T>) -> SqliteResult<T> {
        self.run_with(name, op, |duration| {
            let now = Instant::now();
            sleep(duration);
            now.elapsed()
        })
    }

    // Like `run`, but sleeps through `sleeper`, which receives the delay and
    // returns the time actually elapsed.
    fn run_with<T>(
        self,
        name: &str,
        mut op: impl FnMut() -> SqliteResult<T>,
        mut sleeper: impl FnMut(Duration) -> Duration,
    ) -> SqliteResult<T> {
        let mut elapsed = Duration::ZERO;
        loop {
            let e = match op() {
                Err(e) if is_recoverable(&e) => e,
                result => return result,
            };
            if elapsed >= self.max_elapsed_time {
                error!("{name} still failing after {elapsed:?}: {e}");
                return Err(e);
            }
            if elapsed.is_zero() {
                warn!(
                    "{name} failed, retrying for up to {:?}: {e}",
                    self.max_elapsed_time
                );
            } else {
                debug!("{name} failed again: {e}");
            }
            elapsed += sleeper(self.delay.min(self.max_elapsed_time - elapsed));
        }
    }
}

// Returns `true` if the failure is a lost race for one of the database's
// locks.
pub fn is_busy(e: &SqliteError) -> bool {
    e.sqlite_error_code() == Some(ErrorCode::DatabaseBusy)
}

// Returns `true` if the failure may clear by itself, so the operation is
// worth retrying.
//
// A failed sync is not: the kernel may have dropped the pages it could not
// write, so a later sync that succeeds proves nothing about them. Nor is
// corruption, or a failure a statement causes, such as a constraint
// violation, which fails the same way every time. Nor is a database that
// has become read-only, through a remount or a change of permissions,
// which takes an operator to undo.
//
// Nor is a lock another connection holds, or the WAL locking protocol
// failing, which SQLite has already retried for seconds before reporting.
// The store's own connections never wait on each other for a lock: only
// the writer thread writes, the readers never wait on it, and the
// checkpoint steps that race the writer for a lock are deferred by the
// caller instead of failing. Either failure means another process is using
// the store, which no retry makes safe.
pub fn is_recoverable(e: &SqliteError) -> bool {
    let Some(failure) = e.sqlite_error() else {
        return false;
    };
    match failure.code {
        ErrorCode::DiskFull | ErrorCode::OutOfMemory | ErrorCode::CannotOpen => true,
        ErrorCode::SystemIoFailure => !matches!(
            failure.extended_code,
            SQLITE_IOERR_FSYNC
                | SQLITE_IOERR_DIR_FSYNC
                | SQLITE_IOERR_CORRUPTFS
                | SQLITE_IOERR_DATA
        ),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use rusqlite::ffi::{
        Error as SqliteCode, SQLITE_BUSY, SQLITE_CANTOPEN, SQLITE_CONSTRAINT_UNIQUE,
        SQLITE_CORRUPT, SQLITE_FULL, SQLITE_IOERR_WRITE, SQLITE_NOMEM, SQLITE_PROTOCOL,
        SQLITE_READONLY, SQLITE_READONLY_DBMOVED,
    };

    use super::*;

    fn failure(code: i32) -> SqliteError {
        SqliteError::SqliteFailure(SqliteCode::new(code), None)
    }

    // Returns the requested delay as elapsed, without sleeping.
    fn fake_sleep(duration: Duration) -> Duration {
        duration
    }

    // An operation that fails in a way that may clear is retried until it
    // succeeds.
    #[test]
    fn a_recoverable_failure_is_retried_until_it_clears() {
        let mut attempts = 0;
        let result = RETRY.run_with(
            "an operation",
            || {
                attempts += 1;
                if attempts < 3 {
                    Err(failure(SQLITE_FULL))
                } else {
                    Ok(attempts)
                }
            },
            fake_sleep,
        );
        assert_eq!(result.unwrap(), 3);
    }

    // A failure that outlasts `max_elapsed_time` stands. The delays sum to
    // exactly `max_elapsed_time`, and each is followed by one more attempt.
    #[test]
    fn a_failure_that_outlasts_max_elapsed_time_stands() {
        let mut attempts = 0;
        let mut delays = Vec::new();
        let result = RETRY.run_with(
            "an operation",
            || -> SqliteResult<()> {
                attempts += 1;
                Err(failure(SQLITE_FULL))
            },
            |duration| {
                delays.push(duration);
                duration
            },
        );
        assert_eq!(
            result.unwrap_err().sqlite_error_code(),
            Some(ErrorCode::DiskFull)
        );
        assert_eq!(delays.iter().sum::<Duration>(), RETRY.max_elapsed_time);
        assert_eq!(attempts, delays.len() + 1);
    }

    // An operation that fails in a way that will not clear runs once.
    #[test]
    fn an_unrecoverable_failure_is_not_retried() {
        let mut attempts = 0;
        let result = RETRY.run_with(
            "an operation",
            || -> SqliteResult<()> {
                attempts += 1;
                Err(failure(SQLITE_CORRUPT))
            },
            fake_sleep,
        );
        assert_eq!(
            result.unwrap_err().sqlite_error_code(),
            Some(ErrorCode::DatabaseCorrupt)
        );
        assert_eq!(attempts, 1);
    }

    // A full disk, a shortage of memory or file descriptors, and I/O errors
    // may clear; a failed sync, another process's lock or locking, a
    // read-only database, corruption and a failing statement do not.
    #[test]
    fn a_failed_sync_is_unrecoverable() {
        for code in [
            SQLITE_FULL,
            SQLITE_NOMEM,
            SQLITE_CANTOPEN,
            SQLITE_IOERR_WRITE,
        ] {
            assert!(is_recoverable(&failure(code)), "{code}");
        }
        for code in [
            SQLITE_BUSY,
            SQLITE_PROTOCOL,
            SQLITE_READONLY,
            SQLITE_READONLY_DBMOVED,
            SQLITE_IOERR_FSYNC,
            SQLITE_IOERR_DIR_FSYNC,
            SQLITE_CORRUPT,
            SQLITE_CONSTRAINT_UNIQUE,
        ] {
            assert!(!is_recoverable(&failure(code)), "{code}");
        }
        assert!(!is_recoverable(&SqliteError::InvalidQuery));
    }
}
