use std::{
    fs::create_dir_all,
    path::{Path, PathBuf},
    rc::Rc,
    str,
    sync::Arc,
};

use hardy_bpa::{
    async_trait,
    bundle::{Bundle, BundleStatus, StoredBundle, StoredBundleRef},
    storage::{self, ConfirmResponse, MetadataStorage},
    stream::Sender,
};
use hardy_bpv7::{bundle::Id, eid::Eid};
use rusqlite::{
    Connection, ErrorCode, OpenFlags, OptionalExtension, Row,
    types::{Value, ValueRef},
    vtab::array::{Array, load_module},
};
use thiserror::Error;
use time::UtcOffset;
use trace_err::*;
#[cfg(feature = "instrument")]
use tracing::instrument;
use tracing::{debug, info, warn};

use super::{migrate::migrate, reader_pool::ReaderPool, writer::Writer};

// Filename of the SQLite database.
const DEFAULT_DB_NAME: &str = "metadata.db";

// The prepared statements the writing connection keeps: twice the write
// statements the store has.
const WRITER_STATEMENTS: usize = 32;

// The rows a paged poll reads, or a sweep claims, per round trip to SQLite.
const PAGE_SIZE: usize = 64;

// A page of nothing would end every paged loop at once.
const _: () = assert!(PAGE_SIZE > 0);

// Directory in which the database file is stored: the platform-specific
// cache directory for the project (e.g. `~/.cache/hardy-sqlite-storage` on
// Linux), or `/var/spool/<pkg>` on Unix when no project directory can be
// determined.
fn default_db_dir() -> PathBuf {
    directories::ProjectDirs::from("dtn", "Hardy", env!("CARGO_PKG_NAME")).map_or_else(
        || cfg_select! {
            unix => Path::new("/var/spool").join(env!("CARGO_PKG_NAME")),
            windows => std::env::current_exe().expect("Failed to get current executable path").join(env!("CARGO_PKG_NAME")),
            _ => compile_error!("No idea how to determine default sqlite metadata store directory for target platform"),
        },
        |project_dirs| project_dirs.cache_dir().into(),
    )
}

/// SQLite-backed implementation of [`MetadataStorage`](storage::MetadataStorage).
///
/// Every write runs on one dedicated writer thread, which batches whatever
/// has queued into a single transaction; reads run on a bounded pool of
/// connections on the blocking thread pool, so no SQLite call made through
/// the trait stalls an async worker. Bundle metadata is stored as JSON
/// blobs alongside typed status columns for efficient status-based queries.
///
/// Opening and dropping the store block the calling thread. [`new`] opens
/// the database and applies any pending migration, and dropping the store
/// waits for the writes already queued to commit and for a final
/// checkpoint of the write-ahead log.
///
/// [`new`]: SqliteStorage::new
pub struct SqliteStorage {
    writer: Writer,
    readers: Arc<ReaderPool>,
}

impl SqliteStorage {
    /// Opens or creates the SQLite database and runs schema migrations.
    ///
    /// `None` applies the backend's own default: the platform cache
    /// directory, and `metadata.db`. If the database file does not exist it
    /// is created and `upgrade` is forced to `true`. When `upgrade` is
    /// `true`, pending schema migrations are applied.
    pub fn new(db_dir: Option<PathBuf>, db_name: Option<String>, upgrade: bool) -> Self {
        let db_dir = db_dir.unwrap_or_else(default_db_dir);
        let db_name = db_name.as_deref().unwrap_or(DEFAULT_DB_NAME);

        // Ensure directory exists
        create_dir_all(&db_dir).trace_expect(&format!(
            "Failed to create metadata store directory {}",
            db_dir.display()
        ));

        // Compose DB name
        let path = db_dir.join(db_name);

        info!("Using database: {}", path.display());

        Self {
            writer: Writer::new(open_write_connection(&path, upgrade), &path),
            readers: Arc::new(ReaderPool::new(path)),
        }
    }

    async fn read<F, R>(&self, f: F) -> storage::Result<R>
    where
        F: FnOnce(&Connection) -> storage::Result<R> + Send + 'static,
        R: Send + 'static,
    {
        self.readers.read(f).await
    }

    // `f` may run more than once: see `Writer::write`.
    async fn write<F, R>(&self, f: F) -> storage::Result<R>
    where
        F: FnMut(&Connection) -> storage::Result<R> + Send + 'static,
        R: Send + 'static,
    {
        self.writer.write(f).await
    }
}

// Opens the store's writing connection, creating the database if it does
// not exist (which forces `upgrade`), and migrates it to the latest schema.
fn open_write_connection(path: &Path, mut upgrade: bool) -> Connection {
    // Attempt to open existing database first
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let mut connection = match Connection::open_with_flags(path, flags) {
        Err(e) if e.sqlite_error_code() == Some(ErrorCode::CannotOpen) => {
            // Create database
            upgrade = true;
            Connection::open_with_flags(path, flags | OpenFlags::SQLITE_OPEN_CREATE)
        }
        r => r,
    }
    .trace_expect("Failed to open metadata store database");

    // journal_mode cannot be changed inside a transaction (migrations run
    // in one), so WAL is applied here, before migrate(), not in the schema;
    // it persists in the database file, so the readers inherit it.
    // synchronous is a per-connection pragma, and this is the connection
    // that commits; NORMAL under WAL fsyncs at checkpoint rather than per
    // commit. A crash loses at most the un-checkpointed tail of commits,
    // never consistency — and bundle data storage is ground truth: restart
    // replay re-ingests anything whose metadata the tail forgot.
    //
    // No busy timeout is set here: rusqlite gives every connection one of
    // five seconds, which is what rides out another process holding the
    // database's write lock.
    connection
        .execute_batch(
            "PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA foreign_keys = ON;
            PRAGMA optimize = 0x10002;",
        )
        .trace_expect("Failed to prepare metadata store database");

    load_module(&connection).trace_expect("Failed to load array module");

    // Every write statement is prepared once and kept: the store has nearly
    // as many as the default cache of 16 holds, and one past it would evict
    // and re-prepare on every call.
    connection.set_prepared_statement_cache_capacity(WRITER_STATEMENTS);

    // Migrate the database to the latest schema
    migrate(&mut connection, upgrade).trace_expect("Failed to migrate metadata store database");

    connection
}

// status_code layout:
//
// 0 = New
// 1 = Waiting
// 2 = ForwardPending(peer, queue)
// 3 = AduFragment(timestamp, seq, source)
// 4 = Dispatching
// 5 = WaitingForService(service)
// 6 = ForwardAckPending(peer)
// 7 = DispatchPending
// 8 = DeliverPending(service)
// 9 = DeliveryAckPending(service)
// A status as its stored columns: the status code and three parameters.
type StatusColumns = (i64, Option<i64>, Option<i64>, Option<String>);

fn from_status(status: &BundleStatus) -> StatusColumns {
    match status {
        BundleStatus::New => (0, None, None, None),
        BundleStatus::Waiting => (1, None, None, None),
        BundleStatus::ForwardPending {
            peer,
            queue,
            next_hop,
        } => (
            2,
            Some(*peer as i64),
            Some(*queue as i64),
            Some(next_hop.to_string()),
        ),
        BundleStatus::AduFragment { source, timestamp } => (
            3,
            Some(
                timestamp
                    .creation_time()
                    .map_or(0i64, |t| t.millisecs() as i64),
            ),
            Some(timestamp.sequence_number() as i64),
            Some(source.to_string()),
        ),
        BundleStatus::Dispatching => (4, None, None, None),
        BundleStatus::WaitingForService { service } => (5, None, None, Some(service.to_string())),
        BundleStatus::ForwardAckPending { peer } => (6, Some(i64::from(*peer)), None, None),
        BundleStatus::DispatchPending => (7, None, None, None),
        BundleStatus::DeliverPending { service } => (8, None, None, Some(service.to_string())),
        BundleStatus::DeliveryAckPending { service } => (9, None, None, Some(service.to_string())),
    }
}

fn to_status(
    code: i64,
    param1: Option<i64>,
    param2: Option<i64>,
    param3: Option<String>,
) -> Option<BundleStatus> {
    match code {
        0 => Some(BundleStatus::New),
        1 => Some(BundleStatus::Waiting),
        2 => Some(BundleStatus::ForwardPending {
            peer: u32::try_from(param1?).ok()?,
            queue: u32::try_from(param2?).ok()?,
            next_hop: param3?.parse().ok()?,
        }),
        3 => {
            let source: Eid = param3?.parse().ok()?;
            let creation_time = param1
                .filter(|&ms| ms != 0)
                .map(|ms| hardy_bpv7::dtn_time::DtnTime::new(ms as u64));
            let sequence_number = param2? as u64;
            let timestamp = hardy_bpv7::creation_timestamp::CreationTimestamp::from_parts(
                creation_time,
                sequence_number,
            );
            Some(BundleStatus::AduFragment { source, timestamp })
        }
        4 => Some(BundleStatus::Dispatching),
        5 => Some(BundleStatus::WaitingForService {
            service: param3?.parse().ok()?,
        }),
        6 => Some(BundleStatus::ForwardAckPending {
            peer: u32::try_from(param1?).ok()?,
        }),
        7 => Some(BundleStatus::DispatchPending),
        8 => Some(BundleStatus::DeliverPending {
            service: param3?.parse().ok()?,
        }),
        9 => Some(BundleStatus::DeliveryAckPending {
            service: param3?.parse().ok()?,
        }),
        _ => None,
    }
}

/// A stored record that cannot be read. A change to how a status or a
/// bundle is stored comes with a migration, which stops an older build
/// opening the store, so an unreadable record means the store is damaged. The read fails, and the BPA stops rather than act on a
/// guess; the record is left as it is for the operator to repair.
#[derive(Debug, Error)]
enum UnreadableError {
    /// The record's stored bundle does not decode.
    #[error("Metadata record {record} cannot be read: its stored bundle does not decode")]
    Bundle {
        record: i64,
        source: serde_json::Error,
    },
    /// The record's status columns do not decode.
    #[error(
        "Metadata record {record} cannot be read: its status does not decode (status code {code})"
    )]
    Status { record: i64, code: i64 },
    /// The record holds a bundle but no status code.
    #[error("Metadata record {record} cannot be read: it has no status code")]
    NoStatus { record: i64 },
}

// Decodes the stored bundle of the record whose `id` is `record`.
fn decode_stored(record: i64, blob: &[u8]) -> Result<StoredBundle, UnreadableError> {
    serde_json::from_slice(blob).map_err(|source| UnreadableError::Bundle { record, source })
}

// Reads the four status columns starting at `first`, returning the status
// code and the status, `None` when it does not decode. An undecodable value
// is a status of `None`, not a column error, so the caller's error can name
// the record.
fn read_status(
    row: &Row<'_>,
    first: usize,
) -> rusqlite::Result<(Option<i64>, Option<BundleStatus>)> {
    let code = row.get::<_, Option<i64>>(first)?;
    let param1 = row.get::<_, Option<i64>>(first + 1)?;
    let param2 = row.get::<_, Option<i64>>(first + 2)?;
    // TEXT in a STRICT table is not necessarily valid UTF-8
    let param3 = match row.get_ref(first + 3)? {
        ValueRef::Null => Some(None),
        ValueRef::Text(text) => str::from_utf8(text).ok().map(|s| Some(s.to_owned())),
        _ => None,
    };
    let status = code
        .zip(param3)
        .and_then(|(code, param3)| to_status(code, param1, param2, param3));
    Ok((code, status))
}

// A record as read from the columns `id, bundle, status_code,
// status_param1, status_param2, status_param3`, in that order from `first`.
struct RecordRow {
    id: i64,
    blob: Vec<u8>,
    code: Option<i64>,
    status: Option<BundleStatus>,
}

impl RecordRow {
    fn read(row: &Row<'_>, first: usize) -> rusqlite::Result<Self> {
        let (code, status) = read_status(row, first + 2)?;
        Ok(Self {
            id: row.get(first)?,
            blob: row.get(first + 1)?,
            code,
            status,
        })
    }

    fn decode(self) -> Result<Bundle, UnreadableError> {
        let stored = decode_stored(self.id, &self.blob)?;
        match (self.status, self.code) {
            (Some(status), _) => Ok(stored.into_bundle(status)),
            (None, Some(code)) => Err(UnreadableError::Status {
                record: self.id,
                code,
            }),
            (None, None) => Err(UnreadableError::NoStatus { record: self.id }),
        }
    }
}

// The live record for a bundle id, as `RecordRow` reads it.
const SELECT_RECORD_SQL: &str = "SELECT id, bundle, status_code, status_param1, status_param2, status_param3 FROM bundles WHERE bundle_id = ?1 AND bundle IS NOT NULL LIMIT 1";

// A row of a pending poll's page: the record's id, its stored bundle, and
// for a ForwardPending queue the row's own adjacency.
type PendingRow = (i64, Vec<u8>, Option<String>);

// Reads up to `limit` rows of the pending queue whose stored status is
// `key`, in received order.
fn read_pending_page(
    conn: &Connection,
    key: &StatusColumns,
    limit: i64,
) -> rusqlite::Result<Vec<PendingRow>> {
    let (code, param1, param2, param3) = key;
    conn.prepare_cached(POLL_PENDING_SQL)?
        .query_map((code, param1, param2, param3, limit), |row| {
            Ok((row.get(0)?, row.get(1)?, None))
        })?
        .collect()
}

// Reads a page as `read_pending_page` does, for a ForwardPending queue:
// each row's adjacency is selected back, since the queue key cannot name
// it.
fn read_forward_pending_page(
    conn: &Connection,
    key: &StatusColumns,
    limit: i64,
) -> rusqlite::Result<Vec<PendingRow>> {
    let (code, param1, param2, _) = key;
    conn.prepare_cached(POLL_FORWARD_PENDING_SQL)?
        .query_map((code, param1, param2, limit), |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?
        .collect()
}

// The poll_expiry page, hoisted so the plan pin test below EXPLAINs the
// exact production SQL. Its `bundle IS NOT NULL` term is what lets the
// planner use idx_bundles_expiry, which holds live rows only.
const POLL_EXPIRY_SQL: &str = "SELECT expiry, id, bundle, status_code, status_param1, status_param2, status_param3 FROM bundles
    WHERE bundle IS NOT NULL AND status_code != ?4 AND (expiry, rowid) > (?1, ?2)
    ORDER BY expiry ASC, rowid ASC
    LIMIT ?3";

// The poll_pending page shapes, hoisted so the plan pin test below EXPLAINs
// the exact production SQL.
const POLL_PENDING_SQL: &str = "SELECT id, bundle FROM bundles
    WHERE bundle IS NOT NULL AND status_code = ?1 AND status_param1 IS ?2 AND status_param2 IS ?3 AND status_param3 IS ?4
    ORDER BY received_at ASC
    LIMIT ?5";

// The ForwardPending poll leaves status_param3 unconstrained (each row's
// param3 carries its own resolved adjacency, selected back to the caller);
// the status index orders received_at before status_param3 precisely so
// this shape is still served in index order.
const POLL_FORWARD_PENDING_SQL: &str = "SELECT id, bundle, status_param3 FROM bundles
    WHERE bundle IS NOT NULL AND status_code = ?1 AND status_param1 IS ?2 AND status_param2 IS ?3
    ORDER BY received_at ASC
    LIMIT ?4";

#[async_trait]
impl MetadataStorage for SqliteStorage {
    #[cfg_attr(feature = "instrument", instrument(skip_all,fields(bundle.id = %bundle_id)))]
    async fn get(&self, bundle_id: &Id) -> storage::Result<Option<Bundle>> {
        let id = serde_json::to_vec(bundle_id)?;
        let record = self
            .read(move |conn| {
                conn.prepare_cached(SELECT_RECORD_SQL)?
                    .query_row((&id,), |row| RecordRow::read(row, 0))
                    .optional()
                    .map_err(Into::into)
            })
            .await?;
        Ok(record.map(RecordRow::decode).transpose()?)
    }

    #[cfg_attr(feature = "instrument", instrument(skip_all,fields(bundle.id = %bundle.id())))]
    async fn insert(&self, bundle: &Bundle) -> storage::Result<bool> {
        // Normalized to UTC so the TEXT `expiry` column's lexicographic
        // order is chronological — rusqlite stores the value's own offset,
        // and `poll_expiry`'s keyset cursor depends on a uniform one.
        let expiry = bundle.expiry().to_offset(UtcOffset::UTC);
        let received_at = bundle.metadata.received_at();
        let (status_code, status_param1, status_param2, status_param3) =
            from_status(&bundle.status);
        let id = serde_json::to_vec(bundle.id())?;
        let bundle = serde_json::to_vec(&StoredBundleRef::from(bundle))?;
        self.write(move |conn| {
            // Insert bundle
            conn.prepare_cached(
                "INSERT OR IGNORE INTO bundles (bundle_id,bundle,expiry,received_at,status_code,status_param1,status_param2,status_param3) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            )?
            .execute((&id,&bundle,expiry,received_at,status_code,status_param1,status_param2,&status_param3))
            .map(|c| c == 1)
            .map_err(Into::into)
        })
        .await
    }

    #[cfg_attr(feature = "instrument", instrument(skip_all,fields(bundle.id = %bundle_id)))]
    async fn swap_status(
        &self,
        bundle_id: &Id,
        expected: &BundleStatus,
        status: &BundleStatus,
    ) -> storage::Result<bool> {
        let (expected_code, expected_param1, expected_param2, expected_param3) =
            from_status(expected);
        let (status_code, status_param1, status_param2, status_param3) = from_status(status);
        let id = serde_json::to_vec(bundle_id)?;
        self.write(move |conn| {
            conn.prepare_cached(
                "UPDATE bundles SET status_code = ?2, status_param1 = ?3, status_param2 = ?4, status_param3 = ?5 \
                 WHERE bundle_id = ?1 AND status_code = ?6 AND status_param1 IS ?7 AND status_param2 IS ?8 AND status_param3 IS ?9",
            )?
            .execute((
                &id,
                status_code,
                status_param1,
                status_param2,
                &status_param3,
                expected_code,
                expected_param1,
                expected_param2,
                &expected_param3,
            ))
            .map_err(Into::into)
        })
        .await
        .map(|rows| rows == 1)
    }

    #[cfg_attr(feature = "instrument", instrument(skip_all,fields(bundle.id = %bundle_id)))]
    async fn tombstone_if(&self, bundle_id: &Id, expected: &BundleStatus) -> storage::Result<bool> {
        let (expected_code, expected_param1, expected_param2, expected_param3) =
            from_status(expected);
        let id = serde_json::to_vec(bundle_id)?;
        self.write(move |conn| {
            conn.prepare_cached(
                "UPDATE bundles SET bundle = NULL, status_code = NULL, status_param1 = NULL, status_param2 = NULL, status_param3 = NULL \
                 WHERE bundle_id = ?1 AND status_code = ?2 AND status_param1 IS ?3 AND status_param2 IS ?4 AND status_param3 IS ?5",
            )?
            .execute((
                &id,
                expected_code,
                expected_param1,
                expected_param2,
                &expected_param3,
            ))
            .map_err(Into::into)
        })
        .await
        .map(|rows| rows == 1)
    }

    #[cfg_attr(feature = "instrument", instrument(skip_all,fields(bundle.id = %bundle_id)))]
    async fn tombstone(&self, bundle_id: &Id) -> storage::Result<()> {
        let id = serde_json::to_vec(bundle_id)?;
        if self
            .write(move |conn| {
                conn.prepare_cached(
                    "UPDATE bundles SET bundle = NULL, status_code = NULL, status_param1 = NULL, status_param2 = NULL, status_param3 = NULL WHERE bundle_id = ?1",
                )?
                .execute((&id,))
                .map_err(Into::into)
            })
            .await?
            != 1
        {
            debug!("Tombstone for a missing bundle, ignored");
        }
        Ok(())
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self)))]
    async fn start_recovery(&self) {
        // Recovery that cannot mark the records it is to check would end
        // with every orphan still in place and nothing to say so.
        self
            .write(move |conn| {
                conn.execute_batch("INSERT OR IGNORE INTO unconfirmed_bundles (id) SELECT id FROM bundles WHERE bundle IS NOT NULL")
                .map_err(Into::into)
            })
            .await
            .trace_expect("Failed to mark the records for recovery");
    }

    #[cfg_attr(feature = "instrument", instrument(skip_all,fields(bundle.id = %bundle_id)))]
    async fn confirm_exists(&self, bundle_id: &Id) -> storage::Result<Option<ConfirmResponse>> {
        let id = serde_json::to_vec(bundle_id)?;
        // The record is decoded before its mark is deleted, so one that
        // cannot be read fails the write and is left marked, as it was.
        let bundle = self
            .write(move |conn| {
                let Some(record) = conn
                    .prepare_cached(SELECT_RECORD_SQL)?
                    .query_row((&id,), |row| RecordRow::read(row, 0))
                    .optional()?
                else {
                    return Ok(None);
                };
                let record_id = record.id;
                let bundle = record.decode()?;
                conn.prepare_cached("DELETE FROM unconfirmed_bundles WHERE id = ?1")?
                    .execute((record_id,))?;
                Ok(Some(bundle))
            })
            .await?;
        Ok(bundle.map(|bundle| (bundle.metadata, bundle.status)))
    }

    #[cfg_attr(feature = "instrument", instrument(skip_all))]
    async fn remove_unconfirmed(&self, stream: &dyn Sender<Bundle>) -> storage::Result<()> {
        // Each write claims a page of marks by deleting them, reads their
        // records and tombstones them. A claimed page can hold no live
        // record, when its rows were tombstoned after they were marked, so
        // the sweep ends when no marks remain, not at the first empty page.
        while let Some(bundles) = self
            .write(move |conn| {
                let ids = conn
                    .prepare_cached(
                        "DELETE FROM unconfirmed_bundles
                        WHERE id IN (SELECT id FROM unconfirmed_bundles ORDER BY id LIMIT ?1)
                        RETURNING id",
                    )?
                    .query_map([PAGE_SIZE as i64], |row| row.get::<_, i64>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                if ids.is_empty() {
                    return Ok(None);
                }
                let page: Array = Rc::new(ids.into_iter().map(Value::Integer).collect());

                // Read the records before tombstoning them, since RETURNING
                // on an UPDATE yields the updated (NULL) column values, and
                // decode them all first, so a record that cannot be read
                // fails the write with its page unclaimed and untouched.
                let bundles = conn
                    .prepare_cached(
                        "SELECT id, bundle, status_code, status_param1, status_param2, status_param3 FROM bundles WHERE id IN rarray(?1) AND bundle IS NOT NULL ORDER BY id",
                    )?
                    .query_map([&page], |row| RecordRow::read(row, 0))?
                    .map(|record| Ok(record?.decode()?))
                    .collect::<storage::Result<Vec<_>>>()?;

                conn.prepare_cached(
                    "UPDATE bundles SET bundle = NULL, status_code = NULL, status_param1 = NULL, status_param2 = NULL, status_param3 = NULL WHERE id IN rarray(?1) AND bundle IS NOT NULL",
                )?
                .execute([&page])?;

                Ok(Some(bundles))
            })
            .await?
        {
            for bundle in bundles {
                if stream.send(bundle).await.is_err() {
                    warn!(
                        "Recovery consumer closed mid-batch; remaining orphaned bundles will not receive deletion reports"
                    );
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self)))]
    async fn reset_peer_queue(&self, peer: u32) -> storage::Result<u64> {
        // Both statuses bind through the codec: the values in the SQL are
        // from_status's own output, so codec/SQL drift is unrepresentable.
        // The sweep matches by peer alone — any queue, any resolved
        // adjacency (param3) — and the park clears all three params.
        let (from_code, from_p1, _, _) = from_status(&BundleStatus::ForwardPending {
            peer,
            queue: 0,
            next_hop: Eid::Null,
        });
        let (to_code, to_p1, to_p2, to_p3) = from_status(&BundleStatus::Waiting);

        self.write(move |conn| {
            conn.prepare_cached(
                "UPDATE bundles SET status_code = ?1, status_param1 = ?2, status_param2 = ?3, status_param3 = ?4 WHERE status_code = ?5 AND status_param1 = ?6",
            )?
            .execute((to_code, to_p1, to_p2, &to_p3, from_code, from_p1))
            .map(|c| c as u64)
            .map_err(Into::into)
        })
        .await
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self)))]
    async fn reset_peer_ack_pending(&self, peer: u32) -> storage::Result<u64> {
        let (from_code, from_p1, _, _) = from_status(&BundleStatus::ForwardAckPending { peer });
        let (to_code, to_p1, _, _) = from_status(&BundleStatus::Waiting);

        self.write(move |conn| {
            conn.prepare_cached(
                "UPDATE bundles SET status_code = ?1, status_param1 = ?2 WHERE status_code = ?3 AND status_param1 = ?4",
            )?
            .execute((to_code, to_p1, from_code, from_p1))
            .map(|c| c as u64)
            .map_err(Into::into)
        })
        .await
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self)))]
    async fn reset_service_queue(&self, service: &Eid) -> storage::Result<u64> {
        // The service EID string (param3) is the same in both statuses, so
        // only the code changes; all three values bind through the codec.
        let (from_code, _, _, from_p3) = from_status(&BundleStatus::DeliverPending {
            service: service.clone(),
        });
        let (to_code, _, _, _) = from_status(&BundleStatus::WaitingForService {
            service: service.clone(),
        });

        self.write(move |conn| {
            conn.prepare_cached(
                "UPDATE bundles SET status_code = ?1 WHERE status_code = ?2 AND status_param3 = ?3",
            )?
            .execute((to_code, from_code, &from_p3))
            .map(|c| c as u64)
            .map_err(Into::into)
        })
        .await
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self, stream)))]
    async fn poll_expiry(&self, stream: &dyn Sender<Bundle>) -> storage::Result<()> {
        let (new_code, _, _, _) = from_status(&BundleStatus::New);

        // Keyset pages: the consumer closes the stream once it has what it
        // needs, so each page is fetched only if the previous one was
        // consumed whole. The `(expiry, rowid) > (?1, ?2)` cursor and the
        // ORDER BY compare the TEXT `expiry` column lexicographically,
        // which is chronological order because every write site normalizes
        // the value to UTC before binding (rusqlite encodes the value's
        // own offset, so a mixed-offset table would sort wrong) — see
        // `insert`. This keeps both the cursor and the sort on
        // `idx_bundles_expiry`; an expression like `datetime(expiry)`
        // would forfeit the index and truncate sub-second precision.
        let mut cursor: Option<(String, i64)> = None;
        loop {
            let page_cursor = cursor.clone();
            let bundles = self
                .read(move |conn| {
                    let (expiry, rowid) = page_cursor.unwrap_or_else(|| (String::new(), 0));
                    conn.prepare_cached(POLL_EXPIRY_SQL)?
                        .query_map((expiry, rowid, PAGE_SIZE as i64, new_code), |row| {
                            Ok((row.get::<_, String>(0)?, RecordRow::read(row, 1)?))
                        })?
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(Into::into)
                })
                .await?;

            let full_page = bundles.len() == PAGE_SIZE;
            for (expiry, record) in bundles {
                cursor = Some((expiry, record.id));
                if stream.send(record.decode()?).await.is_err() {
                    // The other end is shutting down - get out
                    return Ok(());
                }
            }
            if !full_page {
                return Ok(());
            }
        }
    }

    #[cfg_attr(feature = "instrument", instrument(skip_all))]
    async fn poll_waiting(&self, stream: &dyn Sender<Bundle>) -> storage::Result<()> {
        let (waiting_code, _, _, _) = from_status(&BundleStatus::Waiting);

        // Refresh the waiting queue
        self.write(move |conn| {
            conn.prepare_cached(
                "INSERT OR IGNORE INTO waiting_queue (id,received_at) SELECT id,received_at FROM bundles WHERE status_code = ?1",
            )?
            .execute((waiting_code,))
            .map(|_| ())
            .map_err(Into::into)
        }).await?;

        // Same early exit as `remove_unconfirmed`'s, on this queue: a claimed
        // page can hold only tombstoned rows, so the poll ends on an empty
        // queue, not an empty page.
        while let Some(bundles) = self
            .write(move |conn| {
                let ids = conn
                    .prepare_cached(
                        "DELETE FROM waiting_queue
                        WHERE id IN (SELECT id FROM waiting_queue ORDER BY received_at ASC LIMIT ?1)
                        RETURNING id",
                    )?
                    .query_map([PAGE_SIZE as i64], |row| row.get::<_, i64>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                if ids.is_empty() {
                    return Ok(None);
                }
                let ids: Array = Rc::new(ids.into_iter().map(Value::Integer).collect());

                let bundles = conn
                    .prepare_cached("SELECT id, bundle FROM bundles WHERE id IN rarray(?1) AND bundle IS NOT NULL ORDER BY received_at ASC")?
                    .query_map([&ids], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?)))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(Some(bundles))
            })
            .await?
        {
            for (record, blob) in bundles {
                let bundle = decode_stored(record, &blob)?.into_bundle(BundleStatus::Waiting);
                if stream.send(bundle).await.is_err() {
                    // The other end is shutting down - get out
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self, stream)))]
    async fn poll_service_waiting(
        &self,
        source: Eid,
        stream: &dyn Sender<Bundle>,
    ) -> storage::Result<()> {
        let (code, _, _, p3) = from_status(&BundleStatus::WaitingForService {
            service: source.clone(),
        });
        let bundles = self
            .read(move |conn| {
                conn.prepare_cached(
                    "SELECT id, bundle FROM bundles
                        WHERE bundle IS NOT NULL AND status_code = ?1 AND status_param3 = ?2
                        ORDER BY received_at ASC",
                )?
                .query_map((code, p3), |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()
                .map_err(Into::into)
            })
            .await?;

        for (record, blob) in bundles {
            let bundle =
                decode_stored(record, &blob)?.into_bundle(BundleStatus::WaitingForService {
                    service: source.clone(),
                });
            if stream.send(bundle).await.is_err() {
                break;
            }
        }

        Ok(())
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self, stream)))]
    async fn poll_adu_fragments(
        &self,
        stream: &dyn Sender<Bundle>,
        status: &BundleStatus,
    ) -> storage::Result<()> {
        let (status_code, status_param1, status_param2, status_param3) = from_status(status);

        let bundles = self
            .read(move |conn| {
                conn.prepare_cached(
                    "SELECT id, bundle FROM bundles
                        WHERE bundle IS NOT NULL AND status_code = ?1 AND status_param1 IS ?2 AND status_param2 IS ?3 AND status_param3 IS ?4
                        ORDER BY received_at ASC",
                )?
                .query_map((status_code, status_param1, status_param2,status_param3), |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()
                .map_err(Into::into)
            })
            .await?;

        for (record, blob) in bundles {
            let bundle = decode_stored(record, &blob)?.into_bundle(status.clone());
            if stream.send(bundle).await.is_err() {
                // The other end is shutting down - get out
                break;
            }
        }

        Ok(())
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self, stream)))]
    async fn poll_pending(
        &self,
        stream: &dyn Sender<Bundle>,
        status: &BundleStatus,
        limit: usize,
    ) -> storage::Result<()> {
        let key = from_status(status);
        let (status_code, status_param1, status_param2) = (key.0, key.1, key.2);
        let limit = limit as i64;

        // Queue-identity match (`BundleStatus::same_queue`): a ForwardPending
        // record's param3 carries its own resolved adjacency, which the
        // caller's queue key cannot name — so it is selected back rather
        // than filtered on, and each bundle's own record is emitted.
        let forward_pending = matches!(status, BundleStatus::ForwardPending { .. });
        let bundles = self
            .read(move |conn| {
                let page = if forward_pending {
                    read_forward_pending_page(conn, &key, limit)
                } else {
                    read_pending_page(conn, &key, limit)
                };
                page.map_err(Into::into)
            })
            .await?;

        for (record, blob, row_param3) in bundles {
            // The status key was encoded once above; only the row-carried
            // adjacency varies per row.
            let row_status = if forward_pending {
                to_status(status_code, status_param1, status_param2, row_param3).ok_or(
                    UnreadableError::Status {
                        record,
                        code: status_code,
                    },
                )?
            } else {
                status.clone()
            };
            let bundle = decode_stored(record, &blob)?.into_bundle(row_status);
            if stream.send(bundle).await.is_err() {
                // The other end is shutting down - get out
                break;
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use hardy_bpa::{
        bundle::{Bundle, BundleMetadata, BundleStatus, Origin},
        storage::{self, MetadataStorage},
        stream::{SendError, Sender},
    };

    use super::{
        PAGE_SIZE, POLL_EXPIRY_SQL, POLL_FORWARD_PENDING_SQL, POLL_PENDING_SQL, SqliteStorage,
        UnreadableError, from_status, to_status,
    };

    /// Test sink that collects items into a `Vec` for assertions.
    struct VecSink<T>(std::sync::Mutex<Vec<T>>);

    impl<T> VecSink<T> {
        fn new() -> Self {
            Self(std::sync::Mutex::new(Vec::new()))
        }

        fn into_inner(self) -> Vec<T> {
            self.0.into_inner().unwrap()
        }
    }

    #[hardy_bpa::async_trait]
    impl<T: Send + Sync + 'static> Sender<T> for VecSink<T> {
        async fn send(&self, item: T) -> Result<(), SendError<T>> {
            self.0.lock().unwrap().push(item);
            Ok(())
        }
    }

    fn make_bundle(dest_service: u64) -> Bundle {
        use hardy_bpv7::{builder::Builder, creation_timestamp::CreationTimestamp, eid::Eid};

        let source: Eid = "ipn:1.0".parse().unwrap();
        let dest: Eid = format!("ipn:2.{dest_service}").parse().unwrap();
        let (raw, _data) = Builder::new(source, dest)
            .with_payload(b"test".to_vec().into())
            .build(CreationTimestamp::now())
            .unwrap();

        // The storage tests below only read `bundle.id()`, so we
        // skip the parse round-trip and use Builder's structural output
        // directly. (Editor-touching tests still need to re-parse for
        // wire-aligned block numbers.)
        Bundle {
            bpv7: raw,
            metadata: BundleMetadata::originated(),
            status: BundleStatus::New,
        }
    }

    // Database runs in WAL journal mode (set at connection setup; the schema
    // copy of the pragma cannot take effect inside the migration transaction).
    #[test]
    fn test_journal_mode_is_wal() {
        let dir = tempfile::tempdir().unwrap();
        let _storage =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true);

        let conn = rusqlite::Connection::open(dir.path().join("test.db")).unwrap();
        let mode: String = conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
    }

    // ForwardAckPending round-trips through the status columns, and
    // reset_peer_ack_pending flips exactly the matching peer's transfers to
    // Waiting.
    #[tokio::test]
    async fn test_forward_ack_pending_roundtrip_and_reset() {
        let dir = tempfile::tempdir().unwrap();
        let storage =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true);

        let mut bundle = make_bundle(1);
        bundle.status = BundleStatus::ForwardAckPending { peer: 7 };
        assert!(storage.insert(&bundle).await.unwrap());

        let got = storage.get(bundle.id()).await.unwrap().unwrap();
        assert_eq!(got.status, BundleStatus::ForwardAckPending { peer: 7 });

        // A different peer's transfer is untouched by the reset
        let mut other = make_bundle(2);
        other.status = BundleStatus::ForwardAckPending { peer: 8 };
        assert!(storage.insert(&other).await.unwrap());

        assert_eq!(storage.reset_peer_ack_pending(7).await.unwrap(), 1);

        let got = storage.get(bundle.id()).await.unwrap().unwrap();
        assert_eq!(got.status, BundleStatus::Waiting);
        let got = storage.get(other.id()).await.unwrap().unwrap();
        assert_eq!(got.status, BundleStatus::ForwardAckPending { peer: 8 });
    }

    // swap_status applies only when every status column matches the expected
    // status, making it the arbiter for outcome-resolution races.
    #[tokio::test]
    async fn test_swap_status_is_conditional() {
        let dir = tempfile::tempdir().unwrap();
        let storage =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true);

        let mut bundle = make_bundle(1);
        bundle.status = BundleStatus::ForwardAckPending { peer: 7 };
        assert!(storage.insert(&bundle).await.unwrap());

        // Wrong peer in the expectation: no swap
        assert!(
            !storage
                .swap_status(
                    bundle.id(),
                    &BundleStatus::ForwardAckPending { peer: 8 },
                    &BundleStatus::Dispatching,
                )
                .await
                .unwrap()
        );

        // Matching expectation: swap applies
        assert!(
            storage
                .swap_status(
                    bundle.id(),
                    &BundleStatus::ForwardAckPending { peer: 7 },
                    &BundleStatus::Dispatching,
                )
                .await
                .unwrap()
        );
        assert_eq!(
            storage.get(bundle.id()).await.unwrap().unwrap().status,
            BundleStatus::Dispatching
        );

        // A duplicate resolution loses
        assert!(
            !storage
                .swap_status(
                    bundle.id(),
                    &BundleStatus::ForwardAckPending { peer: 7 },
                    &BundleStatus::Dispatching,
                )
                .await
                .unwrap()
        );

        // A deleted bundle swaps nothing
        storage.tombstone(bundle.id()).await.unwrap();
        assert!(
            !storage
                .swap_status(
                    bundle.id(),
                    &BundleStatus::Dispatching,
                    &BundleStatus::Waiting,
                )
                .await
                .unwrap()
        );
    }

    // tombstone_if removes the bundle only when every status column matches
    // the expected status: the terminal arbiter for outcome-resolution races.
    #[tokio::test]
    async fn test_tombstone_if_is_conditional() {
        let dir = tempfile::tempdir().unwrap();
        let storage =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true);

        let mut bundle = make_bundle(1);
        bundle.status = BundleStatus::ForwardAckPending { peer: 7 };
        assert!(storage.insert(&bundle).await.unwrap());

        // Wrong peer in the expectation: not tombstoned
        assert!(
            !storage
                .tombstone_if(bundle.id(), &BundleStatus::ForwardAckPending { peer: 8 })
                .await
                .unwrap()
        );
        assert!(storage.get(bundle.id()).await.unwrap().is_some());

        // Matching expectation: tombstoned
        assert!(
            storage
                .tombstone_if(bundle.id(), &BundleStatus::ForwardAckPending { peer: 7 })
                .await
                .unwrap()
        );
        assert!(storage.get(bundle.id()).await.unwrap().is_none());

        // A duplicate resolution loses
        assert!(
            !storage
                .tombstone_if(bundle.id(), &BundleStatus::ForwardAckPending { peer: 7 })
                .await
                .unwrap()
        );
    }

    // SQL-01: Database is created at the configured path.
    #[tokio::test]
    async fn test_configuration_custom_db_dir() {
        let dir = tempfile::tempdir().unwrap();
        let _store =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true);

        let db_path = dir.path().join("test.db");
        assert!(
            db_path.exists(),
            "database file should be created at configured path"
        );
    }

    // SQL-04: Concurrent writers do not panic or deadlock.
    #[tokio::test]
    async fn test_concurrency_no_sqlite_busy() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(SqliteStorage::new(
            Some(dir.path().to_path_buf()),
            Some("test.db".into()),
            true,
        ));

        // Create all bundles upfront so we can capture their IDs for verification
        let bundles: Vec<_> = (0..10).map(make_bundle).collect();
        let ids: Vec<_> = bundles.iter().map(|b| b.id().clone()).collect();

        let mut handles = Vec::new();
        for bundle in bundles {
            let store = store.clone();
            handles.push(tokio::spawn(async move {
                store.insert(&bundle).await.unwrap();
            }));
        }

        for handle in handles {
            handle.await.unwrap();
        }

        // Verify all 10 were inserted by reading them back
        for (i, id) in ids.iter().enumerate() {
            let result = store.get(id).await.unwrap();
            assert!(result.is_some(), "bundle {i} should exist");
        }
    }

    // Rewrites the record holding `bundle`, in the database under `dir`,
    // with `set`, an SQL assignment list, and returns the record's id.
    fn damage(dir: &std::path::Path, bundle: &Bundle, set: &str) -> i64 {
        let conn = rusqlite::Connection::open(dir.join("test.db")).unwrap();
        let key = serde_json::to_vec(bundle.id()).unwrap();
        conn.execute(
            &format!("UPDATE bundles SET {set} WHERE bundle_id = ?1"),
            [&key],
        )
        .unwrap();
        conn.query_row(
            "SELECT id FROM bundles WHERE bundle_id = ?1",
            [&key],
            |row| row.get(0),
        )
        .unwrap()
    }

    // The unreadable record a store call failed on.
    fn unreadable(e: storage::Error) -> UnreadableError {
        *e.downcast::<UnreadableError>()
            .expect("the call fails on an unreadable record")
    }

    // SQL-05: A record whose stored bundle does not decode fails the reads
    // that meet it, recovery's included, and is left in place, still marked.
    #[tokio::test]
    async fn a_record_whose_bundle_does_not_decode_fails_and_stays() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true);

        let bundle = make_bundle(0);
        assert!(store.insert(&bundle).await.unwrap());
        let record = damage(dir.path(), &bundle, "bundle = X'DEADBEEF'");

        let error = store.get(bundle.id()).await.expect_err("get fails");
        assert!(matches!(
            unreadable(error),
            UnreadableError::Bundle { record: r, .. } if r == record
        ));

        store.start_recovery().await;
        let error = store
            .confirm_exists(bundle.id())
            .await
            .expect_err("confirm_exists fails");
        assert!(matches!(
            unreadable(error),
            UnreadableError::Bundle { record: r, .. } if r == record
        ));
        assert_eq!(live_and_marked(dir.path()), (1, 1));
    }

    // A live record with no status code fails the read that meets it.
    #[tokio::test]
    async fn get_fails_on_a_record_with_no_status_code() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true);

        let bundle = make_bundle(0);
        assert!(store.insert(&bundle).await.unwrap());
        let record = damage(dir.path(), &bundle, "status_code = NULL");

        let error = store.get(bundle.id()).await.expect_err("get fails");
        assert!(matches!(
            unreadable(error),
            UnreadableError::NoStatus { record: r } if r == record
        ));
    }

    // A record whose status does not decode fails the poll that meets it.
    #[tokio::test]
    async fn poll_expiry_fails_on_a_status_it_cannot_read() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true);

        let bundle = make_bundle(0);
        assert!(store.insert(&bundle).await.unwrap());
        let record = damage(dir.path(), &bundle, "status_code = 99");

        let error = store
            .poll_expiry(&VecSink::new())
            .await
            .expect_err("poll_expiry fails");
        assert!(matches!(
            unreadable(error),
            UnreadableError::Status { record: r, code: 99 } if r == record
        ));
    }

    // SQL-06: Waiting queue is invalidated when bundle status changes.
    #[tokio::test]
    async fn test_waiting_queue_invalidation() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true);

        // Insert a bundle with Waiting status
        let mut bundle = make_bundle(0);
        bundle.status = BundleStatus::Waiting;
        assert!(store.insert(&bundle).await.unwrap());

        // Poll waiting — should return the bundle (populates waiting_queue)
        let sink = VecSink::new();
        store.poll_waiting(&sink).await.unwrap();
        assert_eq!(sink.into_inner().len(), 1, "should poll 1 waiting bundle");

        // Claim the bundle to Dispatching
        assert!(
            store
                .swap_status(
                    bundle.id(),
                    &BundleStatus::Waiting,
                    &BundleStatus::Dispatching
                )
                .await
                .unwrap()
        );

        // Poll waiting again — should return nothing
        let sink = VecSink::new();
        store.poll_waiting(&sink).await.unwrap();
        assert_eq!(
            sink.into_inner().len(),
            0,
            "waiting queue should be empty after status change"
        );
    }

    // DispatchPending survives a store/load round-trip and is polled by
    // poll_pending, but a bundle claimed on to Dispatching no longer is.
    #[tokio::test]
    async fn test_dispatch_pending_round_trip_and_poll() {
        let dir = tempfile::tempdir().unwrap();
        let storage =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true);

        let mut bundle = make_bundle(1);
        bundle.status = BundleStatus::DispatchPending;
        assert!(storage.insert(&bundle).await.unwrap());
        assert_eq!(
            storage.get(bundle.id()).await.unwrap().unwrap().status,
            BundleStatus::DispatchPending
        );

        let sink = VecSink::new();
        storage
            .poll_pending(&sink, &BundleStatus::DispatchPending, 16)
            .await
            .unwrap();
        assert_eq!(sink.into_inner().len(), 1, "queued bundle should be polled");

        // The dispatch consumer's claim: once Dispatching, the channel
        // poller's poll_pending must no longer recover it.
        assert!(
            storage
                .swap_status(
                    bundle.id(),
                    &BundleStatus::DispatchPending,
                    &BundleStatus::Dispatching,
                )
                .await
                .unwrap()
        );
        let sink = VecSink::new();
        storage
            .poll_pending(&sink, &BundleStatus::DispatchPending, 16)
            .await
            .unwrap();
        assert_eq!(
            sink.into_inner().len(),
            0,
            "claimed bundle must not be recovered as pending"
        );
    }

    // DeliverPending and DeliveryAckPending round-trip through the status
    // columns; the delivery channel's poll_pending recovers only queued
    // (DeliverPending) bundles for exactly the matching service; and
    // reset_service_queue re-parks exactly that service's queued bundles to
    // WaitingForService, leaving the in-flight (DeliveryAckPending) one
    // alone.
    #[tokio::test]
    async fn test_delivery_statuses_roundtrip_poll_and_reset() {
        let dir = tempfile::tempdir().unwrap();
        let storage =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true);

        let service: hardy_bpv7::eid::Eid = "ipn:1.7".parse().unwrap();
        let other_service: hardy_bpv7::eid::Eid = "ipn:1.8".parse().unwrap();

        let mut queued = make_bundle(1);
        queued.status = BundleStatus::DeliverPending {
            service: service.clone(),
        };
        assert!(storage.insert(&queued).await.unwrap());
        assert_eq!(
            storage.get(queued.id()).await.unwrap().unwrap().status,
            BundleStatus::DeliverPending {
                service: service.clone()
            }
        );

        let mut in_flight = make_bundle(2);
        in_flight.status = BundleStatus::DeliveryAckPending {
            service: service.clone(),
        };
        assert!(storage.insert(&in_flight).await.unwrap());
        assert_eq!(
            storage.get(in_flight.id()).await.unwrap().unwrap().status,
            BundleStatus::DeliveryAckPending {
                service: service.clone()
            }
        );

        // Another service's queued bundle: invisible to this service's
        // channel poll and untouched by its sweep.
        let mut other = make_bundle(3);
        other.status = BundleStatus::DeliverPending {
            service: other_service.clone(),
        };
        assert!(storage.insert(&other).await.unwrap());

        // The channel poller recovers exactly the one queued bundle for the
        // service — never the in-flight one, never another service's.
        let sink = VecSink::new();
        storage
            .poll_pending(
                &sink,
                &BundleStatus::DeliverPending {
                    service: service.clone(),
                },
                16,
            )
            .await
            .unwrap();
        let polled = sink.into_inner();
        assert_eq!(polled.len(), 1, "exactly the queued bundle is recoverable");
        assert_eq!(polled[0].id(), queued.id());

        // Unregistration sweep: queued → WaitingForService (same service
        // key), in-flight and other-service bundles untouched.
        assert_eq!(storage.reset_service_queue(&service).await.unwrap(), 1);
        assert_eq!(
            storage.get(queued.id()).await.unwrap().unwrap().status,
            BundleStatus::WaitingForService {
                service: service.clone()
            }
        );
        assert_eq!(
            storage.get(in_flight.id()).await.unwrap().unwrap().status,
            BundleStatus::DeliveryAckPending { service }
        );
        assert_eq!(
            storage.get(other.id()).await.unwrap().unwrap().status,
            BundleStatus::DeliverPending {
                service: other_service
            }
        );
    }

    // The poll_pending page query must be served in index order: a plan
    // with a TEMP B-TREE re-sorts the whole backlog per drain page, an
    // O(B^2) drain in exactly the overload regime the poller exists for
    // (see schemas/02_poll_pending_index.sql for the index rationale).
    #[test]
    fn poll_pending_plan_has_no_temp_btree() {
        let dir = tempfile::tempdir().unwrap();
        let _storage =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true);

        let conn = rusqlite::Connection::open(dir.path().join("test.db")).unwrap();
        let plan: Vec<String> = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {POLL_PENDING_SQL}"))
            .unwrap()
            .query_map(
                rusqlite::params![8i64, None::<i64>, None::<i64>, Some("ipn:60.3"), 16isize],
                |row| row.get::<_, String>(3),
            )
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(
            !plan.iter().any(|step| step.contains("TEMP B-TREE")),
            "poll_pending plan sorts out of index: {plan:?}"
        );

        // The ForwardPending shape leaves status_param3 unconstrained; the
        // index orders received_at ahead of status_param3 so this plan must
        // also sort in-index.
        let plan: Vec<String> = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {POLL_FORWARD_PENDING_SQL}"))
            .unwrap()
            .query_map(
                rusqlite::params![2i64, Some(60i64), Some(3i64), 16isize],
                |row| row.get::<_, String>(3),
            )
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(
            !plan.iter().any(|step| step.contains("TEMP B-TREE")),
            "forward-pending poll plan sorts out of index: {plan:?}"
        );
    }

    // The on-disk status numbering is frozen: every row in an existing
    // database is a copy of this table, so renumbering a variant silently
    // corrupts it. Never renumber — retire codes and append new ones.
    #[test]
    fn status_codec_numbering_is_frozen() {
        let service: hardy_bpv7::eid::Eid = "ipn:60.3".parse().unwrap();
        let source: hardy_bpv7::eid::Eid = "ipn:60.4".parse().unwrap();
        let timestamp = hardy_bpv7::creation_timestamp::CreationTimestamp::from_parts(
            Some(hardy_bpv7::dtn_time::DtnTime::new(1234)),
            5,
        );

        let frozen = [
            (BundleStatus::New, (0, None, None, None)),
            (BundleStatus::Waiting, (1, None, None, None)),
            (
                BundleStatus::ForwardPending {
                    peer: 7,
                    queue: 2,
                    next_hop: service.clone(),
                },
                (2, Some(7), Some(2), Some(service.to_string())),
            ),
            (
                BundleStatus::AduFragment {
                    source: source.clone(),
                    timestamp: timestamp.clone(),
                },
                (3, Some(1234), Some(5), Some(source.to_string())),
            ),
            (BundleStatus::Dispatching, (4, None, None, None)),
            (
                BundleStatus::WaitingForService {
                    service: service.clone(),
                },
                (5, None, None, Some(service.to_string())),
            ),
            (
                BundleStatus::ForwardAckPending { peer: 7 },
                (6, Some(7), None, None),
            ),
            (BundleStatus::DispatchPending, (7, None, None, None)),
            (
                BundleStatus::DeliverPending {
                    service: service.clone(),
                },
                (8, None, None, Some(service.to_string())),
            ),
            (
                BundleStatus::DeliveryAckPending {
                    service: service.clone(),
                },
                (9, None, None, Some(service.to_string())),
            ),
        ];

        for (status, expected) in frozen {
            let (code, p1, p2, p3) = from_status(&status);
            assert_eq!(
                (code, p1, p2, p3.clone()),
                expected,
                "on-disk encoding of {status:?} must never change"
            );
            assert_eq!(
                to_status(code, p1, p2, p3),
                Some(status),
                "the codec must round-trip its own encoding"
            );
        }
    }

    // The entries `index` holds, counted from the index's own pages.
    fn index_entries(conn: &rusqlite::Connection, index: &str) -> i64 {
        conn.query_row(
            "SELECT sum(ncell) FROM dbstat WHERE name = ?1 AND pagetype = 'leaf'",
            [index],
            |row| row.get(0),
        )
        .unwrap()
    }

    // A tombstone keeps its row, so that its id still refuses a replay,
    // but leaves both secondary indexes: neither the expiry poll nor a
    // status-keyed query ever walks past it.
    #[tokio::test]
    async fn test_tombstones_leave_the_secondary_indexes() {
        let dir = tempfile::tempdir().unwrap();
        let storage =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true);

        let mut live = make_bundle(1);
        live.status = BundleStatus::Waiting;
        assert!(storage.insert(&live).await.unwrap());
        let mut dead = make_bundle(2);
        dead.status = BundleStatus::Waiting;
        assert!(storage.insert(&dead).await.unwrap());

        let conn = rusqlite::Connection::open(dir.path().join("test.db")).unwrap();
        assert_eq!(index_entries(&conn, "idx_bundles_expiry"), 2);
        assert_eq!(index_entries(&conn, "idx_bundles_status_received"), 2);

        storage.tombstone(dead.id()).await.unwrap();
        assert_eq!(index_entries(&conn, "idx_bundles_expiry"), 1);
        assert_eq!(index_entries(&conn, "idx_bundles_status_received"), 1);

        // The row itself stays, and refuses the bundle's replay.
        let rows: i64 = conn
            .query_row("SELECT count(*) FROM bundles", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 2);
        assert!(!storage.insert(&dead).await.unwrap());
    }

    // The expiry poll's own SQL is served by the live-row expiry index, in
    // index order: were the planner unable to prove the index's predicate
    // from the query, it would scan the table and sort instead.
    #[test]
    fn poll_expiry_plan_uses_the_live_row_index() {
        let dir = tempfile::tempdir().unwrap();
        let _storage =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true);

        let conn = rusqlite::Connection::open(dir.path().join("test.db")).unwrap();
        let plan: Vec<String> = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {POLL_EXPIRY_SQL}"))
            .unwrap()
            .query_map(rusqlite::params!["", 0i64, PAGE_SIZE as i64, 0i64], |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            plan,
            ["SEARCH bundles USING INDEX idx_bundles_expiry (expiry>?)"]
        );
    }

    // A claimed batch whose records were all tombstoned after they were
    // marked holds no orphan, and the sweep goes on to the next batch: the
    // orphans behind it are still reported and removed.
    #[tokio::test]
    async fn remove_unconfirmed_sweeps_past_a_batch_tombstoned_since_marking() {
        let dir = tempfile::tempdir().unwrap();
        let storage =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true);

        // One full claim batch, inserted first so it holds the lowest row ids
        // and is claimed first, then one orphan behind it
        let tombstoned: Vec<_> = (0..PAGE_SIZE as u64).map(make_bundle).collect();
        for bundle in &tombstoned {
            assert!(storage.insert(bundle).await.unwrap());
        }
        let mut orphan = make_bundle(PAGE_SIZE as u64);
        orphan.status = BundleStatus::ForwardAckPending { peer: 3 };
        assert!(storage.insert(&orphan).await.unwrap());

        storage.start_recovery().await;
        for bundle in &tombstoned {
            storage.tombstone(bundle.id()).await.unwrap();
        }

        let sink = VecSink::new();
        storage.remove_unconfirmed(&sink).await.unwrap();
        let reported: Vec<_> = sink
            .into_inner()
            .into_iter()
            .map(|b| (b.id().clone(), b.status))
            .collect();
        assert_eq!(
            reported,
            [(
                orphan.id().clone(),
                BundleStatus::ForwardAckPending { peer: 3 }
            )]
        );
        assert!(storage.get(orphan.id()).await.unwrap().is_none());
    }

    // Counts the records still holding a bundle, and the marks, in the
    // database under `dir`.
    fn live_and_marked(dir: &std::path::Path) -> (i64, i64) {
        let conn = rusqlite::Connection::open(dir.join("test.db")).unwrap();
        let count = |sql| conn.query_row(sql, [], |row| row.get(0)).unwrap();
        (
            count("SELECT count(*) FROM bundles WHERE bundle IS NOT NULL"),
            count("SELECT count(*) FROM unconfirmed_bundles"),
        )
    }

    // An orphan whose status does not decode fails the sweep before anything
    // in its page is claimed or tombstoned: no orphan is reported, none is
    // removed, and every mark remains.
    #[tokio::test]
    async fn remove_unconfirmed_fails_on_a_status_it_cannot_read_and_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let storage =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true);

        let orphan = make_bundle(1);
        let damaged = make_bundle(2);
        for bundle in [&orphan, &damaged] {
            assert!(storage.insert(bundle).await.unwrap());
        }
        let record = damage(dir.path(), &damaged, "status_code = 99");

        storage.start_recovery().await;
        let sink = VecSink::new();
        let error = storage
            .remove_unconfirmed(&sink)
            .await
            .expect_err("the sweep fails");
        assert!(matches!(
            unreadable(error),
            UnreadableError::Status { record: r, code: 99 } if r == record
        ));
        assert!(sink.into_inner().is_empty());
        assert_eq!(live_and_marked(dir.path()), (2, 2));
    }

    // A record whose status does not decode fails its confirmation and is
    // left as it was: its status unchanged and its mark in place.
    #[tokio::test]
    async fn confirm_exists_fails_on_a_status_it_cannot_read_and_keeps_the_mark() {
        let dir = tempfile::tempdir().unwrap();
        let storage =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true);

        let mut bundle = make_bundle(1);
        bundle.status = BundleStatus::ForwardAckPending { peer: 3 };
        assert!(storage.insert(&bundle).await.unwrap());
        let record = damage(dir.path(), &bundle, "status_code = 99");

        storage.start_recovery().await;
        let error = storage
            .confirm_exists(bundle.id())
            .await
            .expect_err("confirm_exists fails");
        assert!(matches!(
            unreadable(error),
            UnreadableError::Status { record: r, code: 99 } if r == record
        ));
        let code: i64 = rusqlite::Connection::open(dir.path().join("test.db"))
            .unwrap()
            .query_row(
                "SELECT status_code FROM bundles WHERE id = ?1",
                [record],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(code, 99);
        assert_eq!(live_and_marked(dir.path()), (1, 1));
    }

    // A sweep over more orphans than one page reports every one, in the
    // order they were stored, and removes them all.
    #[tokio::test]
    async fn remove_unconfirmed_reports_every_page_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let storage =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true);

        let orphans: Vec<_> = (0..PAGE_SIZE as u64 + 3).map(make_bundle).collect();
        for bundle in &orphans {
            assert!(storage.insert(bundle).await.unwrap());
        }

        storage.start_recovery().await;
        let sink = VecSink::new();
        storage.remove_unconfirmed(&sink).await.unwrap();
        let reported: Vec<_> = sink
            .into_inner()
            .into_iter()
            .map(|b| b.id().to_string())
            .collect();
        let stored: Vec<_> = orphans.iter().map(|b| b.id().to_string()).collect();
        assert_eq!(reported, stored);
        assert_eq!(live_and_marked(dir.path()), (0, 0));
    }

    // A claimed page of the waiting queue whose records were all tombstoned
    // after they were queued holds no bundle, and the poll goes on to the
    // next page: the bundle waiting behind it is still returned.
    #[tokio::test]
    async fn poll_waiting_reads_past_a_page_tombstoned_since_queueing() {
        use time::{Duration, OffsetDateTime};

        let dir = tempfile::tempdir().unwrap();
        let storage =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true);

        // A consumer that has gone: the poll queues every waiting record,
        // claims the first page, and stops at its first send
        struct Gone;
        #[hardy_bpa::async_trait]
        impl Sender<Bundle> for Gone {
            async fn send(&self, item: Bundle) -> Result<(), SendError<Bundle>> {
                Err(SendError(item))
            }
        }

        // Received a second apart, so the queue's received_at order is fixed:
        // two pages, then the last bundle
        let start = OffsetDateTime::now_utc();
        let waiting: Vec<_> = (0..2 * PAGE_SIZE as u64 + 1)
            .map(|n| {
                let mut bundle = make_bundle(n);
                bundle.metadata =
                    BundleMetadata::new(start + Duration::seconds(n as i64), Origin::Originated);
                bundle.status = BundleStatus::Waiting;
                bundle
            })
            .collect();
        for bundle in &waiting {
            assert!(storage.insert(bundle).await.unwrap());
        }
        storage.poll_waiting(&Gone).await.unwrap();
        let queued: i64 = rusqlite::Connection::open(dir.path().join("test.db"))
            .unwrap()
            .query_row("SELECT count(*) FROM waiting_queue", [], |row| row.get(0))
            .unwrap();
        assert_eq!(queued, PAGE_SIZE as i64 + 1);

        // The second page and the last bundle are still queued. Tombstone
        // both pages, so the next poll's first claimed page holds nothing
        // live and the refresh queues none of the first page again
        for bundle in &waiting[..2 * PAGE_SIZE] {
            storage.tombstone(bundle.id()).await.unwrap();
        }

        let sink = VecSink::new();
        storage.poll_waiting(&sink).await.unwrap();
        let polled: Vec<_> = sink
            .into_inner()
            .into_iter()
            .map(|b| b.id().clone())
            .collect();
        assert_eq!(polled, [waiting[2 * PAGE_SIZE].id().clone()]);
    }

    // The secondary indexes on `bundles` are exactly the two live-row
    // indexes: every other one is a cost on each write that no query
    // repays.
    #[test]
    fn bundles_has_only_the_live_row_indexes() {
        let dir = tempfile::tempdir().unwrap();
        let _storage =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true);

        let conn = rusqlite::Connection::open(dir.path().join("test.db")).unwrap();
        let indexes: Vec<(String, bool)> = conn
            .prepare(
                "SELECT name, partial FROM pragma_index_list('bundles')
                    WHERE origin = 'c' ORDER BY name",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            indexes,
            [
                ("idx_bundles_expiry".to_string(), true),
                ("idx_bundles_status_received".to_string(), true),
            ]
        );
    }
}
