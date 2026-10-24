use core::num::{NonZeroU32, NonZeroU64};

use super::*;
use hardy_bpv7::bundle::Id;
use thiserror::Error;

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
    #[error("Attempt to register duplicate CLA name {0}")]
    AlreadyExists(String),

    /// The connection to the BPA has been lost.
    #[error("The sink is disconnected")]
    Disconnected,

    /// The bundle stream ended before its final segment: the producer went
    /// away mid-bundle and the partial bytes are discarded.
    ///
    /// Returned from [`Cla::forward`], it reports a transfer cancelled
    /// before completion: the bundle was not forwarded, and is valid to
    /// retry, so the BPA re-enters dispatch for it at once.
    #[error("The bundle stream was cancelled before completion")]
    StreamCancelled,

    /// The bundle exceeds a size limit. Raised at the ingress door when
    /// a received stream grows past the BPA's `max_bundle_size`, and by
    /// transport-backed sinks (e.g. gRPC) when a pre-flight size check
    /// fails, instead of letting the oversized message break the
    /// underlying stream. Also returned by a CLA's `forward` for a bundle
    /// longer than it can carry, such as one over the peer's Transfer MRU
    /// (TCPCLv4) or one whose encapsulation would exceed the BPA's cap
    /// (BIBE); the dispatcher parks that bundle alone in `Waiting`. The
    /// fields are wire-size-domain `u64`; today they carry in-memory byte
    /// counts.
    #[error("Bundle too large: {size} bytes exceeds the maximum of {max} bytes")]
    PayloadTooLarge { size: u64, max: u64 },

    /// A bundle stream completed with fewer bytes than its declared
    /// `total_len`. A transport may frame the wire transfer from the
    /// declared length before pulling the first segment, so a short
    /// delivery is rejected rather than shorting the transfer on the wire.
    /// The fields are wire-size-domain `u64`.
    #[error("Bundle stream delivered {size} bytes of the {expected} declared")]
    PayloadUnderrun { size: u64, expected: u64 },

    /// A stream declared a `total_len` too large to address in memory on
    /// this target: no buffer can hold it, so the stream is rejected
    /// before the first segment is pulled.
    #[error("declared length of {total_len} bytes is unaddressable on this target")]
    PayloadUnaddressable { total_len: u64 },

    /// An internal error occurred.
    #[error(transparent)]
    Internal(#[from] Box<dyn core::error::Error + Send + Sync>),
}

impl From<crate::stream::BufferError> for Error {
    fn from(e: crate::stream::BufferError) -> Self {
        match e {
            crate::stream::BufferError::Cancelled => Error::StreamCancelled,
            crate::stream::BufferError::TooLarge { size, max } => Error::PayloadTooLarge {
                size: size as u64,
                max: max as u64,
            },
            crate::stream::BufferError::Underrun { size, expected } => Error::PayloadUnderrun {
                size: size as u64,
                expected: expected as u64,
            },
            crate::stream::BufferError::Unaddressable { total_len } => {
                Error::PayloadUnaddressable { total_len }
            }
        }
    }
}

/// An enumeration of known CLA address types.
///
/// This is used to identify the protocol associated with a `ClaAddress`.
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
    /// An TCP address, represented as a standard socket address.
    Tcp(core::net::SocketAddr),
    /// An address for an unknown or custom CLA, containing the type identifier and the raw address bytes.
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

impl core::fmt::Display for ClaAddress {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            ClaAddress::Tcp(socket_addr) => write!(f, "tcp:{socket_addr}"),
            ClaAddress::Private(bytes) => {
                write!(f, "private:{bytes:02x?}")
            }
        }
    }
}

/// The result of a bundle forwarding attempt by a CLA.
///
/// The variants encode who owns the transfer when `forward` returns, not
/// merely success or failure. An *unreliable* convergence layer is
/// fire-and-forget and answers terminally: [`Sent`](Self::Sent) is all it
/// will ever know. [`Accepted`](Self::Accepted) exists only for *reliable*
/// convergence layers that learn their peer's acceptance later: returning
/// early frees the egress lane while that acknowledgement is in flight, so
/// a session can pipeline many transfers concurrently. This deferred
/// callback is the pipelining seam — a `forward` that awaited the final
/// outcome would serialize every lane on a wire round-trip. Local delivery
/// has no analogue of `Accepted` because `on_deliver` completes in-process,
/// with no round-trip to wait out.
pub enum ForwardBundleResult {
    /// The bundle was successfully sent, and no further outcome will be
    /// reported — the terminal, fire-and-forget answer of an unreliable
    /// convergence layer.
    Sent,
    /// The CLA has taken ownership of the bundle and will report the
    /// transfer's outcome later via [`Sink::transfer_outcome`]. The BPA
    /// retains the bundle until the outcome arrives or the peer is removed;
    /// a lifetime that expires mid-transfer is enforced when the outcome
    /// arrives, not by recalling the transfer.
    Accepted,
    /// The bundle could not be sent because the neighbor is no longer available.
    NoNeighbour,
}

/// The final outcome of a transfer previously answered
/// [`ForwardBundleResult::Accepted`].
///
/// Today the outcome only resolves the retained bundle, but it is
/// deliberately the peer-acceptance signal a future reliability /
/// custody-transfer layer will consume — which is why reliable CLAs
/// report it even though `Completed` and a fire-and-forget
/// [`Sent`](ForwardBundleResult::Sent) currently resolve identically.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferOutcome {
    /// The bundle was handed to the far bundle node.
    Completed,
    /// The convergence layer gave up on the transfer.
    ///
    /// Not proof of non-delivery: the far end may already hold the bundle
    /// (acknowledgement loss), and receiving-side deduplication absorbs the
    /// re-forward.
    Failed,
}

/// A CLA's declared lanes: its honest parallelism, how many transfers to
/// one peer it can usefully carry in flight at once.
///
/// Lanes are parallel transport channels — QUIC streams, DSCP classes,
/// separate TCP connections — carrying in-flight transfers with no
/// explicit priority among them. Scheduling and prioritisation live in the
/// BPA's egress policy, which decides what is forwarded onto each lane; the
/// CLA simply transmits what arrives on a lane, and one lane's in-flight
/// transfer must not head-of-line block another's.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Lanes {
    /// One transfer at a time: the CLA declares no parallelism. A CLA that
    /// declares nothing gets this.
    #[default]
    Serial,
    /// Up to this many transfers at once, on explicit lanes indexed
    /// `0..n`. A zero count is unrepresentable by construction.
    Limited(NonZeroU32),
    /// No limit of the CLA's own (a datagram CL): every forward travels on
    /// a fresh lane. The BPA's own bounds still apply.
    Unlimited,
}

impl Lanes {
    // How many explicit lanes the declaration names: `n` for `Limited(n)`,
    // none otherwise, since serial and unlimited CLAs index no lanes.
    pub(crate) fn explicit(self) -> u32 {
        match self {
            Self::Limited(n) => n.get(),
            Self::Serial | Self::Unlimited => 0,
        }
    }
}

/// A CLA's set-once registration declarations.
///
/// Passed to [`BpaRegistration::register_cla`](crate::bpa::BpaRegistration::register_cla)
/// alongside the CLA and sampled exactly once: the BPA snapshots every
/// field at registration, so none of them can change — or be re-read —
/// for the lifetime of the registration. A CLA with nothing to declare
/// registers with `ClaInit::default()`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClaInit {
    /// The address type this CLA handles, if any. The BPA records it
    /// against the CLA, but no lookup consults the record.
    pub address_type: Option<ClaAddressType>,

    /// The CLA's lanes: how many transfers to one peer it can usefully
    /// carry in flight at once. Default: [`Lanes::Serial`].
    ///
    /// The BPA keeps at most that many forwards in flight to each peer,
    /// across all of the peer's policy queues, further bounded by its
    /// egress seat cap
    /// ([`BpaBuilder::egress_lane_cap`](crate::builder::BpaBuilder::egress_lane_cap)):
    /// one for `Serial`, the smaller of `n` and the cap for `Limited(n)`,
    /// and the cap for `Unlimited`.
    pub lanes: Lanes,

    /// The CLA's declared receive limit (`None` = no CLA-side limit).
    ///
    /// The BPA folds it with its own configured cap into the effective
    /// value delivered to [`Cla::on_register`]; dispatch enforces the
    /// BPA's configured cap, not the folded per-CLA value.
    pub max_bundle_size: Option<NonZeroU64>,
}

/// The BPA's acceptance verdict for a dispatched bundle — the return value
/// of [`Sink::dispatch`], and its only carrier.
///
/// Refusal is a normal protocol outcome, not an error: a CLA acts on it by
/// withholding its transfer acknowledgement, and carries on. Faults that
/// make the sink unusable travel as [`enum@Error`] instead.
#[must_use = "the verdict decides whether the transfer may be acknowledged"]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Acceptance {
    /// The BPA accepted the bundle: the CLA may acknowledge the transfer to
    /// its peer. Acceptance includes internal disposal — a bundle that is
    /// invalid, unwanted, or a duplicate is accepted and then dropped inside
    /// the BPA (with status reports where requested). Refusal would invite
    /// the previous node's custody/retransmission machinery to resend, and a
    /// resend of invalid content is byte-identical and can never succeed —
    /// so the first BPA to detect the problem accepts the bundle and
    /// terminates it.
    Accepted,
    /// The BPA refused acceptance: the CLA must not acknowledge the
    /// transfer, leaving its peer responsible for the bundle. Refusal is
    /// reserved for transfers the BPA could not take at all — a truncated
    /// stream (a resend may succeed), or a bundle over the BPA's size cap
    /// (the peer must stop offering it here).
    Refused,
}

/// The primary trait for a Convergence Layer Adapter (CLA).
///
/// A CLA is responsible for adapting the Bundle Protocol to a specific underlying
/// transport, such as TCP, UDP, or a custom link-layer protocol. It handles the
/// transmission and reception of bundles over its specific medium.
///
/// CLAs are often wrapped by a [`FlowControllerFactory`](crate::policy::FlowControllerFactory)
/// to add more complex behaviors like rate limiting or prioritization.
///
/// # Sink Lifecycle
///
/// The CLA receives a [`Sink`] in [`on_register`](Self::on_register) which it **must store**
/// for its entire active lifetime. The Sink provides the communication channel back to the BPA.
///
/// **Critical**: If the Sink is dropped (either explicitly or by not storing it), the BPA
/// interprets this as the CLA requesting disconnection and will call [`on_unregister`](Self::on_unregister).
/// This means `on_register` must store the Sink before returning.
///
/// Two disconnection paths exist:
/// - **CLA-initiated**: CLA drops its Sink or calls `sink.unregister()` → BPA calls `on_unregister()`
/// - **BPA-initiated**: BPA shuts down → calls `on_unregister()` → Sink becomes non-functional
///
/// # Example
///
/// ```ignore
/// struct MyCla {
///     inner: Once<ClaInner>,
/// }
///
/// struct ClaInner {
///     sink: Arc<dyn Sink>,  // Stored for CLA lifetime
/// }
///
/// impl Cla for MyCla {
///     async fn on_register(&self, sink: Box<dyn Sink>, node_ids: &[NodeId], max_bundle_size: Option<NonZeroU64>) {
///         self.inner.call_once(|| ClaInner { sink: sink.into() });
///     }
///     // ...
/// }
/// ```
#[async_trait]
pub trait Cla: Send + Sync {
    /// Called when the CLA is first registered with the BPA.
    ///
    /// The CLA should perform any necessary initialization, such as opening sockets
    /// or starting listener tasks.
    ///
    /// **Important**: The `sink` must be stored for the CLA's entire active lifetime.
    /// Dropping the sink triggers automatic unregistration. Convert to `Arc` for sharing:
    /// `let sink: Arc<dyn Sink> = sink.into();`
    ///
    /// # Arguments
    /// * `sink` - Communication channel back to the BPA. Must be stored.
    /// * `node_ids` - The BPA's own node identifiers.
    /// * `max_bundle_size` - The *effective* size-cap policy: the minimum
    ///   of the BPA's configured cap (which the BPA enforces at dispatch)
    ///   and the limit this CLA declared at registration; `None` means no
    ///   cap was negotiated (neither side declared one, or a remote proxy
    ///   could not learn the far BPA's cap). The CLA should propagate a
    ///   `Some` cap into its transfer limits (e.g. an advertised transfer
    ///   MRU) so an over-cap transfer is never offered — rejection is
    ///   deterministic, so a peer that keeps offering the same bundle loops
    ///   forever.
    async fn on_register(
        &self,
        sink: Box<dyn Sink>,
        node_ids: &[hardy_bpv7::eid::NodeId],
        max_bundle_size: Option<NonZeroU64>,
    );

    /// Called when the CLA is being unregistered.
    ///
    /// This is called in two scenarios:
    /// 1. The CLA dropped its Sink (CLA-initiated disconnection)
    /// 2. The BPA is shutting down (BPA-initiated disconnection)
    ///
    /// The CLA should perform cleanup: close connections, stop background tasks,
    /// and release resources. After this returns, the Sink is no longer functional.
    async fn on_unregister(&self);

    /// Forwards a bundle, delivered as a stream of segments, to a specific CLA
    /// address over a given lane.
    ///
    /// Lane `None` leaves the lane to the CLA: the next free one, or a
    /// fresh one for a CLA that declares [`Lanes::Unlimited`]. `Some(i)`
    /// directs the transfer onto explicit lane `i` of a CLA that declares
    /// [`Lanes::Limited`]. As a fallback, a CLA that declares explicit
    /// lanes but still receives `None` should pick a lane arbitrarily
    /// (e.g. at random) rather than fail the transfer.
    ///
    /// Unless the CLA declares [`Lanes::Serial`], forwards to one peer
    /// overlap: the BPA keeps up to the peer's effective lanes of calls in
    /// flight (see [`ClaInit::lanes`]), each holding its lane until it
    /// returns, and they may complete in any order.
    ///
    /// Mirroring [`Sink::dispatch`] on the egress side, the
    /// implementation pulls [`Segment::Next`] items from `stream` until
    /// [`Segment::Final`] (which may carry empty bytes) completes the
    /// transfer.
    ///
    /// A pull returning `Err(`[`RecvError`](crate::stream::RecvError)`)`
    /// before `Final` means the producer aborted the transfer: the CLA must
    /// tear down without delivering a partial bundle to the peer, and must
    /// not return `Ok` — a truncated transfer surfaced as success would let
    /// the peer treat delivery as complete.
    ///
    /// `total_len` is the exact number of bundle bytes the stream will
    /// deliver — the sum of all segment payload lengths. It is a framing
    /// hint for transports that must announce a length up front (e.g. a
    /// TCPCLv4 XFER_SEGMENT length), carried as `u64` so it remains valid on
    /// 32-bit targets. Producers must be exact: an implementation may frame
    /// the wire transfer from it before pulling the first segment.
    ///
    /// `bundle_id` identifies the transfer if the CLA defers its outcome: a
    /// CLA answering [`ForwardBundleResult::Accepted`] echoes it back in
    /// [`Sink::transfer_outcome`]. It is the correlation key, not data to
    /// transmit — CLAs that answer terminally may ignore it, and no CLA needs
    /// to parse the bundle to learn it.
    ///
    /// An implementation that needs the whole bundle in memory buffers the
    /// stream with [`stream::buffer_stream`],
    /// whose errors convert into this module's [`enum@Error`] via `?`.
    ///
    /// An `Err` reports a transfer that did not complete:
    /// [`Error::StreamCancelled`] re-enters the bundle into dispatch at once,
    /// and any other error retains it until the next routing or link event.
    async fn forward(
        &self,
        lane: Option<u32>,
        cla_addr: &ClaAddress,
        bundle_id: &Id,
        total_len: u64,
        stream: &mut dyn crate::stream::Receiver<Segment>,
    ) -> Result<ForwardBundleResult>;
}

/// A communication channel from a CLA back to the main BPA components.
///
/// This trait provides an abstraction that allows a CLA to be decoupled from the
/// internal implementation of the BPA. It provides a stable interface for a CLA to
/// dispatch incoming bundles and manage peer connections without needing direct access
/// to the BPA internals.
///
/// # Lifecycle
///
/// The Sink is provided to the CLA in [`Cla::on_register`]. The CLA **must store** this
/// Sink for its entire active lifetime. When the Sink is dropped, the BPA interprets
/// this as the CLA requesting disconnection.
///
/// Two disconnection paths exist:
/// - **CLA drops Sink**: BPA detects the drop and calls [`Cla::on_unregister`]
/// - **BPA shuts down**: BPA calls [`Cla::on_unregister`], then Sink operations return [`Error::Disconnected`]
///
/// After disconnection, all Sink operations return [`Error::Disconnected`].
#[async_trait]
pub trait Sink: Send + Sync {
    /// Explicitly unregisters the associated CLA from the BPA.
    ///
    /// This is equivalent to dropping the Sink, but allows explicit cleanup timing.
    /// After calling this, the BPA will call [`Cla::on_unregister`] and this Sink
    /// becomes non-functional.
    ///
    /// Typically called when the CLA encounters a fatal error and needs to shut down.
    async fn unregister(&self);

    /// Dispatches a received bundle (as a stream of segments) to the BPA's `Dispatcher` for processing.
    ///
    /// Returns the [`Acceptance`] verdict for the transfer — its only
    /// carrier: [`Accepted`](Acceptance::Accepted) means the CLA may
    /// acknowledge the transfer to its peer, [`Refused`](Acceptance::Refused)
    /// means it must not. `Err(_)` is reserved for faults that make the sink
    /// unusable (the registration or the BPA has gone away) — never for a
    /// verdict.
    ///
    /// The stream itself carries no verdict. The BPA may stop pulling — and
    /// drop its end of `stream` — at any point: it may already have decided
    /// to accept (a duplicate identified from the headers needs no further
    /// bytes) or not yet have decided anything. A producer that sees
    /// [`SendError`](crate::stream::SendError) must stop pushing segments and
    /// then take the verdict from `dispatch`'s return value, never from the
    /// stream closing.
    ///
    /// A producer that drops its sender before [`Segment::Final`] has
    /// truncated the bundle; the implementation must surface that as
    /// [`Refused`](Acceptance::Refused) (never a silent acceptance), so the
    /// CLA withholds its transfer acknowledgement and the peer can
    /// retransmit.
    ///
    /// A caller holding a complete bundle in memory dispatches it as a
    /// one-segment stream, since `Bytes` implements [`stream::Receiver`]:
    /// `sink.dispatch(&mut bundle, ..).await`.
    ///
    /// The optional `peer_node` and `peer_addr` parameters provide ingress context:
    /// - `peer_node`: The node identifier of the peer that sent this bundle, if known
    ///   (e.g., learned during TCPCLv4 session establishment).
    /// - `peer_addr`: The convergence layer address of the peer, if applicable
    ///   (e.g., remote socket address for TCP-based CLAs).
    ///
    /// These may be `None` for CLAs without peer concepts (e.g., file-based) or
    /// unidirectional links.
    async fn dispatch(
        &self,
        peer_node: Option<&hardy_bpv7::eid::NodeId>,
        peer_addr: Option<&ClaAddress>,
        stream: &mut dyn crate::stream::Receiver<Segment>,
    ) -> Result<Acceptance>;

    /// Notifies the BPA that a new peer (or neighbour) has been discovered at a given `ClaAddress`.
    ///
    /// The `node_ids` slice provides the BPA-layer identifiers for the peer:
    /// - An **empty slice** means the CLA has discovered a link-layer adjacency but does not yet
    ///   know the remote node's EID (a "Neighbour"). The BPA records the adjacency but installs no
    ///   routing entry, and no interface yet supplies the EID later, so a neighbour stays unroutable.
    /// - A **non-empty slice** means the CLA knows one or more EIDs for the peer (a "Peer"). A node
    ///   known under several EIDs (an `ipn` and a `dtn` one, say) lists them all at its CL address.
    ///
    /// The BPA will update its routing information accordingly.
    ///
    /// Returns `Ok(true)` when the adjacency was added, and `Ok(false)` when it was not. An address carries one adjacency per CLA, so a second `add_peer` at an address this CLA already holds is refused, and the node IDs of the existing adjacency are left as they were: a CLA that wants to replace it removes it first. An adjacency removed while it was being added, by `remove_peer` or by the CLA unregistering, also reports `false`, and so does a call made once the CLA has begun unregistering.
    async fn add_peer(
        &self,
        cla_addr: ClaAddress,
        node_ids: &[hardy_bpv7::eid::NodeId],
    ) -> Result<bool>;

    /// Notifies the BPA that a peer is no longer reachable at a given `ClaAddress`.
    /// The BPA will update its routing information to remove all paths through this address.
    async fn remove_peer(&self, cla_addr: &ClaAddress) -> Result<bool>;

    /// Reports the final outcome of a transfer previously answered
    /// [`ForwardBundleResult::Accepted`].
    ///
    /// Every accepted transfer resolves exactly once: `Completed`, `Failed`,
    /// or implicitly outcome-unknown when the CLA unregisters or the peer is
    /// removed. An outcome is honoured only while the named bundle is still
    /// awaiting one via a peer of the reporting CLA; anything else — already
    /// resolved, expired, another CLA's transfer — is logged and dropped.
    async fn transfer_outcome(&self, bundle_id: &Id, outcome: TransferOutcome) -> Result<()>;
}

#[cfg(test)]
mod tests {
    use super::*;

    // ClaAddress round-trips through (ClaAddressType, Bytes) conversion.
    #[test]
    fn test_address_parsing() {
        // TCP address: parse from string representation
        let tcp_addr: core::net::SocketAddr = "192.168.1.1:4556".parse().unwrap();
        let cla_addr = ClaAddress::Tcp(tcp_addr);
        assert_eq!(cla_addr.address_type(), ClaAddressType::Tcp);

        // Round-trip: ClaAddress -> (type, bytes) -> ClaAddress
        let (addr_type, bytes): (ClaAddressType, Bytes) = cla_addr.clone().into();
        assert_eq!(addr_type, ClaAddressType::Tcp);
        let recovered = ClaAddress::try_from((addr_type, bytes)).unwrap();
        assert_eq!(recovered, cla_addr);

        // IPv6 TCP address
        let tcp_v6: core::net::SocketAddr = "[::1]:4556".parse().unwrap();
        let cla_v6 = ClaAddress::Tcp(tcp_v6);
        let (t, b): (ClaAddressType, Bytes) = cla_v6.clone().into();
        let recovered = ClaAddress::try_from((t, b)).unwrap();
        assert_eq!(recovered, cla_v6);

        // Private address
        let private_data = Bytes::from_static(b"\x01\x02\x03\x04");
        let private_addr = ClaAddress::Private(private_data.clone());
        assert_eq!(private_addr.address_type(), ClaAddressType::Private);

        let (t, b): (ClaAddressType, Bytes) = private_addr.clone().into();
        assert_eq!(t, ClaAddressType::Private);
        let recovered = ClaAddress::try_from((t, b)).unwrap();
        assert_eq!(recovered, private_addr);

        // Invalid TCP bytes should error
        let bad_bytes = Bytes::from_static(b"not-a-socket-addr");
        let result = ClaAddress::try_from((ClaAddressType::Tcp, bad_bytes));
        assert!(result.is_err());
    }
}
