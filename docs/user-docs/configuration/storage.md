# Storage Backends

Hardy uses a dual storage model: one backend for **bundle metadata**
(tracking state and timestamps) and another for **bundle payload data**
(the actual bytes). The two backends can be
mixed independently.

When no storage is configured, the server defaults to **SQLite** metadata and **local-disk** bundle data: a stock build persists to disk out of the box, writing to the platform default paths listed below, and will fail to start if those locations are unwritable (read-only filesystem, full volume). The non-persistent `memory` backends are never chosen by default — they must be selected explicitly, and the server logs a warning at startup when they are in use. The `sqlite-storage` and `localdisk-storage` build features that provide the default backends are enabled by default; a build that disables either feature refuses to start while the corresponding storage section is unconfigured (the backend must then be selected explicitly, e.g. `type: memory`), so the default never silently shifts to non-persistent storage.

## `storage` — Cache Settings

| Key | Valid Values | Default | Description |
|-----|-------------|---------|-------------|
| `lru-capacity` | Positive integer | `1024` | Maximum bundles in the in-memory LRU cache. |
| `max-cached-bundle-size` | Positive integer (bytes) | `16384` | Maximum bundle size eligible for caching. Bundles larger than this bypass the cache. |

## `storage.metadata` — Metadata Backend

| Key | Valid Values | Default | Description |
|-----|-------------|---------|-------------|
| `type` | `memory`, `sqlite`, `postgres` | `sqlite` | Metadata storage engine. |

### Memory

No persistence — metadata is lost on restart, and the server logs a warning at startup to say so. Suitable for testing only, and must be selected explicitly.

| Key | Valid Values | Default | Description |
|-----|-------------|---------|-------------|
| `type` | `memory` | - | Selects the in-memory backend. |
| `max-bundles` | Positive integer | `1048576` | Maximum entries held before the oldest are evicted. |

```yaml
storage:
  metadata:
    type: memory
```

### SQLite

The default for single-node deployments. Zero external dependencies.
Uses WAL mode for concurrent read/write access. The database is created
automatically on first run; migrations are applied automatically on
upgrade.

| Key | Valid Values | Default | Description |
|-----|-------------|---------|-------------|
| `type` | `sqlite` | - | Selects the SQLite backend. |
| `db-dir` | Directory path | OS-dependent (see below) | Directory for the database file. |
| `db-name` | Filename | `metadata.db` | Database filename. |

Default `db-dir` by platform:

| Platform | Default path |
|----------|-------------|
| Linux | `$HOME/.cache/hardy-sqlite-storage` (XDG) |
| macOS | `$HOME/Library/Caches/dtn.Hardy.hardy-sqlite-storage` |
| Windows | `C:\Users\<user>\AppData\Local\Hardy\hardy-sqlite-storage\cache` |
| Container (no `$HOME`) | `/var/spool/hardy-sqlite-storage` |

Example:

```yaml
storage:
  metadata:
    type: sqlite
    db-dir: /var/lib/hardy/db
```

### PostgreSQL

Recommended for production and multi-container deployments where the
BPA container needs to be stateless. The database and tables are created
automatically on first connection.

Connection parameters are provided via the connection URL or the PostgreSQL (libpq) environment variables (`PGHOST`, `PGPORT`, `PGUSER`, `PGPASSWORD`, `PGDATABASE`, …), and the password alone may also come from a password file; see [Environment variables](#postgresql-environment-variables).

A duration string is a number and a unit, from nanoseconds to hours (`30s`, `10m`, `1h 30m`), or an ISO 8601 duration (`PT30S`). Days, weeks, months and years are refused.

| Key | Valid Values | Default | Description |
|-----|-------------|---------|-------------|
| `type` | `postgres` | - | Selects the PostgreSQL backend. |
| `database-url` | PostgreSQL connection string | `DATABASE_URL` env var | Standard `postgresql://user:pass@host:port/db` connection URL; absent falls back to the `DATABASE_URL` environment variable, and startup fails if neither is set. |
| `max-connections` | Positive integer | `20` | Maximum pooled connections. Scale deployments should size this to `worker_threads * 2` or higher. |
| `min-connections` | Non-negative integer | `2` | Idle connections kept alive in the pool. |
| `connect-timeout` | Duration string (e.g. `30s`) | `30s` | How long to wait when acquiring a connection before erroring; must be greater than zero. |
| `idle-timeout` | Duration string (e.g. `10m`) | `10m` | How long a connection may sit idle before it is closed; must be greater than zero. |
| `max-lifetime` | Duration string (e.g. `30m`) | `30m` | Maximum lifetime of a pooled connection; must be greater than zero. |
| `poll-page-size` | Positive integer | `64` | Rows fetched per page in keyset-paginated poll queries. |
| `ssl-mode` | `disable`, `allow`, `prefer`, `require`, `verify-ca`, `verify-full` | the URL's `sslmode`, else `PGSSLMODE`, else `prefer` | TLS mode of the connection, with libpq's `sslmode` meanings; overrides the URL and `PGSSLMODE`. See [TLS](#postgresql-tls). |
| `ssl-root-cert` | Path of a PEM file | the URL's `sslrootcert`, else `PGSSLROOTCERT` | CA certificates trusted to verify the server, in addition to the bundled public CAs; overrides the URL and `PGSSLROOTCERT`. Requires `ssl-mode` `verify-ca` or `verify-full`, and is read at startup. See [TLS](#postgresql-tls). |

Example:

```yaml
storage:
  metadata:
    type: postgres
    database-url: "postgresql://hardy:secret@db.internal/hardy"
```

#### PostgreSQL environment variables

The connection URL is passed unchanged to the PostgreSQL driver (`sqlx`), which takes any connection parameter the URL omits from the PostgreSQL environment variables below, so credentials can be kept out of the configuration file and the URL. Values are used verbatim: unlike in a URL, a password containing `@`, `:`, `/` or `%` needs no percent-encoding.

Precedence, from highest to lowest:

1. For the TLS mode and CA only, `ssl-mode` and `ssl-root-cert`.
2. A parameter given in the connection URL.
3. Its environment variable.
4. For the password only, the password file.

| Variable | Description |
|----------|-------------|
| `PGHOST` | Server host name, or the directory of a Unix socket. |
| `PGHOSTADDR` | Server address; takes precedence over `PGHOST`. |
| `PGPORT` | Server port. |
| `PGUSER` | User name. |
| `PGPASSWORD` | Password. |
| `PGPASSFILE` | Path of the password file. |
| `PGDATABASE` | Database name. |
| `PGSSLMODE` | TLS mode. See [TLS](#postgresql-tls). |
| `PGSSLROOTCERT` | Path of the CA certificates used to verify the server. See [TLS](#postgresql-tls). |
| `PGSSLCERT` | Path of the client certificate. |
| `PGSSLKEY` | Path of the client private key. |
| `PGAPPNAME` | `application_name` reported to the server. |
| `PGOPTIONS` | Extra options sent to the server at connection start (e.g. `-c search_path=hardy`). |

These thirteen are the only variables read. Other libpq variables, such as `PGCONNECT_TIMEOUT`, `PGSERVICE`, `PGTARGETSESSIONATTRS` and `PGSSLPASSWORD`, have no effect. Defaults for unset variables, and the handling of invalid values, are those of `sqlx`; see the [`PgConnectOptions` documentation](https://docs.rs/sqlx/0.9/sqlx/postgres/struct.PgConnectOptions.html).

!!! warning
    Always name the user, in the URL or in `PGUSER`. When neither is set the driver does not fall back to the operating system user name: it connects as the literal user `anonymous`, and the database name, when also unset, defaults to the same. Peer authentication over a local Unix socket therefore does not work without an explicit user.

The password file uses the libpq format (`host:port:database:user:password`, one entry per line). It is read from `PGPASSFILE`, or `~/.pgpass` when `PGPASSFILE` is unset, and is consulted only when neither the URL nor `PGPASSWORD` supplies a password. Two differences from libpq: a password file whose permissions are not `0600` is ignored, and when `PGPASSFILE` has no matching entry `~/.pgpass` is tried as well.

A connection URL is still required. It comes from `database-url` or, when that is absent, from the `DATABASE_URL` environment variable; `database-url: "postgresql://"` (or `DATABASE_URL=postgresql://`) is the shortest way to take every parameter from the `PG*` variables. For example, to keep the server location in the configuration file and supply the credentials from a Kubernetes Secret mounted as a password file:

```yaml
storage:
  metadata:
    type: postgres
    database-url: "postgresql://db.internal:5432/hardy"
```

```sh
PGUSER=hardy
PGPASSFILE=/var/run/secrets/hardy/pgpass
```

where the Secret is mounted with `defaultMode: 0600` and contains:

```text
db.internal:5432:hardy:hardy:secret
```

Prefer a password file to `PGPASSWORD`: a process environment can be read by other local users through `/proc/<pid>/environ`.

#### PostgreSQL TLS

The connection to the database can use TLS. With no TLS setting anywhere the mode is `prefer`: the connection uses TLS when the server offers it and is plaintext otherwise, so a local server without TLS keeps working. A production deployment sets `verify-full`, which refuses to connect unless the connection is encrypted and the server's certificate chains to a trusted CA and names the host in the URL. `require` encrypts the connection but does not verify the server, so it does not protect against an attacker in the path.

With `verify-ca` or `verify-full`, the server's certificate is verified against the public CAs built into Hardy and, when `ssl-root-cert` is set, the CAs in that PEM file. A deployment whose database uses a private CA mounts the CA certificate read-only into the container and names it in `ssl-root-cert`. Startup fails, naming the file, if `ssl-root-cert` is set with a mode that does not verify the server (it would be ignored), or if the file cannot be read or holds no PEM certificate. The file is read once, at startup: after the CA changes, restart Hardy. `allow` behaves as `disable`: the driver never falls back to TLS.

```yaml
storage:
  metadata:
    type: postgres
    database-url: "postgresql://hardy@db.internal/hardy"
    ssl-mode: verify-full
    ssl-root-cert: /etc/hardy/certs/postgres-ca.pem
```

or, from the environment:

```sh
HARDY_BPA_SERVER_STORAGE__METADATA__SSL_MODE=verify-full
HARDY_BPA_SERVER_STORAGE__METADATA__SSL_ROOT_CERT=/etc/hardy/certs/postgres-ca.pem
```

A client certificate for certificate authentication can be given with the URL's `sslcert` and `sslkey`, or `PGSSLCERT` and `PGSSLKEY`.

## `storage.bundle` — Bundle Data Backend

| Key | Valid Values | Default | Description |
|-----|-------------|---------|-------------|
| `type` | `memory`, `localdisk`, `s3` | `localdisk` | Bundle data storage engine. |

### Memory

No persistence — bundle data is lost on restart, and the server logs a warning at startup to say so. Suitable for testing only, and must be selected explicitly.

| Key | Valid Values | Default | Description |
|-----|-------------|---------|-------------|
| `type` | `memory` | - | Selects the in-memory backend. |
| `capacity` | Positive integer (bytes) | `268435456` (256 MiB) | Total bytes held before least-recently-used bundles are evicted. |
| `min-bundles` | Positive integer | `32` | Bundle count never evicted below, even when over the byte capacity. Must be at least 1. |

```yaml
storage:
  bundle:
    type: memory
```

### Local Disk

Stores bundles as individual files in a structured two-level hash
directory layout (`xx/yy/`).

| Key | Valid Values | Default | Description |
|-----|-------------|---------|-------------|
| `type` | `localdisk` | - | Selects the local disk backend. |
| `store-dir` | Directory path | OS-dependent (see below) | Root directory for bundle files. |
| `fsync` | `true`, `false` | `true` | Flush all changes to disk after each write. Set `false` for higher throughput at the risk of data loss on power failure. |

Default `store-dir` by platform:

| Platform | Default path |
|----------|-------------|
| Linux | `$HOME/.cache/hardy-localdisk-storage` (XDG) |
| macOS | `$HOME/Library/Caches/dtn.Hardy.hardy-localdisk-storage` |
| Windows | `C:\Users\<user>\AppData\Local\Hardy\hardy-localdisk-storage\cache` |
| Container (no `$HOME`) | `/var/spool/hardy-localdisk-storage` |

Example:

```yaml
storage:
  bundle:
    type: localdisk
    store-dir: /var/spool/hardy/bundles
    fsync: true
```

### Amazon S3

Stores bundles in any S3-compatible object store (AWS S3, Google Cloud
Storage, MinIO, Ceph, etc.). Credentials are provided via standard AWS
mechanisms: environment variables (`AWS_ACCESS_KEY_ID`,
`AWS_SECRET_ACCESS_KEY`), IAM instance roles, or shared credentials
file.

| Key | Valid Values | Default | Description |
|-----|-------------|---------|-------------|
| `type` | `s3` | - | Selects the S3 backend. |
| `bucket` | Bucket name | *Required* | S3 bucket for bundle storage. |
| `prefix` | Key prefix | (none) | Key prefix for all objects (no leading or trailing slash), for buckets shared with other applications. |
| `endpoint-url` | URL | AWS default | S3 endpoint URL. Set for non-AWS S3-compatible stores (MinIO, GCS, etc.). |
| `region` | AWS region string | `AWS_DEFAULT_REGION` / `AWS_REGION` env vars | AWS region for the bucket. |
| `force-path-style` | `true`, `false` | `false` | Path-style addressing (`http://host/bucket/key`), required for MinIO and some S3-compatible stores. |
| `multipart-threshold` | Non-negative integer (bytes) | `8388608` (8 MiB) | Bundle size above which multipart upload is used. Must be at least the part size, and at most 5 GiB (the S3 `PutObject` limit). |
| `multipart-part-size` | Positive integer (bytes) | `8388608` (8 MiB) | Size of each multipart part. Must be between 5 MiB and 5 GiB (the S3 part bounds). |

Example (AWS S3):

```yaml
storage:
  bundle:
    type: s3
    bucket: hardy-bundles
    region: eu-west-1
```

Example (MinIO / self-hosted):

```yaml
storage:
  bundle:
    type: s3
    bucket: hardy-bundles
    endpoint-url: "http://minio:9000"
    region: us-east-1
    force-path-style: true
```

!!! tip
    S3 storage makes the BPA container fully stateless when combined
    with PostgreSQL metadata — ideal for auto-scaling Kubernetes
    deployments.

## Choosing a Backend

| Deployment | Metadata | Bundle Data | Notes |
|-----------|----------|-------------|-------|
| Development / testing | Memory | Memory | No persistence, zero setup |
| Single node | SQLite | Local Disk | Default, no external dependencies |
| Production (single node) | SQLite | Local Disk + fsync | Durable, simple operations |
| Cloud / multi-node | PostgreSQL | S3 | Stateless BPA, scalable |
| Hybrid | PostgreSQL | Local Disk | When S3 latency is unacceptable |

See also:

- [**BPA Server**](bpa-server.md) -- core BPA configuration
