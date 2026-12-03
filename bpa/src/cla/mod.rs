use core::{
    fmt,
    net::SocketAddr,
    num::{NonZeroU32, NonZeroU64},
};

use bytes::Bytes;
use hardy_bpv7::{bundle::Id, eid::NodeId};
use thiserror::Error;

use crate::{
    async_trait,
    stream::{BufferError, Receiver},
};

pub use crate::stream::Segment;

pub(crate) mod peers;
pub(crate) mod registry;

mod egress_queue;

/// A specialized `Result` type for CLA operations.
pub type Result<T> = core::result::Result<T, Error>;

/// Errors that can occur during CLA operations.
#[derive(Debug, Error)]
pub enum Error {
    /// An attempt was made to register a CLA with a name that is already in use.
    #[error("duplicate CLA name {0}")]
    AlreadyExists(String),

    /// The connection to the BPA has been lost.
    #[error("the sink is disconnected")]
    Disconnected,

    /// The bundle stream ended before its final segment; the partial bytes
    /// are discarded.
    #[error("the bundle stream was cancelled before completion")]
    StreamCancelled,

    /// The bundle exceeds the BPA's `max_bundle_size`, or a transport
    /// sink's pre-flight size check.
    #[error("bundle too large: {size} bytes exceeds the maximum of {max} bytes")]
    PayloadTooLarge {
        /// The bundle's size, or the size at which the stream was cut off.
        size: u64,
        /// The limit it exceeds.
        max: u64,
    },

    /// A bundle stream completed with fewer bytes than its declared
    /// `total_len`, which a transport may already have framed on the wire.
    #[error("bundle stream delivered {size} bytes of the {expected} declared")]
    PayloadUnderrun {
        /// The bytes the stream delivered.
        size: u64,
        /// The `total_len` it declared.
        expected: u64,
    },

    /// A stream declared a `total_len` too large to address in memory on
    /// this target.
    #[error("declared length of {total_len} bytes is unaddressable on this target")]
    PayloadUnaddressable {
        /// The declared `total_len`.
        total_len: u64,
    },

    /// An error of the CLA or the BPA that no other variant describes.
    #[error(transparent)]
    Internal(#[from] Box<dyn core::error::Error + Send + Sync>),
}

impl From<BufferError> for Error {
    fn from(e: BufferError) -> Self {
        match e {
            BufferError::Cancelled => Error::StreamCancelled,
            BufferError::TooLarge { size, max } => Error::PayloadTooLarge {
                size: size as u64,
                max: max as u64,
            },
            BufferError::Underrun { size, expected } => Error::PayloadUnderrun {
                size: size as u64,
                expected: expected as u64,
            },
            BufferError::Unaddressable { total_len } => Error::PayloadUnaddressable { total_len },
        }
    }
}

/// The protocol of a [`ClaAddress`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum ClaAddressType {
    /// IPv4 and IPv6 address + port.
    Tcp,
    /// A private address type.
    Private,
}

/// Represents a network address for a specific Convergence Layer Adapter.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum ClaAddress {
    /// A TCP address, represented as a standard socket address.
    Tcp(SocketAddr),
    /// A custom CLA's address, as raw bytes.
    #[cfg_attr(feature = "serde", serde(with = "private_addr_serde"))]
    Private(Bytes),
}

#[cfg(feature = "serde")]
mod private_addr_serde {
    use super::Bytes;
    use base64::prelude::*;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(bytes: &Bytes, s: S) -> Result<S::Ok, S::Error> {
        BASE64_URL_SAFE_NO_PAD.encode(bytes).serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Bytes, D::Error> {
        let s = String::deserialize(d)?;
        BASE64_URL_SAFE_NO_PAD
            .decode(&s)
            .map(|v| v.into())
            .map_err(serde::de::Error::custom)
    }
}

impl ClaAddress {
    /// Returns the `ClaAddressType` corresponding to this address.
    pub fn address_type(&self) -> ClaAddressType {
        match self {
            ClaAddress::Tcp(_) => ClaAddressType::Tcp,
            ClaAddress::Private(_) => ClaAddressType::Private,
        }
    }
}

impl TryFrom<(ClaAddressType, Bytes)> for ClaAddress {
    type Error = Error;

    fn try_from((addr_type, addr): (ClaAddressType, Bytes)) -> Result<Self> {
        match addr_type {
            ClaAddressType::Tcp => Ok(ClaAddress::Tcp(
                String::from_utf8(addr.into())
                    .map_err(|e| Error::Internal(Box::new(e)))?
                    .parse()
                    .map_err(|e| Error::Internal(Box::new(e)))?,
            )),
            ClaAddressType::Private => Ok(ClaAddress::Private(addr)),
        }
    }
}

impl From<ClaAddress> for (ClaAddressType, Bytes) {
    fn from(value: ClaAddress) -> Self {
        match value {
            ClaAddress::Tcp(socket_addr) => (
                ClaAddressType::Tcp,
                socket_addr.to_string().into_bytes().into(),
            ),
            ClaAddress::Private(bytes) => (ClaAddressType::Private, bytes),
        }
    }
}

impl fmt::Display for ClaAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClaAddress::Tcp(socket_addr) => write!(f, "tcp:{socket_addr}"),
            ClaAddress::Private(bytes) => {
                write!(f, "private:{bytes:02x?}")
            }
        }
    }
}

/// The result of a bundle forwarding attempt by a CLA: who owns the
/// transfer when [`Cla::forward`] returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForwardBundleResult {
    /// The bundle was sent and no outcome follows: the terminal answer of
    /// an unreliable convergence layer.
    Sent,
    /// The CLA owns the transfer and reports its outcome later through
    /// [`Sink::transfer_outcome`]; the BPA retains the bundle until then,
    /// or until the peer is removed.
    Accepted,
    /// The bundle could not be sent because the neighbour is no longer
    /// available.
    NoNeighbour,
}

/// The final outcome of a transfer previously answered
/// [`ForwardBundleResult::Accepted`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferOutcome {
    /// The bundle was handed to the far bundle node.
    Completed,
    /// The convergence layer gave up on the transfer. Not proof of
    /// non-delivery: the far end may already hold the bundle.
    Failed,
}

/// A CLA's set-once registration declarations, sampled once by
/// [`BpaRegistration::register_cla`](crate::bpa::BpaRegistration::register_cla).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClaInit {
    /// The address type this CLA handles, if any.
    pub address_type: Option<ClaAddressType>,

    /// The transfers the CLA can carry in flight at once. `None` declares
    /// no limit, so every forward arrives with lane `None`; `Some(n)`
    /// declares the lanes `0..n`, parallel channels with no priority among
    /// them, which the BPA's egress policy schedules.
    pub lane_count: Option<NonZeroU32>,

    /// The CLA's declared receive limit, folded with the BPA's own cap into
    /// the value [`Cla::on_register`] receives.
    pub max_bundle_size: Option<NonZeroU64>,
}

/// The BPA's acceptance verdict for a dispatched bundle: the return value
/// of [`Sink::dispatch`], and its only carrier.
///
/// Refusal is a protocol outcome, not an error: the CLA withholds its
/// transfer acknowledgement and carries on. Faults that make the sink
/// unusable travel as [`enum@Error`].
#[must_use = "the verdict decides whether the transfer may be acknowledged"]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Acceptance {
    /// The CLA may acknowledge the transfer. A bundle that is invalid,
    /// unwanted or a duplicate is accepted and then disposed of inside the
    /// BPA: a resend of invalid content is byte-identical and can never
    /// succeed.
    Accepted,
    /// The CLA must not acknowledge the transfer, leaving its peer
    /// responsible for the bundle: a truncated stream, or a bundle over the
    /// BPA's size cap.
    Refused,
}

/// A Convergence Layer Adapter: the adaptation of the Bundle Protocol to a
/// transport such as TCP, UDP or a link-layer protocol.
///
/// The CLA stores the [`Sink`] it receives in
/// [`on_register`](Self::on_register) for its active lifetime. Dropping the
/// sink, or calling [`Sink::unregister`], unregisters the CLA; the BPA also
/// unregisters every CLA at shutdown.
#[async_trait]
pub trait Cla: Send + Sync {
    /// Called when the CLA is registered.
    ///
    /// `sink` converts to an `Arc` for sharing; `node_ids` are the BPA's
    /// own node identifiers. `max_bundle_size` is the effective cap, the
    /// minimum of the BPA's configured cap and the limit this CLA declared,
    /// or `None` when neither exists; the CLA propagates a `Some` cap into
    /// its transfer limits so an over-cap transfer is never offered, since
    /// its rejection is deterministic and a peer that keeps offering it
    /// loops forever.
    async fn on_register(
        &self,
        sink: Box<dyn Sink>,
        node_ids: &[NodeId],
        max_bundle_size: Option<NonZeroU64>,
    );

    /// Called when the CLA is unregistered, at its own request or at BPA
    /// shutdown; the sink is no longer functional afterwards.
    async fn on_unregister(&self);

    /// Forwards a bundle, delivered as a stream of segments, to `cla_addr`
    /// over `lane`.
    ///
    /// Lane `None` asks for a new lane from the infinite pool, the default
    /// for a CLA that declared no lane limit; `Some(i)` is explicit lane
    /// `i`. A CLA that declared lanes but receives `None` picks one rather
    /// than fail the transfer. The implementation pulls [`Segment::Next`]
    /// items from `stream` until [`Segment::Final`], which may carry empty
    /// bytes; an `Err` before `Final` means the producer aborted, and the
    /// CLA must then neither deliver a partial bundle nor return `Ok`.
    ///
    /// `total_len` is the exact number of bundle bytes the stream delivers,
    /// for transports that frame a length up front. `bundle_id` is the
    /// correlation key a CLA answering [`ForwardBundleResult::Accepted`]
    /// echoes in [`Sink::transfer_outcome`]; a CLA that answers terminally
    /// may ignore it. An implementation that needs the whole bundle in
    /// memory buffers the stream with
    /// [`buffer_stream`](crate::stream::buffer_stream).
    async fn forward(
        &self,
        lane: Option<u32>,
        cla_addr: &ClaAddress,
        bundle_id: &Id,
        total_len: u64,
        stream: &mut dyn Receiver<Segment>,
    ) -> Result<ForwardBundleResult>;
}

/// A CLA's channel back to the BPA. After the CLA is unregistered, every
/// operation returns [`Error::Disconnected`].
#[async_trait]
pub trait Sink: Send + Sync {
    /// Unregisters the CLA, as dropping the sink does.
    async fn unregister(&self);

    /// Dispatches a received bundle, as a stream of segments, and returns
    /// the BPA's verdict on it.
    ///
    /// `Err(_)` is reserved for a sink whose registration or BPA has gone.
    /// The BPA may stop pulling, and drop its end of `stream`, at any point;
    /// a producer that sees a [`SendError`](crate::stream::SendError) stops
    /// pushing and takes the verdict from the return value. A producer that
    /// drops its sender before [`Segment::Final`] has truncated the bundle,
    /// which is refused. A complete bundle in memory dispatches as a
    /// one-segment stream, since `Bytes` implements [`Receiver`].
    /// `peer_node` and `peer_addr` are the sending peer's identity and
    /// address, where the CLA knows them.
    async fn dispatch(
        &self,
        peer_node: Option<&NodeId>,
        peer_addr: Option<&ClaAddress>,
        stream: &mut dyn Receiver<Segment>,
    ) -> Result<Acceptance>;

    /// Records an adjacency at `cla_addr`.
    ///
    /// An empty `node_ids` is a neighbour whose EID is not yet known: the
    /// adjacency is recorded but no route is installed. Returns `Ok(false)`
    /// when this CLA already holds an adjacency at the address, whose node
    /// IDs are left as they were, or when the adjacency was removed while it
    /// was being added.
    async fn add_peer(&self, cla_addr: ClaAddress, node_ids: &[NodeId]) -> Result<bool>;

    /// Removes the adjacency at `cla_addr` and every route through it;
    /// `true` if one was held.
    async fn remove_peer(&self, cla_addr: &ClaAddress) -> Result<bool>;

    /// Reports the final outcome of a transfer previously answered
    /// [`ForwardBundleResult::Accepted`].
    ///
    /// An outcome is honoured only while the bundle still awaits one via a
    /// peer of the reporting CLA; any other is logged and dropped.
    async fn transfer_outcome(&self, bundle_id: &Id, outcome: TransferOutcome) -> Result<()>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_address_parsing() {
        let tcp_addr: SocketAddr = "192.168.1.1:4556".parse().unwrap();
        let cla_addr = ClaAddress::Tcp(tcp_addr);
        assert_eq!(cla_addr.address_type(), ClaAddressType::Tcp);

        let (addr_type, bytes): (ClaAddressType, Bytes) = cla_addr.clone().into();
        assert_eq!(addr_type, ClaAddressType::Tcp);
        let recovered = ClaAddress::try_from((addr_type, bytes)).unwrap();
        assert_eq!(recovered, cla_addr);

        let tcp_v6: SocketAddr = "[::1]:4556".parse().unwrap();
        let cla_v6 = ClaAddress::Tcp(tcp_v6);
        let (t, b): (ClaAddressType, Bytes) = cla_v6.clone().into();
        let recovered = ClaAddress::try_from((t, b)).unwrap();
        assert_eq!(recovered, cla_v6);

        let private_data = Bytes::from_static(b"\x01\x02\x03\x04");
        let private_addr = ClaAddress::Private(private_data.clone());
        assert_eq!(private_addr.address_type(), ClaAddressType::Private);

        let (t, b): (ClaAddressType, Bytes) = private_addr.clone().into();
        assert_eq!(t, ClaAddressType::Private);
        let recovered = ClaAddress::try_from((t, b)).unwrap();
        assert_eq!(recovered, private_addr);

        let bad_bytes = Bytes::from_static(b"not-a-socket-addr");
        let result = ClaAddress::try_from((ClaAddressType::Tcp, bad_bytes));
        assert!(matches!(result, Err(Error::Internal(_))));
    }
}
