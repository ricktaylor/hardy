//! Builder for [`PostgresStorage`].

use core::{
    fmt::{self, Debug, Formatter},
    num::NonZeroU32,
};
use std::{path::PathBuf, time::Duration};

use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

use super::{Error, PostgresStorage, SslMode};

// Pool defaults: 20 connections suits moderate throughput with a single
// node (scale deployments should size to `worker_threads * 2` or higher),
// and the lifetime cap prevents stale connections after server-side TCP
// timeouts or firewall resets.
const DEFAULT_MAX_CONNECTIONS: NonZeroU32 = NonZeroU32::new(20).unwrap();
const DEFAULT_MIN_CONNECTIONS: u32 = 2;
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const DEFAULT_MAX_LIFETIME: Duration = Duration::from_secs(30 * 60);

// Rows fetched per page in keyset-paginated poll queries: larger values
// reduce round-trips, smaller values reduce per-query memory.
const DEFAULT_POLL_PAGE_SIZE: NonZeroU32 = NonZeroU32::new(64).unwrap();

/// Builder for [`PostgresStorage`], obtained from
/// [`PostgresStorage::builder()`]. Unset knobs apply the backend's own
/// defaults.
#[must_use = "a PostgresStorageBuilder does nothing unless `build()` is called"]
pub struct PostgresStorageBuilder {
    database_url: Option<String>,
    max_connections: Option<NonZeroU32>,
    min_connections: Option<u32>,
    connect_timeout: Option<Duration>,
    idle_timeout: Option<Duration>,
    max_lifetime: Option<Duration>,
    poll_page_size: Option<NonZeroU32>,
    ssl_mode: Option<SslMode>,
    ssl_root_cert: Option<PathBuf>,
}

impl PostgresStorageBuilder {
    pub(crate) fn new() -> Self {
        Self {
            database_url: None,
            max_connections: None,
            min_connections: None,
            connect_timeout: None,
            idle_timeout: None,
            max_lifetime: None,
            poll_page_size: None,
            ssl_mode: None,
            ssl_root_cert: None,
        }
    }

    /// Sets the PostgreSQL connection string (e.g.
    /// `postgres://user:pass@host/db`); unset falls back to the
    /// `DATABASE_URL` environment variable. An empty URL counts as
    /// missing and does not fall back further: it fails `build()` like an
    /// unset one.
    pub fn database_url(mut self, url: impl Into<String>) -> Self {
        self.database_url = Some(url.into());
        self
    }

    /// Sets the maximum number of pooled connections.
    pub fn max_connections(mut self, limit: NonZeroU32) -> Self {
        self.max_connections = Some(limit);
        self
    }

    /// Sets the minimum number of idle connections kept alive in the pool.
    pub fn min_connections(mut self, limit: u32) -> Self {
        self.min_connections = Some(limit);
        self
    }

    /// Sets how long to wait when acquiring a connection before returning
    /// an error.
    pub fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = Some(timeout);
        self
    }

    /// Sets how long a connection may sit idle before it is closed and
    /// removed from the pool.
    pub fn idle_timeout(mut self, timeout: Duration) -> Self {
        self.idle_timeout = Some(timeout);
        self
    }

    /// Sets the maximum lifetime of a pooled connection.
    pub fn max_lifetime(mut self, lifetime: Duration) -> Self {
        self.max_lifetime = Some(lifetime);
        self
    }

    /// Sets the number of rows fetched per page in keyset-paginated poll
    /// queries.
    pub fn poll_page_size(mut self, size: NonZeroU32) -> Self {
        self.poll_page_size = Some(size);
        self
    }

    /// Sets the TLS mode of the connection, overriding any `sslmode` in the
    /// database URL or the `PGSSLMODE` environment variable.
    pub fn ssl_mode(mut self, mode: SslMode) -> Self {
        self.ssl_mode = Some(mode);
        self
    }

    /// Sets the PEM file of CA certificates trusted to verify the server's
    /// certificate, in addition to the bundled public CAs, overriding any
    /// `sslrootcert` in the database URL or the `PGSSLROOTCERT`
    /// environment variable. The file is read each time a connection is
    /// opened.
    pub fn ssl_root_cert(mut self, path: impl Into<PathBuf>) -> Self {
        self.ssl_root_cert = Some(path.into());
        self
    }

    /// Connects to the database, optionally running pending migrations
    /// when `upgrade` is `true`. When `upgrade` is `false` the schema is
    /// validated without modification, failing on any pending or unknown
    /// migrations.
    ///
    /// # Errors
    ///
    /// Fails if no database URL is configured (neither chained nor in the
    /// `DATABASE_URL` environment variable), if the connection cannot be
    /// established, or on any migration mismatch.
    pub async fn build(self, upgrade: bool) -> Result<PostgresStorage, Error> {
        let database_url = self
            .database_url
            .or_else(|| std::env::var("DATABASE_URL").ok())
            .filter(|url| !url.is_empty())
            .ok_or(Error::NoDatabaseUrl)?;

        let mut connect_options: PgConnectOptions = database_url.parse()?;
        if let Some(mode) = self.ssl_mode {
            connect_options = connect_options.ssl_mode(mode.into());
        }
        if let Some(path) = self.ssl_root_cert {
            connect_options = connect_options.ssl_root_cert(path);
        }

        let pool_options = PgPoolOptions::new()
            .max_connections(
                self.max_connections
                    .unwrap_or(DEFAULT_MAX_CONNECTIONS)
                    .get(),
            )
            .min_connections(self.min_connections.unwrap_or(DEFAULT_MIN_CONNECTIONS))
            .acquire_timeout(self.connect_timeout.unwrap_or(DEFAULT_CONNECT_TIMEOUT))
            .idle_timeout(self.idle_timeout.unwrap_or(DEFAULT_IDLE_TIMEOUT))
            .max_lifetime(self.max_lifetime.unwrap_or(DEFAULT_MAX_LIFETIME));

        PostgresStorage::new(
            pool_options,
            connect_options,
            self.poll_page_size.unwrap_or(DEFAULT_POLL_PAGE_SIZE),
            upgrade,
        )
        .await
    }
}

impl Debug for PostgresStorageBuilder {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("PostgresStorageBuilder")
            // A connection URL carries the password in its userinfo, so
            // only whether one is set is printed.
            .field(
                "database_url",
                &self.database_url.as_ref().map(|_| "secret"),
            )
            .field("max_connections", &self.max_connections)
            .field("min_connections", &self.min_connections)
            .field("connect_timeout", &self.connect_timeout)
            .field("idle_timeout", &self.idle_timeout)
            .field("max_lifetime", &self.max_lifetime)
            .field("poll_page_size", &self.poll_page_size)
            .field("ssl_mode", &self.ssl_mode)
            .field("ssl_root_cert", &self.ssl_root_cert)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::{PostgresStorageBuilder, SslMode};

    #[test]
    fn debug_keeps_the_password_out_of_the_connection_url() {
        let debug = format!(
            "{:?}",
            PostgresStorageBuilder::new().database_url("postgres://hardy:hunter2@db.example/hardy")
        );
        assert!(!debug.contains("hunter2"), "{debug}");
        assert!(!debug.contains("db.example"), "{debug}");
        assert!(debug.contains("database_url: Some"), "{debug}");
    }

    #[test]
    fn debug_prints_the_ssl_settings() {
        let debug = format!(
            "{:?}",
            PostgresStorageBuilder::new()
                .database_url("postgres://hardy:hunter2@db.example/hardy")
                .ssl_mode(SslMode::VerifyFull)
                .ssl_root_cert("/etc/hardy/certs/postgres-ca.pem")
        );
        assert!(debug.contains("ssl_mode: Some(VerifyFull)"), "{debug}");
        assert!(
            debug.contains("/etc/hardy/certs/postgres-ca.pem"),
            "{debug}"
        );
        assert!(!debug.contains("hunter2"), "{debug}");
    }
}
