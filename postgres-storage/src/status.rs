use core::fmt::{self, Debug, Display, Formatter};

use hardy_bpa::bundle::BundleStatus;
use hardy_bpv7::{
    creation_timestamp::CreationTimestamp,
    dtn_time::DtnTime,
    eid::{self, Eid},
};

/// Mirrors the `bundle_status` postgres enum for type-safe binding and decoding.
/// `#[derive(sqlx::Type)]` generates `Encode`/`Decode` so sqlx maps the postgres
/// enum directly — no `::bundle_status` casts or `&'static str` conversions needed.
#[derive(Debug, Clone, Copy, sqlx::Type)]
#[sqlx(type_name = "bundle_status", rename_all = "snake_case")]
pub enum BundleStatusKind {
    New,
    Waiting,
    Dispatching,
    ForwardPending,
    AduFragment,
    WaitingForService,
    ForwardAckPending,
    DispatchPending,
    DeliverPending,
    DeliveryAckPending,
}

/// Error returned when a `BundleStatus` value cannot be represented in the postgres schema.
#[derive(Debug, thiserror::Error)]
pub enum StatusConversionError {
    #[error("peer ID {0} exceeds i32::MAX and cannot be stored")]
    PeerId(u32),
    #[error("queue ID {0} exceeds i32::MAX and cannot be stored")]
    QueueId(u32),
    #[error("ADU timestamp {0}ms exceeds i64::MAX and cannot be stored")]
    Timestamp(u64),
    #[error("ADU sequence number {0} exceeds i64::MAX and cannot be stored")]
    Sequence(u64),
}

/// Flat projection of the status-related columns, shared across all row types.
/// Derives `FromRow` so it can be embedded via `#[sqlx(flatten)]` in row structs,
/// and `TryFrom<&BundleStatus>` so it doubles as the SQL bind source (write path).
#[derive(sqlx::FromRow)]
pub struct StatusFields {
    pub status: BundleStatusKind,
    pub peer_id: Option<i32>,
    pub queue_id: Option<i32>,
    pub adu_source: Option<String>,
    /// Milliseconds since DTN epoch, or 0 when no DTN creation clock.
    pub adu_ts_ms: Option<i64>,
    pub adu_ts_seq: Option<i64>,
    pub service_eid: Option<String>,
    /// The adjacency EID a ForwardPending assignment resolved to.
    pub next_hop: Option<String>,
}

impl StatusFields {
    fn with_kind(status: BundleStatusKind) -> Self {
        Self {
            status,
            peer_id: None,
            queue_id: None,
            adu_source: None,
            adu_ts_ms: None,
            adu_ts_seq: None,
            service_eid: None,
            next_hop: None,
        }
    }

    /// Decodes record `record`'s status. A column the status does not use
    /// is ignored.
    pub fn into_bundle_status(self, record: i64) -> Result<BundleStatus, UnreadableError> {
        let column = Column { record };
        Ok(match self.status {
            BundleStatusKind::New => BundleStatus::New,
            BundleStatusKind::Waiting => BundleStatus::Waiting,
            BundleStatusKind::Dispatching => BundleStatus::Dispatching,
            BundleStatusKind::ForwardPending => BundleStatus::ForwardPending {
                peer: column.u32("peer_id", self.peer_id)?,
                queue: column.u32("queue_id", self.queue_id)?,
                next_hop: column.eid("next_hop", self.next_hop)?,
            },
            BundleStatusKind::AduFragment => {
                let source = column.eid("adu_source", self.adu_source)?;
                let creation_time = match self.adu_ts_ms.filter(|&ms| ms != 0) {
                    Some(ms) => Some(DtnTime::new(column.u64("adu_ts_ms", ms)?)),
                    None => None,
                };
                let sequence_number =
                    column.u64("adu_ts_seq", column.present("adu_ts_seq", self.adu_ts_seq)?)?;
                BundleStatus::AduFragment {
                    source,
                    timestamp: CreationTimestamp::from_parts(creation_time, sequence_number),
                }
            }
            BundleStatusKind::WaitingForService => BundleStatus::WaitingForService {
                service: column.eid("service_eid", self.service_eid)?,
            },
            BundleStatusKind::ForwardAckPending => BundleStatus::ForwardAckPending {
                peer: column.u32("peer_id", self.peer_id)?,
            },
            BundleStatusKind::DispatchPending => BundleStatus::DispatchPending,
            BundleStatusKind::DeliverPending => BundleStatus::DeliverPending {
                service: column.eid("service_eid", self.service_eid)?,
            },
            BundleStatusKind::DeliveryAckPending => BundleStatus::DeliveryAckPending {
                service: column.eid("service_eid", self.service_eid)?,
            },
        })
    }
}

/// A stored record that cannot be read, naming the record and what failed.
/// A change to how a status or a bundle is stored must come with a
/// migration, which stops an older build opening the store, so an
/// unreadable record means the store is damaged. The call fails, changing
/// nothing, and the record is left as it is for the operator to repair.
#[derive(thiserror::Error)]
pub enum UnreadableError {
    /// The stored bundle is not the JSON this build writes.
    #[error("metadata record {record} cannot be read: its stored bundle does not decode: {source}")]
    Bundle {
        record: i64,
        source: serde_json::Error,
    },
    /// A column the status needs is NULL.
    #[error("metadata record {record} cannot be read: its {column} is NULL")]
    NullColumn { record: i64, column: &'static str },
    /// A numeric column does not fit the field it decodes into.
    #[error("metadata record {record} cannot be read: its {column} is {value}, out of range")]
    OutOfRange {
        record: i64,
        column: &'static str,
        value: i64,
    },
    /// A text column does not parse as an EID.
    #[error("metadata record {record} cannot be read: its {column} is not an EID: {source}")]
    NotAnEid {
        record: i64,
        column: &'static str,
        source: eid::Error,
    },
}

// The BPA stops on a storage error with `trace_expect`, which prints the
// error's `Debug`, so the operator reads the sentence that names the record.
impl Debug for UnreadableError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        Display::fmt(self, f)
    }
}

/// Decodes the status columns of record `record`, naming it and the column
/// in each error.
struct Column {
    record: i64,
}

impl Column {
    fn present<T>(&self, column: &'static str, value: Option<T>) -> Result<T, UnreadableError> {
        value.ok_or(UnreadableError::NullColumn {
            record: self.record,
            column,
        })
    }

    fn u32(&self, column: &'static str, value: Option<i32>) -> Result<u32, UnreadableError> {
        let value = self.present(column, value)?;
        u32::try_from(value).map_err(|_| UnreadableError::OutOfRange {
            record: self.record,
            column,
            value: i64::from(value),
        })
    }

    fn u64(&self, column: &'static str, value: i64) -> Result<u64, UnreadableError> {
        u64::try_from(value).map_err(|_| UnreadableError::OutOfRange {
            record: self.record,
            column,
            value,
        })
    }

    fn eid(&self, column: &'static str, value: Option<String>) -> Result<Eid, UnreadableError> {
        self.present(column, value)?
            .parse()
            .map_err(|source| UnreadableError::NotAnEid {
                record: self.record,
                column,
                source,
            })
    }
}

/// Fallible because peer/queue IDs (u32) must fit in postgres `int4` (i32).
impl TryFrom<&BundleStatus> for StatusFields {
    type Error = StatusConversionError;

    fn try_from(status: &BundleStatus) -> Result<Self, Self::Error> {
        Ok(match status {
            BundleStatus::New => Self::with_kind(BundleStatusKind::New),
            BundleStatus::Waiting => Self::with_kind(BundleStatusKind::Waiting),
            BundleStatus::Dispatching => Self::with_kind(BundleStatusKind::Dispatching),
            BundleStatus::DispatchPending => Self::with_kind(BundleStatusKind::DispatchPending),
            BundleStatus::ForwardPending {
                peer,
                queue,
                next_hop,
            } => Self {
                peer_id: Some(
                    i32::try_from(*peer).map_err(|_| StatusConversionError::PeerId(*peer))?,
                ),
                queue_id: Some(
                    i32::try_from(*queue).map_err(|_| StatusConversionError::QueueId(*queue))?,
                ),
                next_hop: Some(next_hop.to_string()),
                ..Self::with_kind(BundleStatusKind::ForwardPending)
            },
            BundleStatus::AduFragment { source, timestamp } => {
                let ms = timestamp.creation_time().map_or(0, |t| t.millisecs());
                let seq = timestamp.sequence_number();
                Self {
                    adu_source: Some(source.to_string()),
                    adu_ts_ms: Some(
                        i64::try_from(ms).map_err(|_| StatusConversionError::Timestamp(ms))?,
                    ),
                    adu_ts_seq: Some(
                        i64::try_from(seq).map_err(|_| StatusConversionError::Sequence(seq))?,
                    ),
                    ..Self::with_kind(BundleStatusKind::AduFragment)
                }
            }
            BundleStatus::WaitingForService { service } => Self {
                service_eid: Some(service.to_string()),
                ..Self::with_kind(BundleStatusKind::WaitingForService)
            },
            BundleStatus::ForwardAckPending { peer } => Self {
                peer_id: Some(
                    i32::try_from(*peer).map_err(|_| StatusConversionError::PeerId(*peer))?,
                ),
                ..Self::with_kind(BundleStatusKind::ForwardAckPending)
            },
            BundleStatus::DeliverPending { service } => Self {
                service_eid: Some(service.to_string()),
                ..Self::with_kind(BundleStatusKind::DeliverPending)
            },
            BundleStatus::DeliveryAckPending { service } => Self {
                service_eid: Some(service.to_string()),
                ..Self::with_kind(BundleStatusKind::DeliveryAckPending)
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Each way a status fails to decode, named with its record and column.
    #[test]
    fn a_status_that_does_not_decode_names_the_record_and_the_column() {
        let cases = [
            (
                StatusFields::with_kind(BundleStatusKind::ForwardAckPending),
                "its peer_id is NULL",
            ),
            (
                StatusFields {
                    peer_id: Some(-1),
                    ..StatusFields::with_kind(BundleStatusKind::ForwardAckPending)
                },
                "its peer_id is -1, out of range",
            ),
            (
                StatusFields {
                    adu_source: Some("ipn:1.0".into()),
                    adu_ts_ms: Some(0),
                    adu_ts_seq: Some(-1),
                    ..StatusFields::with_kind(BundleStatusKind::AduFragment)
                },
                "its adu_ts_seq is -1, out of range",
            ),
            (
                StatusFields {
                    service_eid: Some("not an eid".into()),
                    ..StatusFields::with_kind(BundleStatusKind::WaitingForService)
                },
                "its service_eid is not an EID: parse error: not an eid\n^\n",
            ),
        ];
        for (fields, cause) in cases {
            let error = fields.into_bundle_status(7).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("metadata record 7 cannot be read: {cause}")
            );
            // `trace_expect` prints `Debug`: it must read as the sentence.
            assert_eq!(format!("{error:?}"), error.to_string());
        }
    }

    // Every status this backend writes reads back as itself.
    #[test]
    fn every_status_round_trips() {
        let service: Eid = "ipn:60.3".parse().unwrap();
        let statuses = [
            BundleStatus::New,
            BundleStatus::Waiting,
            BundleStatus::ForwardPending {
                peer: 7,
                queue: 2,
                next_hop: service.clone(),
            },
            BundleStatus::AduFragment {
                source: "ipn:60.4".parse().unwrap(),
                timestamp: CreationTimestamp::from_parts(Some(DtnTime::new(1234)), 5),
            },
            BundleStatus::Dispatching,
            BundleStatus::WaitingForService {
                service: service.clone(),
            },
            BundleStatus::ForwardAckPending { peer: 7 },
            BundleStatus::DispatchPending,
            BundleStatus::DeliverPending {
                service: service.clone(),
            },
            BundleStatus::DeliveryAckPending { service },
        ];
        for status in statuses {
            let fields = StatusFields::try_from(&status).unwrap();
            assert_eq!(fields.into_bundle_status(7).unwrap(), status);
        }
    }
}
