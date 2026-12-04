use std::{
    fmt::{self, Debug, Display, Formatter},
    fs::create_dir_all,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};

use hardy_bpa::{
    async_trait,
    bundle::{Bundle, BundleStatus, StoredBundle, StoredBundleRef},
    storage::{self, ConfirmResponse, MetadataStorage},
    stream::Sender,
};
use hardy_bpv7::{
    bundle::Id,
    creation_timestamp::CreationTimestamp,
    dtn_time::DtnTime,
    eid::{self, Eid},
};
use rusqlite::{
    Connection, ErrorCode, OpenFlags, OptionalExtension, Row,
    types::Value,
    vtab::array::{Array, load_module},
};
use serde_json::{from_slice, to_vec};
use time::UtcOffset;
#[cfg(feature = "instrument")]
use tracing::instrument;
use tracing::{debug, info, warn};

use super::{Error, migrate::migrate, reader_pool::ReaderPool, writer::Writer};

const DEFAULT_DB_NAME: &str = "metadata.db";

/// Twice the write statements the store prepares, so none is ever evicted
/// and prepared again.
const WRITER_STATEMENTS: usize = 32;

const PAGE_SIZE: usize = 64;

// A page of nothing would end every paged loop at once.
const _: () = assert!(PAGE_SIZE > 0);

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
    ///
    /// # Errors
    ///
    /// Returns [`enum@Error`] if the directory or database can't be created or
    /// opened, the schema check refuses the store
    /// ([`Error::Migration`]), or the writer's threads can't start.
    pub fn new(
        db_dir: Option<PathBuf>,
        db_name: Option<String>,
        upgrade: bool,
    ) -> Result<Self, Error> {
        let db_dir = db_dir.unwrap_or_else(default_db_dir);
        let db_name = db_name.as_deref().unwrap_or(DEFAULT_DB_NAME);

        create_dir_all(&db_dir).map_err(|source| Error::CreateDir {
            dir: db_dir.clone(),
            source,
        })?;

        let path = db_dir.join(db_name);

        info!("Using database: {}", path.display());

        Ok(Self {
            writer: Writer::new(open_write_connection(&path, upgrade)?, &path)?,
            readers: Arc::new(ReaderPool::new(path)),
        })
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

impl Debug for SqliteStorage {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("SqliteStorage")
            .field("path", &self.readers.path())
            .finish_non_exhaustive()
    }
}

fn open_write_connection(path: &Path, mut upgrade: bool) -> Result<Connection, Error> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let mut connection = match Connection::open_with_flags(path, flags) {
        Err(e) if e.sqlite_error_code() == Some(ErrorCode::CannotOpen) => {
            upgrade = true;
            Connection::open_with_flags(path, flags | OpenFlags::SQLITE_OPEN_CREATE)
        }
        r => r,
    }
    .map_err(|source| Error::Open {
        path: path.to_path_buf(),
        source,
    })?;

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
        .map_err(Error::Prepare)?;

    load_module(&connection).map_err(Error::ArrayModule)?;

    connection.set_prepared_statement_cache_capacity(WRITER_STATEMENTS);

    migrate(&mut connection, upgrade)?;

    Ok(connection)
}

/// A status as its code and three parameters. Codes are append-only, never
/// renumbered (`status_codec_numbering_is_frozen` pins them).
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

/// A record's status columns as stored. `status_param3` is bytes because
/// TEXT in a STRICT table is not necessarily valid UTF-8.
struct StoredStatus {
    code: Option<i64>,
    param1: Option<i64>,
    param2: Option<i64>,
    param3: Option<Vec<u8>>,
}

impl StoredStatus {
    /// Reads the four `status_*` columns by name.
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            code: row.get("status_code")?,
            param1: row.get("status_param1")?,
            param2: row.get("status_param2")?,
            param3: row
                .get_ref("status_param3")?
                .as_bytes_or_null()?
                .map(<[u8]>::to_vec),
        })
    }
}

/// Decodes record `record`'s status. A parameter the status code does not
/// use is ignored.
fn to_status(record: i64, stored: StoredStatus) -> Result<BundleStatus, UnreadableError> {
    let Some(code) = stored.code else {
        return Err(UnreadableError::NoStatusCode { record });
    };
    let params = Params { record, code };
    let param3 = stored.param3.as_deref();
    Ok(match code {
        0 => BundleStatus::New,
        1 => BundleStatus::Waiting,
        2 => BundleStatus::ForwardPending {
            peer: params.u32(1, stored.param1)?,
            queue: params.u32(2, stored.param2)?,
            next_hop: params.eid(param3)?,
        },
        3 => {
            let source = params.eid(param3)?;
            // The inverse of `from_status`'s `as i64`.
            let creation_time = stored
                .param1
                .filter(|&ms| ms != 0)
                .map(|ms| DtnTime::new(ms as u64));
            let sequence_number = params.present(2, stored.param2)? as u64;
            BundleStatus::AduFragment {
                source,
                timestamp: CreationTimestamp::from_parts(creation_time, sequence_number),
            }
        }
        4 => BundleStatus::Dispatching,
        5 => BundleStatus::WaitingForService {
            service: params.eid(param3)?,
        },
        6 => BundleStatus::ForwardAckPending {
            peer: params.u32(1, stored.param1)?,
        },
        7 => BundleStatus::DispatchPending,
        8 => BundleStatus::DeliverPending {
            service: params.eid(param3)?,
        },
        9 => BundleStatus::DeliveryAckPending {
            service: params.eid(param3)?,
        },
        _ => return Err(UnreadableError::UnknownStatusCode { record, code }),
    })
}

/// The parameters of record `record`'s status, whose code is `code`.
struct Params {
    record: i64,
    code: i64,
}

impl Params {
    fn present(&self, param: u8, value: Option<i64>) -> Result<i64, UnreadableError> {
        value.ok_or(UnreadableError::MissingParam {
            record: self.record,
            code: self.code,
            param,
        })
    }

    fn u32(&self, param: u8, value: Option<i64>) -> Result<u32, UnreadableError> {
        let value = self.present(param, value)?;
        u32::try_from(value).map_err(|_| UnreadableError::ParamOutOfRange {
            record: self.record,
            code: self.code,
            param,
            value,
        })
    }

    fn eid(&self, param3: Option<&[u8]>) -> Result<Eid, UnreadableError> {
        let record = self.record;
        let param3 = param3.ok_or(UnreadableError::MissingParam {
            record,
            code: self.code,
            param: 3,
        })?;
        let param3 =
            str::from_utf8(param3).map_err(|_| UnreadableError::Param3NotUtf8 { record })?;
        param3
            .parse()
            .map_err(|source| UnreadableError::Param3NotEid { record, source })
    }
}

/// A stored record that cannot be read, naming the record and what failed.
/// A change to how a status or a bundle is stored must come with a
/// migration, which stops an older build opening the store, so an
/// unreadable record means the store is damaged. The call fails, changing
/// nothing, and the record is left as it is for the operator to repair.
#[derive(thiserror::Error)]
enum UnreadableError {
    /// The stored bundle is not the JSON this build writes.
    #[error("metadata record {record} cannot be read: its stored bundle does not decode: {source}")]
    Bundle {
        record: i64,
        source: serde_json::Error,
    },
    /// The record holds a bundle but its status code is NULL.
    #[error("metadata record {record} cannot be read: it holds a bundle but no status code")]
    NoStatusCode { record: i64 },
    /// The status code is not one this build writes.
    #[error("metadata record {record} cannot be read: status code {code} is unknown")]
    UnknownStatusCode { record: i64, code: i64 },
    /// A parameter the status code needs is NULL.
    #[error(
        "metadata record {record} cannot be read: status code {code} has no status_param{param}"
    )]
    MissingParam { record: i64, code: i64, param: u8 },
    /// A numeric parameter does not fit the field it decodes into.
    #[error(
        "metadata record {record} cannot be read: status_param{param} is {value}, out of range for status code {code}"
    )]
    ParamOutOfRange {
        record: i64,
        code: i64,
        param: u8,
        value: i64,
    },
    /// The text parameter holds bytes that are not UTF-8.
    #[error("metadata record {record} cannot be read: status_param3 is not UTF-8")]
    Param3NotUtf8 { record: i64 },
    /// The text parameter does not parse as an EID.
    #[error("metadata record {record} cannot be read: status_param3 is not an EID: {source}")]
    Param3NotEid { record: i64, source: eid::Error },
}

// The BPA stops on a storage error with `trace_expect`, which prints the
// error's `Debug`, so the operator reads the sentence that names the record.
impl Debug for UnreadableError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        Display::fmt(self, f)
    }
}

fn decode_stored(record: i64, blob: &[u8]) -> Result<StoredBundle, UnreadableError> {
    from_slice(blob).map_err(|source| UnreadableError::Bundle { record, source })
}

/// A record read by name from `id`, `bundle` and the four `status_*` columns,
/// which every query building one must select.
struct RecordRow {
    id: i64,
    blob: Vec<u8>,
    status: StoredStatus,
}

impl TryFrom<&Row<'_>> for RecordRow {
    type Error = rusqlite::Error;

    fn try_from(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get("id")?,
            blob: row.get("bundle")?,
            status: StoredStatus::read(row)?,
        })
    }
}

impl RecordRow {
    fn decode(self) -> Result<Bundle, UnreadableError> {
        let stored = decode_stored(self.id, &self.blob)?;
        Ok(stored.into_bundle(to_status(self.id, self.status)?))
    }
}

const SELECT_RECORD_SQL: &str = "SELECT id, bundle, status_code, status_param1, status_param2, status_param3 FROM bundles WHERE bundle_id = ?1 AND bundle IS NOT NULL LIMIT 1";

fn read_pending_page(
    conn: &Connection,
    key: &StatusColumns,
    limit: i64,
) -> rusqlite::Result<Vec<RecordRow>> {
    let (code, param1, param2, param3) = key;
    conn.prepare_cached(POLL_PENDING_SQL)?
        .query_map((code, param1, param2, param3, limit), |row| {
            RecordRow::try_from(row)
        })?
        .collect()
}

fn read_forward_pending_page(
    conn: &Connection,
    key: &StatusColumns,
    limit: i64,
) -> rusqlite::Result<Vec<RecordRow>> {
    let (code, param1, param2, _) = key;
    conn.prepare_cached(POLL_FORWARD_PENDING_SQL)?
        .query_map((code, param1, param2, limit), |row| {
            RecordRow::try_from(row)
        })?
        .collect()
}

// Claims the lowest page of marks by deleting them. Hoisted so the plan
// pin test below EXPLAINs the exact production SQL.
const CLAIM_MARKS_SQL: &str = "DELETE FROM unconfirmed_bundles
    WHERE id IN (SELECT id FROM unconfirmed_bundles ORDER BY id LIMIT ?1)
    RETURNING id";

// The poll_expiry page, hoisted so the plan pin test below EXPLAINs the
// exact production SQL. Its `bundle IS NOT NULL` term is what lets the
// planner use idx_bundles_expiry, which holds live rows only.
const POLL_EXPIRY_SQL: &str = "SELECT expiry, id, bundle, status_code, status_param1, status_param2, status_param3 FROM bundles
    WHERE bundle IS NOT NULL AND status_code IS NOT ?4 AND (expiry, id) > (?1, ?2)
    ORDER BY expiry ASC, id ASC
    LIMIT ?3";

// The poll_pending page shapes, hoisted so the plan pin test below EXPLAINs
// the exact production SQL.
const POLL_PENDING_SQL: &str = "SELECT id, bundle, status_code, status_param1, status_param2, status_param3 FROM bundles
    WHERE bundle IS NOT NULL AND status_code = ?1 AND status_param1 IS ?2 AND status_param2 IS ?3 AND status_param3 IS ?4
    ORDER BY received_at ASC
    LIMIT ?5";

/// The poll_pending page shape that leaves `status_param3` open. The status
/// index orders `received_at` before `status_param3`, so this shape is still
/// served in index order.
const POLL_FORWARD_PENDING_SQL: &str =
    "SELECT id, bundle, status_code, status_param1, status_param2, status_param3 FROM bundles
    WHERE bundle IS NOT NULL AND status_code = ?1 AND status_param1 IS ?2 AND status_param2 IS ?3
    ORDER BY received_at ASC
    LIMIT ?4";

#[async_trait]
impl MetadataStorage for SqliteStorage {
    #[cfg_attr(feature = "instrument", instrument(skip_all,fields(bundle.id = %bundle_id)))]
    async fn get(&self, bundle_id: &Id) -> storage::Result<Option<Bundle>> {
        let id = to_vec(bundle_id)?;
        let record = self
            .read(move |conn| {
                conn.prepare_cached(SELECT_RECORD_SQL)?
                    .query_row((&id,), |row| RecordRow::try_from(row))
                    .optional()
                    .map_err(Into::into)
            })
            .await?;
        Ok(record.map(RecordRow::decode).transpose()?)
    }

    #[cfg_attr(feature = "instrument", instrument(skip_all,fields(bundle.id = %bundle.id())))]
    async fn insert(&self, bundle: &Bundle) -> storage::Result<bool> {
        // Normalized to UTC: rusqlite stores the offset, and the TEXT columns
        // sort lexicographically.
        let expiry = bundle.expiry().to_offset(UtcOffset::UTC);
        let received_at = bundle.metadata.received_at().to_offset(UtcOffset::UTC);
        let (status_code, status_param1, status_param2, status_param3) =
            from_status(&bundle.status);
        let id = to_vec(bundle.id())?;
        let bundle = to_vec(&StoredBundleRef::from(bundle))?;
        self.write(move |conn| {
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
        let id = to_vec(bundle_id)?;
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
        let id = to_vec(bundle_id)?;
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
        let id = to_vec(bundle_id)?;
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
    async fn start_recovery(&self) -> storage::Result<()> {
        self.write(move |conn| {
            conn.execute_batch("INSERT OR IGNORE INTO unconfirmed_bundles (id) SELECT id FROM bundles WHERE bundle IS NOT NULL")
            .map_err(Into::into)
        })
        .await
    }

    #[cfg_attr(feature = "instrument", instrument(skip_all,fields(bundle.id = %bundle_id)))]
    async fn confirm_exists(&self, bundle_id: &Id) -> storage::Result<Option<ConfirmResponse>> {
        let id = to_vec(bundle_id)?;
        // The record is decoded before its mark is deleted, so one that
        // cannot be read fails the write and is left marked, as it was.
        let bundle = self
            .write(move |conn| {
                let Some(record) = conn
                    .prepare_cached(SELECT_RECORD_SQL)?
                    .query_row((&id,), |row| RecordRow::try_from(row))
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
        // A claimed page can hold no live record, when its rows were
        // tombstoned after they were marked, so the sweep ends when no marks
        // remain, not at the first empty page.
        while let Some(bundles) = self
            .write(move |conn| {
                let ids = conn
                    .prepare_cached(CLAIM_MARKS_SQL)?
                    .query_map([PAGE_SIZE as i64], |row| row.get(0).map(Value::Integer))?
                    .collect::<Result<Vec<_>, _>>()?;
                if ids.is_empty() {
                    return Ok(None);
                }
                let page: Array = Rc::new(ids);

                // RETURNING on an UPDATE yields the tombstoned NULLs, so the
                // page is read and decoded first; a record that cannot be
                // read fails the write with its page untouched.
                let bundles = conn
                    .prepare_cached(
                        "SELECT id, bundle, status_code, status_param1, status_param2, status_param3 FROM bundles WHERE id IN rarray(?1) AND bundle IS NOT NULL ORDER BY id",
                    )?
                    .query_and_then([&page], |row| Ok(RecordRow::try_from(row)?.decode()?))?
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
                        "Recovery consumer closed mid-page; remaining orphaned bundles will not receive deletion reports"
                    );
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self)))]
    async fn reset_peer_queue(&self, peer: u32) -> storage::Result<u64> {
        // Both statuses bind through the codec, so the SQL can't drift from
        // it.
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

        // The keyset cursor compares the TEXT `expiry` as text, which is
        // chronological because `insert` normalizes it to UTC, and keeps
        // `idx_bundles_expiry` usable where `datetime(expiry)` would not.
        let mut cursor: Option<(String, i64)> = None;
        loop {
            let page_cursor = cursor.clone();
            let bundles = self
                .read(move |conn| {
                    let (expiry, id) = page_cursor.unwrap_or_default();
                    conn.prepare_cached(POLL_EXPIRY_SQL)?
                        .query_map((expiry, id, PAGE_SIZE as i64, new_code), |row| {
                            Ok((row.get::<_, String>("expiry")?, RecordRow::try_from(row)?))
                        })?
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(Into::into)
                })
                .await?;

            let full_page = bundles.len() == PAGE_SIZE;
            for (expiry, record) in bundles {
                cursor = Some((expiry, record.id));
                if stream.send(record.decode()?).await.is_err() {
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

        self.write(move |conn| {
            conn.prepare_cached(
                "INSERT OR IGNORE INTO waiting_queue (id,received_at) SELECT id,received_at FROM bundles WHERE status_code = ?1",
            )?
            .execute((waiting_code,))
            .map(|_| ())
            .map_err(Into::into)
        }).await?;

        // As in `remove_unconfirmed`, a claimed page can hold no waiting
        // record, when its rows were tombstoned or moved on since they were
        // queued, so the poll ends on an empty queue, not an empty page.
        while let Some(bundles) = self
            .write(move |conn| {
                let ids = conn
                    .prepare_cached(
                        "DELETE FROM waiting_queue
                        WHERE id IN (SELECT id FROM waiting_queue ORDER BY received_at ASC LIMIT ?1)
                        RETURNING id",
                    )?
                    .query_map([PAGE_SIZE as i64], |row| row.get(0).map(Value::Integer))?
                    .collect::<Result<Vec<_>, _>>()?;
                if ids.is_empty() {
                    return Ok(None);
                }
                let page: Array = Rc::new(ids);

                let bundles = conn
                    .prepare_cached("SELECT id, bundle FROM bundles WHERE id IN rarray(?1) AND bundle IS NOT NULL AND status_code = ?2 ORDER BY received_at ASC")?
                    .query_map((&page, waiting_code), |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?)))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(Some(bundles))
            })
            .await?
        {
            for (record, blob) in bundles {
                let bundle = decode_stored(record, &blob)?.into_bundle(BundleStatus::Waiting);
                if stream.send(bundle).await.is_err() {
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
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);

        // A ForwardPending record's `status_param3` is its own adjacency, which
        // the caller's queue key cannot name (`BundleStatus::same_queue`), so
        // the page leaves it open and reads each record's status from its row.
        let forward_pending = matches!(status, BundleStatus::ForwardPending { .. });
        let records = self
            .read(move |conn| {
                let page = if forward_pending {
                    read_forward_pending_page(conn, &key, limit)
                } else {
                    read_pending_page(conn, &key, limit)
                };
                page.map_err(Into::into)
            })
            .await?;

        for record in records {
            if stream.send(record.decode()?).await.is_err() {
                break;
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{fmt, path::Path, sync::Arc, time::Duration};

    use hardy_bpa::{
        bundle::{Bundle, BundleMetadata, BundleStatus, Origin},
        storage::{self, MetadataStorage},
        stream::{SendError, Sender},
    };
    use hardy_bpv7::{
        builder::Builder, creation_timestamp::CreationTimestamp, dtn_time::DtnTime, eid::Eid,
    };
    use rusqlite::{Connection, ErrorCode};
    use serde_json::to_vec;
    // Aliased beside std's `Duration`, which the timeouts take.
    use time::{Duration as TimeDuration, OffsetDateTime, UtcOffset};
    use tokio::time::timeout;

    use super::{
        CLAIM_MARKS_SQL, PAGE_SIZE, POLL_EXPIRY_SQL, POLL_FORWARD_PENDING_SQL, POLL_PENDING_SQL,
        SqliteStorage, StoredStatus, UnreadableError, decode_stored, from_status, to_status,
    };
    use crate::{Error, MigrationError};

    // A sink whose consumer has disconnected: every send fails.
    struct DisconnectedSink;

    #[hardy_bpa::async_trait]
    impl Sender<Bundle> for DisconnectedSink {
        async fn send(&self, item: Bundle) -> Result<(), SendError<Bundle>> {
            Err(SendError(item))
        }
    }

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
        let source: Eid = "ipn:1.0".parse().unwrap();
        let dest: Eid = format!("ipn:2.{dest_service}").parse().unwrap();
        let (raw, _data) = Builder::new(source, dest)
            .with_payload(b"test".to_vec().into())
            .build(CreationTimestamp::now())
            .unwrap();

        // The tests read only `bundle.id()`, so the builder's output is used
        // without the parse round-trip; a test that edits blocks must
        // re-parse to get wire-aligned block numbers.
        Bundle {
            bpv7: raw,
            metadata: BundleMetadata::originated(),
            status: BundleStatus::New,
        }
    }

    #[test]
    fn test_journal_mode_is_wal() {
        let dir = tempfile::tempdir().unwrap();
        let _storage =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true)
                .unwrap();

        let conn = Connection::open(dir.path().join("test.db")).unwrap();
        let mode: String = conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
    }

    #[tokio::test]
    async fn test_forward_ack_pending_roundtrip_and_reset() {
        let dir = tempfile::tempdir().unwrap();
        let storage =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true)
                .unwrap();

        let mut bundle = make_bundle(1);
        bundle.status = BundleStatus::ForwardAckPending { peer: 7 };
        assert!(storage.insert(&bundle).await.unwrap());

        let got = storage.get(bundle.id()).await.unwrap().unwrap();
        assert_eq!(got.status, BundleStatus::ForwardAckPending { peer: 7 });

        let mut other = make_bundle(2);
        other.status = BundleStatus::ForwardAckPending { peer: 8 };
        assert!(storage.insert(&other).await.unwrap());

        assert_eq!(storage.reset_peer_ack_pending(7).await.unwrap(), 1);

        let got = storage.get(bundle.id()).await.unwrap().unwrap();
        assert_eq!(got.status, BundleStatus::Waiting);
        let got = storage.get(other.id()).await.unwrap().unwrap();
        assert_eq!(got.status, BundleStatus::ForwardAckPending { peer: 8 });
    }

    #[tokio::test]
    async fn test_swap_status_is_conditional() {
        let dir = tempfile::tempdir().unwrap();
        let storage =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true)
                .unwrap();

        let mut bundle = make_bundle(1);
        bundle.status = BundleStatus::ForwardAckPending { peer: 7 };
        assert!(storage.insert(&bundle).await.unwrap());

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

    #[tokio::test]
    async fn test_tombstone_if_is_conditional() {
        let dir = tempfile::tempdir().unwrap();
        let storage =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true)
                .unwrap();

        let mut bundle = make_bundle(1);
        bundle.status = BundleStatus::ForwardAckPending { peer: 7 };
        assert!(storage.insert(&bundle).await.unwrap());

        assert!(
            !storage
                .tombstone_if(bundle.id(), &BundleStatus::ForwardAckPending { peer: 8 })
                .await
                .unwrap()
        );
        assert!(storage.get(bundle.id()).await.unwrap().is_some());

        assert!(
            storage
                .tombstone_if(bundle.id(), &BundleStatus::ForwardAckPending { peer: 7 })
                .await
                .unwrap()
        );
        assert!(storage.get(bundle.id()).await.unwrap().is_none());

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
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true)
                .unwrap();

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
        let store = Arc::new(
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true)
                .unwrap(),
        );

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

        for (i, id) in ids.iter().enumerate() {
            let result = store.get(id).await.unwrap();
            assert!(result.is_some(), "bundle {i} should exist");
        }
    }

    // Rewrites the record holding `bundle`, in the database under `dir`,
    // with `set`, an SQL assignment list, and returns the record's id.
    fn damage(dir: &Path, bundle: &Bundle, set: &str) -> i64 {
        let conn = Connection::open(dir.join("test.db")).unwrap();
        let key = to_vec(bundle.id()).unwrap();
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

    // The unreadable-record error `result` failed with, as the operator
    // reads it.
    fn unreadable<T: fmt::Debug>(result: storage::Result<T>) -> String {
        result
            .expect_err("the call fails at the unreadable record")
            .downcast::<UnreadableError>()
            .expect("the error names an unreadable record")
            .to_string()
    }

    // A sweep or poll that never ends would hang the suite, so the wait
    // fails instead: the timeout only bounds a regression.
    async fn within_timeout<F: Future>(call: F) -> F::Output {
        timeout(Duration::from_secs(30), call)
            .await
            .expect("the call never ended")
    }

    const DEADBEEF: &str = "bundle = X'DEADBEEF'";

    // The message for a record damaged with `DEADBEEF`, ending in what
    // serde_json says of those bytes.
    fn bundle_does_not_decode(record: i64) -> String {
        format!(
            "metadata record {record} cannot be read: its stored bundle does not decode: expected value at line 1 column 1"
        )
    }

    fn unknown_status_code(record: i64, code: i64) -> String {
        format!("metadata record {record} cannot be read: status code {code} is unknown")
    }

    // SQL-05: A record whose stored bundle does not decode fails the reads
    // that meet it, and is left in place.
    #[tokio::test]
    async fn get_fails_at_a_bundle_that_does_not_decode() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true)
                .unwrap();

        let bundle = make_bundle(0);
        assert!(store.insert(&bundle).await.unwrap());
        let record = damage(dir.path(), &bundle, DEADBEEF);

        assert_eq!(
            unreadable(store.get(bundle.id()).await),
            bundle_does_not_decode(record)
        );
        assert_eq!(live_and_marked(dir.path()), (1, 0));
    }

    #[tokio::test]
    async fn get_fails_at_a_record_with_no_status_code() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true)
                .unwrap();

        let bundle = make_bundle(0);
        assert!(store.insert(&bundle).await.unwrap());
        let record = damage(dir.path(), &bundle, "status_code = NULL");

        assert_eq!(
            unreadable(store.get(bundle.id()).await),
            format!(
                "metadata record {record} cannot be read: it holds a bundle but no status code"
            )
        );
    }

    #[tokio::test]
    async fn poll_expiry_sends_up_to_a_status_it_cannot_read_then_fails() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true)
                .unwrap();

        // The second bundle expires after the first, or with it and behind
        // it in id order, so the poll meets the first one first. Neither is
        // `New`, which the poll passes over.
        let mut readable = make_bundle(0);
        let mut damaged = make_bundle(1);
        for bundle in [&mut readable, &mut damaged] {
            bundle.status = BundleStatus::Waiting;
            assert!(store.insert(bundle).await.unwrap());
        }
        let record = damage(dir.path(), &damaged, "status_code = 99");

        let sink = VecSink::new();
        assert_eq!(
            unreadable(store.poll_expiry(&sink).await),
            unknown_status_code(record, 99)
        );
        let sent: Vec<_> = sink
            .into_inner()
            .into_iter()
            .map(|b| b.id().clone())
            .collect();
        assert_eq!(sent, [readable.id().clone()]);
        assert_eq!(live_and_marked(dir.path()), (2, 0));
    }

    // Inserts one bundle in `status`, overwrites its stored bundle with
    // bytes that do not decode, and returns the store, its directory and
    // the record's id.
    async fn store_with_undecodable_bundle(
        status: BundleStatus,
    ) -> (SqliteStorage, tempfile::TempDir, i64) {
        let dir = tempfile::tempdir().unwrap();
        let store =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true)
                .unwrap();
        let mut bundle = make_bundle(0);
        bundle.status = status;
        assert!(store.insert(&bundle).await.unwrap());
        let record = damage(dir.path(), &bundle, DEADBEEF);
        (store, dir, record)
    }

    #[tokio::test]
    async fn poll_expiry_fails_at_a_bundle_that_does_not_decode() {
        let (store, dir, record) = store_with_undecodable_bundle(BundleStatus::Waiting).await;

        let sink = VecSink::new();
        assert_eq!(
            unreadable(within_timeout(store.poll_expiry(&sink)).await),
            bundle_does_not_decode(record)
        );
        assert!(sink.into_inner().is_empty());
        assert_eq!(live_and_marked(dir.path()), (1, 0));
    }

    // The expiry poll filters with `status_code IS NOT ?4`, which a NULL
    // satisfies, so it meets a live record with no status code and stops
    // at it. With `!=` it would pass the record over.
    #[tokio::test]
    async fn poll_expiry_fails_at_a_record_with_no_status_code() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true)
                .unwrap();
        let mut bundle = make_bundle(0);
        bundle.status = BundleStatus::Waiting;
        assert!(store.insert(&bundle).await.unwrap());
        let record = damage(dir.path(), &bundle, "status_code = NULL");

        let sink = VecSink::new();
        assert_eq!(
            unreadable(within_timeout(store.poll_expiry(&sink)).await),
            format!(
                "metadata record {record} cannot be read: it holds a bundle but no status code"
            )
        );
        assert!(sink.into_inner().is_empty());
    }

    #[tokio::test]
    async fn poll_waiting_fails_at_a_bundle_that_does_not_decode() {
        let (store, dir, record) = store_with_undecodable_bundle(BundleStatus::Waiting).await;

        let sink = VecSink::new();
        assert_eq!(
            unreadable(within_timeout(store.poll_waiting(&sink)).await),
            bundle_does_not_decode(record)
        );
        assert!(sink.into_inner().is_empty());
        assert_eq!(live_and_marked(dir.path()), (1, 0));
    }

    #[tokio::test]
    async fn poll_service_waiting_fails_at_a_bundle_that_does_not_decode() {
        let service: Eid = "ipn:1.7".parse().unwrap();
        let (store, dir, record) = store_with_undecodable_bundle(BundleStatus::WaitingForService {
            service: service.clone(),
        })
        .await;

        let sink = VecSink::new();
        assert_eq!(
            unreadable(store.poll_service_waiting(service, &sink).await),
            bundle_does_not_decode(record)
        );
        assert!(sink.into_inner().is_empty());
        assert_eq!(live_and_marked(dir.path()), (1, 0));
    }

    #[tokio::test]
    async fn poll_adu_fragments_fails_at_a_bundle_that_does_not_decode() {
        let status = BundleStatus::AduFragment {
            source: "ipn:1.0".parse().unwrap(),
            timestamp: CreationTimestamp::from_parts(Some(DtnTime::new(1234)), 5),
        };
        let (store, dir, record) = store_with_undecodable_bundle(status.clone()).await;

        let sink = VecSink::new();
        assert_eq!(
            unreadable(store.poll_adu_fragments(&sink, &status).await),
            bundle_does_not_decode(record)
        );
        assert!(sink.into_inner().is_empty());
        assert_eq!(live_and_marked(dir.path()), (1, 0));
    }

    #[tokio::test]
    async fn poll_pending_fails_at_a_bundle_that_does_not_decode() {
        let (store, dir, record) =
            store_with_undecodable_bundle(BundleStatus::DispatchPending).await;

        let sink = VecSink::new();
        assert_eq!(
            unreadable(
                store
                    .poll_pending(&sink, &BundleStatus::DispatchPending, 16)
                    .await
            ),
            bundle_does_not_decode(record)
        );
        assert!(sink.into_inner().is_empty());
        assert_eq!(live_and_marked(dir.path()), (1, 0));
    }

    // A ForwardPending record's adjacency is read from its own row, so one
    // that is not UTF-8 is that record's status failing to decode.
    #[tokio::test]
    async fn poll_pending_fails_at_a_forward_pending_adjacency_that_is_not_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true)
                .unwrap();

        let status = BundleStatus::ForwardPending {
            peer: 7,
            queue: 2,
            next_hop: "ipn:60.0".parse().unwrap(),
        };
        let mut bundle = make_bundle(0);
        bundle.status = status.clone();
        assert!(store.insert(&bundle).await.unwrap());
        let record = damage(dir.path(), &bundle, "status_param3 = CAST(X'FF' AS TEXT)");

        let sink = VecSink::new();
        assert_eq!(
            unreadable(store.poll_pending(&sink, &status, 16).await),
            format!("metadata record {record} cannot be read: status_param3 is not UTF-8")
        );
        assert!(sink.into_inner().is_empty());
        assert_eq!(live_and_marked(dir.path()), (1, 0));
    }

    // Arrival order survives a non-UTC offset on `received_at`.
    #[tokio::test]
    async fn received_at_is_stored_in_utc() {
        let dir = tempfile::tempdir().unwrap();
        let storage =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true)
                .unwrap();

        // As text, `earlier`'s local time (+02:00) sorts after `later`'s.
        let later = OffsetDateTime::from_unix_timestamp(1_700_000_000).unwrap();
        let earlier =
            (later - TimeDuration::hours(1)).to_offset(UtcOffset::from_hms(2, 0, 0).unwrap());
        let mut first = make_bundle(1);
        first.status = BundleStatus::Waiting;
        first.metadata = BundleMetadata::new(earlier, Origin::Originated);
        let mut second = make_bundle(2);
        second.status = BundleStatus::Waiting;
        second.metadata = BundleMetadata::new(later, Origin::Originated);

        // Inserted out of order.
        assert!(storage.insert(&second).await.unwrap());
        assert!(storage.insert(&first).await.unwrap());

        let sink = VecSink::new();
        within_timeout(storage.poll_waiting(&sink)).await.unwrap();
        let polled: Vec<_> = sink
            .into_inner()
            .iter()
            .map(|bundle| bundle.id().to_string())
            .collect();
        assert_eq!(polled, [first.id().to_string(), second.id().to_string()]);
    }

    // SQL-06: Waiting queue is invalidated when bundle status changes.
    #[tokio::test]
    async fn test_waiting_queue_invalidation() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true)
                .unwrap();

        let mut bundle = make_bundle(0);
        bundle.status = BundleStatus::Waiting;
        assert!(store.insert(&bundle).await.unwrap());

        // The poll fills the waiting queue.
        let sink = VecSink::new();
        store.poll_waiting(&sink).await.unwrap();
        assert_eq!(sink.into_inner().len(), 1, "should poll 1 waiting bundle");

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

        let sink = VecSink::new();
        store.poll_waiting(&sink).await.unwrap();
        assert_eq!(
            sink.into_inner().len(),
            0,
            "waiting queue should be empty after status change"
        );
    }

    #[tokio::test]
    async fn test_dispatch_pending_round_trip_and_poll() {
        let dir = tempfile::tempdir().unwrap();
        let storage =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true)
                .unwrap();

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

    #[tokio::test]
    async fn test_delivery_statuses_roundtrip_poll_and_reset() {
        let dir = tempfile::tempdir().unwrap();
        let storage =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true)
                .unwrap();

        let service: Eid = "ipn:1.7".parse().unwrap();
        let other_service: Eid = "ipn:1.8".parse().unwrap();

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

    // A TEMP B-TREE in this plan re-sorts the whole backlog per drain page,
    // an O(B^2) drain under overload (see the indexes in
    // schemas/02_reingest_and_live_row_indexes.sql).
    #[test]
    fn poll_pending_plan_has_no_temp_btree() {
        let dir = tempfile::tempdir().unwrap();
        let _storage =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true)
                .unwrap();

        let conn = Connection::open(dir.path().join("test.db")).unwrap();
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
        let service: Eid = "ipn:60.3".parse().unwrap();
        let source: Eid = "ipn:60.4".parse().unwrap();
        let timestamp = CreationTimestamp::from_parts(Some(DtnTime::new(1234)), 5);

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
                to_status(
                    0,
                    stored(Some(code), p1, p2, p3.as_deref().map(str::as_bytes))
                )
                .unwrap(),
                status,
                "the codec must round-trip its own encoding"
            );
        }
    }

    fn stored(
        code: Option<i64>,
        param1: Option<i64>,
        param2: Option<i64>,
        param3: Option<&[u8]>,
    ) -> StoredStatus {
        StoredStatus {
            code,
            param1,
            param2,
            param3: param3.map(<[u8]>::to_vec),
        }
    }

    // SQL-39: Each way a status fails to decode, named with its record.
    #[test]
    fn a_status_that_does_not_decode_names_the_record_and_the_cause() {
        let cases: [(StoredStatus, &str); 7] = [
            (
                stored(None, None, None, None),
                "it holds a bundle but no status code",
            ),
            (
                stored(Some(99), None, None, None),
                "status code 99 is unknown",
            ),
            (
                stored(Some(6), None, None, None),
                "status code 6 has no status_param1",
            ),
            (
                stored(Some(6), Some(-1), None, None),
                "status_param1 is -1, out of range for status code 6",
            ),
            (
                stored(Some(5), None, None, None),
                "status code 5 has no status_param3",
            ),
            (
                stored(Some(5), None, None, Some(b"\xFF")),
                "status_param3 is not UTF-8",
            ),
            (
                stored(Some(5), None, None, Some(b"not an eid")),
                "status_param3 is not an EID: parse error: not an eid\n^\n",
            ),
        ];
        for (status, cause) in cases {
            assert_eq!(
                to_status(7, status).unwrap_err().to_string(),
                format!("metadata record 7 cannot be read: {cause}")
            );
        }
    }

    #[test]
    fn a_stored_bundle_that_does_not_decode_names_the_record() {
        let error = decode_stored(7, b"\xDE\xAD\xBE\xEF").err().unwrap();
        assert_eq!(
            error.to_string(),
            "metadata record 7 cannot be read: its stored bundle does not decode: expected value at line 1 column 1"
        );
        // `trace_expect` prints `Debug`: it must read as the sentence.
        assert_eq!(format!("{error:?}"), error.to_string());
    }

    fn index_entries(conn: &Connection, index: &str) -> i64 {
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
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true)
                .unwrap();

        let mut live = make_bundle(1);
        live.status = BundleStatus::Waiting;
        assert!(storage.insert(&live).await.unwrap());
        let mut dead = make_bundle(2);
        dead.status = BundleStatus::Waiting;
        assert!(storage.insert(&dead).await.unwrap());

        let conn = Connection::open(dir.path().join("test.db")).unwrap();
        assert_eq!(index_entries(&conn, "idx_bundles_expiry"), 2);
        assert_eq!(index_entries(&conn, "idx_bundles_status_received"), 2);

        storage.tombstone(dead.id()).await.unwrap();
        assert_eq!(index_entries(&conn, "idx_bundles_expiry"), 1);
        assert_eq!(index_entries(&conn, "idx_bundles_status_received"), 1);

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
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true)
                .unwrap();

        let conn = Connection::open(dir.path().join("test.db")).unwrap();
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

    #[tokio::test]
    async fn remove_unconfirmed_sweeps_past_a_page_tombstoned_since_marking() {
        let dir = tempfile::tempdir().unwrap();
        let storage =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true)
                .unwrap();

        // One full page, inserted first so it holds the lowest row ids
        // and is claimed first, then one orphan behind it.
        let tombstoned: Vec<_> = (0..PAGE_SIZE as u64).map(make_bundle).collect();
        for bundle in &tombstoned {
            assert!(storage.insert(bundle).await.unwrap());
        }
        let mut orphan = make_bundle(PAGE_SIZE as u64);
        orphan.status = BundleStatus::ForwardAckPending { peer: 3 };
        assert!(storage.insert(&orphan).await.unwrap());

        storage.start_recovery().await.unwrap();
        for bundle in &tombstoned {
            storage.tombstone(bundle.id()).await.unwrap();
        }

        let sink = VecSink::new();
        within_timeout(storage.remove_unconfirmed(&sink))
            .await
            .unwrap();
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
    fn live_and_marked(dir: &Path) -> (i64, i64) {
        let conn = Connection::open(dir.join("test.db")).unwrap();
        let count = |sql| conn.query_row(sql, [], |row| row.get(0)).unwrap();
        (
            count("SELECT count(*) FROM bundles WHERE bundle IS NOT NULL"),
            count("SELECT count(*) FROM unconfirmed_bundles"),
        )
    }

    // SQL-47: A store behind this build is refused by returning the error,
    // with the remedy in its text, not by stopping the process.
    #[test]
    fn opening_a_store_behind_this_build_returns_the_refusal() {
        let dir = tempfile::tempdir().unwrap();
        let open = |upgrade| {
            SqliteStorage::new(
                Some(dir.path().to_path_buf()),
                Some("test.db".into()),
                upgrade,
            )
        };
        drop(open(true).unwrap());
        Connection::open(dir.path().join("test.db"))
            .unwrap()
            .execute_batch(
                "DELETE FROM schema_versions WHERE seq_no = (SELECT max(seq_no) FROM schema_versions)",
            )
            .unwrap();

        let Err(error) = open(false) else {
            panic!("a store behind this build opened without upgrading");
        };
        assert!(matches!(
            error,
            Error::Migration(MigrationError::UpdateRequired)
        ));
        assert_eq!(
            error.to_string(),
            "database schema requires updating: open it with upgrading enabled (hardy-bpa-server's --upgrade-store)"
        );
    }

    // SQL-46: A failure to mark the records comes back to the caller, which
    // decides what it means; the marks are all or nothing.
    #[tokio::test]
    async fn start_recovery_returns_a_failure_to_mark() {
        let dir = tempfile::tempdir().unwrap();
        let storage =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true)
                .unwrap();
        assert!(storage.insert(&make_bundle(0)).await.unwrap());
        Connection::open(dir.path().join("test.db"))
            .unwrap()
            .execute_batch("DROP TABLE unconfirmed_bundles")
            .unwrap();

        let error = storage
            .start_recovery()
            .await
            .expect_err("marking fails without its table")
            .downcast::<rusqlite::Error>()
            .expect("the writer returns SQLite's own error");
        match *error {
            rusqlite::Error::SqliteFailure(failure, Some(message)) => {
                assert_eq!(failure.code, ErrorCode::Unknown);
                assert_eq!(message, "no such table: unconfirmed_bundles");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[tokio::test]
    async fn remove_unconfirmed_fails_on_a_status_it_cannot_read_and_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let storage =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true)
                .unwrap();

        let orphan = make_bundle(1);
        let damaged = make_bundle(2);
        for bundle in [&orphan, &damaged] {
            assert!(storage.insert(bundle).await.unwrap());
        }
        let record = damage(dir.path(), &damaged, "status_code = 99");

        storage.start_recovery().await.unwrap();
        let sink = VecSink::new();
        assert_eq!(
            unreadable(within_timeout(storage.remove_unconfirmed(&sink)).await),
            unknown_status_code(record, 99)
        );
        assert!(sink.into_inner().is_empty());
        assert_eq!(live_and_marked(dir.path()), (2, 2));
    }

    #[tokio::test]
    async fn remove_unconfirmed_fails_at_a_bundle_that_does_not_decode_and_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let storage =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true)
                .unwrap();

        let orphan = make_bundle(1);
        let damaged = make_bundle(2);
        for bundle in [&orphan, &damaged] {
            assert!(storage.insert(bundle).await.unwrap());
        }
        let record = damage(dir.path(), &damaged, DEADBEEF);

        storage.start_recovery().await.unwrap();
        let sink = VecSink::new();
        assert_eq!(
            unreadable(within_timeout(storage.remove_unconfirmed(&sink)).await),
            bundle_does_not_decode(record)
        );
        assert!(sink.into_inner().is_empty());
        assert_eq!(live_and_marked(dir.path()), (2, 2));
    }

    #[tokio::test]
    async fn confirm_exists_fails_on_a_status_it_cannot_read_and_keeps_the_mark() {
        let dir = tempfile::tempdir().unwrap();
        let storage =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true)
                .unwrap();

        let mut bundle = make_bundle(1);
        bundle.status = BundleStatus::ForwardAckPending { peer: 3 };
        assert!(storage.insert(&bundle).await.unwrap());
        let record = damage(dir.path(), &bundle, "status_code = 99");

        storage.start_recovery().await.unwrap();
        assert_eq!(
            unreadable(storage.confirm_exists(bundle.id()).await),
            unknown_status_code(record, 99)
        );
        let code: i64 = Connection::open(dir.path().join("test.db"))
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

    #[tokio::test]
    async fn confirm_exists_fails_at_a_bundle_that_does_not_decode_and_keeps_the_mark() {
        let dir = tempfile::tempdir().unwrap();
        let storage =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true)
                .unwrap();

        let bundle = make_bundle(1);
        assert!(storage.insert(&bundle).await.unwrap());
        let record = damage(dir.path(), &bundle, DEADBEEF);

        storage.start_recovery().await.unwrap();
        assert_eq!(
            unreadable(storage.confirm_exists(bundle.id()).await),
            bundle_does_not_decode(record)
        );
        assert_eq!(live_and_marked(dir.path()), (1, 1));
    }

    #[tokio::test]
    async fn remove_unconfirmed_reports_every_page_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let storage =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true)
                .unwrap();

        let orphans: Vec<_> = (0..PAGE_SIZE as u64 + 3).map(make_bundle).collect();
        for bundle in &orphans {
            assert!(storage.insert(bundle).await.unwrap());
        }

        storage.start_recovery().await.unwrap();
        let sink = VecSink::new();
        within_timeout(storage.remove_unconfirmed(&sink))
            .await
            .unwrap();
        let reported: Vec<_> = sink
            .into_inner()
            .into_iter()
            .map(|b| b.id().to_string())
            .collect();
        let stored: Vec<_> = orphans.iter().map(|b| b.id().to_string()).collect();
        assert_eq!(reported, stored);
        assert_eq!(live_and_marked(dir.path()), (0, 0));
    }

    // A disconnect during the first page leaves exactly the records behind
    // that page live and marked.
    #[tokio::test]
    async fn remove_unconfirmed_claims_one_page_per_write() {
        let dir = tempfile::tempdir().unwrap();
        let storage =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true)
                .unwrap();

        let orphans: Vec<_> = (0..PAGE_SIZE as u64 + 1).map(make_bundle).collect();
        for bundle in &orphans {
            assert!(storage.insert(bundle).await.unwrap());
        }

        // The first page is claimed and tombstoned; the sweep stops at the
        // disconnect.
        storage.start_recovery().await.unwrap();
        within_timeout(storage.remove_unconfirmed(&DisconnectedSink))
            .await
            .unwrap();
        assert_eq!(live_and_marked(dir.path()), (1, 1));

        // The next sweep finds only the record behind that page.
        let sink = VecSink::new();
        within_timeout(storage.remove_unconfirmed(&sink))
            .await
            .unwrap();
        let reported: Vec<_> = sink
            .into_inner()
            .iter()
            .map(|bundle| bundle.id().to_string())
            .collect();
        assert_eq!(reported, [orphans[PAGE_SIZE].id().to_string()]);
        assert_eq!(live_and_marked(dir.path()), (0, 0));
    }

    // The claim walks and deletes the marks through their index, with no
    // sort step.
    #[test]
    fn remove_unconfirmed_claim_plan_uses_the_mark_index() {
        let dir = tempfile::tempdir().unwrap();
        let _storage =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true)
                .unwrap();

        let conn = rusqlite::Connection::open(dir.path().join("test.db")).unwrap();
        let plan: Vec<String> = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {CLAIM_MARKS_SQL}"))
            .unwrap()
            .query_map([PAGE_SIZE as i64], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            plan,
            [
                "SEARCH unconfirmed_bundles USING COVERING INDEX sqlite_autoindex_unconfirmed_bundles_1 (id=?)",
                "LIST SUBQUERY 1",
                "SCAN unconfirmed_bundles USING COVERING INDEX sqlite_autoindex_unconfirmed_bundles_1",
            ]
        );
    }

    #[tokio::test]
    async fn poll_waiting_reads_past_a_page_tombstoned_since_queueing() {
        let dir = tempfile::tempdir().unwrap();
        let storage =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true)
                .unwrap();

        // The poll queues every waiting record, claims the first page, and
        // stops at its first send. Received a second apart, so the queue's
        // `received_at` order is fixed: two pages, then the last bundle.
        let start = OffsetDateTime::now_utc();
        let waiting: Vec<_> = (0..2 * PAGE_SIZE as u64 + 1)
            .map(|n| {
                let mut bundle = make_bundle(n);
                bundle.metadata = BundleMetadata::new(
                    start + TimeDuration::seconds(n as i64),
                    Origin::Originated,
                );
                bundle.status = BundleStatus::Waiting;
                bundle
            })
            .collect();
        for bundle in &waiting {
            assert!(storage.insert(bundle).await.unwrap());
        }
        within_timeout(storage.poll_waiting(&DisconnectedSink))
            .await
            .unwrap();
        let queued: i64 = Connection::open(dir.path().join("test.db"))
            .unwrap()
            .query_row("SELECT count(*) FROM waiting_queue", [], |row| row.get(0))
            .unwrap();
        assert_eq!(queued, PAGE_SIZE as i64 + 1);

        // The second page and the last bundle are still queued. With both
        // pages tombstoned, the next poll's first claimed page holds nothing
        // live, and its refresh queues none of the first page again.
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

    // A queue row an earlier poll left behind, its consumer gone, can name a
    // record whose status has moved on since.
    #[tokio::test]
    async fn poll_waiting_skips_a_queued_record_that_is_no_longer_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let storage =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true)
                .unwrap();

        let mut bundle = make_bundle(0);
        bundle.status = BundleStatus::Dispatching;
        assert!(storage.insert(&bundle).await.unwrap());
        let conn = Connection::open(dir.path().join("test.db")).unwrap();
        conn.execute(
            "INSERT INTO waiting_queue (id, received_at) SELECT id, received_at FROM bundles",
            [],
        )
        .unwrap();

        let sink = VecSink::new();
        within_timeout(storage.poll_waiting(&sink)).await.unwrap();
        assert!(sink.into_inner().is_empty());
        let queued: i64 = conn
            .query_row("SELECT count(*) FROM waiting_queue", [], |row| row.get(0))
            .unwrap();
        assert_eq!(queued, 0);
    }

    // The secondary indexes on `bundles` are exactly the two live-row
    // indexes: every other one is a cost on each write that no query
    // repays.
    #[test]
    fn bundles_has_only_the_live_row_indexes() {
        let dir = tempfile::tempdir().unwrap();
        let _storage =
            SqliteStorage::new(Some(dir.path().to_path_buf()), Some("test.db".into()), true)
                .unwrap();

        let conn = Connection::open(dir.path().join("test.db")).unwrap();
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
