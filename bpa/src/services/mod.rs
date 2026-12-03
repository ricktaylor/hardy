pub(crate) mod registry;

use core::{
    fmt::{self, Display, Formatter},
    time::Duration,
};

use hardy_async::async_trait;
use hardy_bpv7::{bundle::Id, eid::Eid, status_report::ReasonCode};
use thiserror::Error;
use time::OffsetDateTime;

use crate::{
    Bytes, node_ids,
    stream::{BufferError, Receiver, Segment, buffer_stream},
};

/// A specialized `Result` type for service operations.
pub type Result<T> = core::result::Result<T, Error>;

/// Errors of service registration and bundle sending.
#[derive(Debug, Error)]
pub enum Error {
    /// The service ID is already registered.
    #[error("there is already a service registered as {0}")]
    ServiceIdInUse(String),

    /// The dtn service name is not valid.
    #[error("invalid dtn service name {0}")]
    DtnInvalidServiceName(String),

    /// The service ID denotes the node's administrative endpoint, which no
    /// service can claim (RFC 9758 Section 5.7).
    #[error("service id {0} identifies the administrative endpoint (RFC 9758 Section 5.7)")]
    AdministrativeEndpoint(String),

    /// No ipn node ID is configured, so no ipn service can register.
    #[error("there is no ipn node id configured")]
    NoIpnNodeId,

    /// No dtn node ID is configured, so no dtn service can register.
    #[error("there is no dtn node id configured")]
    NoDtnNodeId,

    /// The sink has been dropped or the BPA has shut down.
    #[error("the sink is disconnected")]
    Disconnected,

    /// The payload exceeds `max`: the BPA's `max_bundle_size`, a stream's
    /// declared `total_len`, or a transport sink's own limit.
    #[error("payload too large: {size} bytes exceeds the maximum of {max} bytes")]
    PayloadTooLarge {
        /// The size that crossed the limit.
        size: u64,
        /// The limit crossed.
        max: u64,
    },

    /// A bundle stream completed with fewer bytes than its declared
    /// `total_len`.
    #[error("bundle stream delivered {size} bytes of the {expected} declared")]
    PayloadUnderrun {
        /// The bytes delivered.
        size: u64,
        /// The declared `total_len`.
        expected: u64,
    },

    /// A stream declared a `total_len` too large to address on this
    /// target.
    #[error("declared length of {total_len} bytes is unaddressable on this target")]
    PayloadUnaddressable {
        /// The declared length.
        total_len: u64,
    },

    /// The node ID configuration does not support the service's scheme.
    #[error(transparent)]
    NodeId(#[from] node_ids::Error),

    /// The destination EID is not valid for sending.
    #[error("invalid bundle destination {0}")]
    InvalidDestination(Eid),

    /// The bundle is a fragment, which a source never emits (RFC 9171
    /// Section 5.8).
    #[error("cannot originate a bundle fragment")]
    FragmentedBundle,

    /// The producer dropped its sender before the final segment.
    #[error("the bundle stream was cancelled before completion")]
    StreamCancelled,

    /// The bundle was dropped before it was stored: by an Originate
    /// filter, an origination gate check, or an explicit Drop route.
    #[error("bundle dropped{}", DroppedReason(.0))]
    Dropped(Option<ReasonCode>),

    /// A bundle with the same identity already exists in storage.
    #[error("duplicate bundle already exists")]
    DuplicateBundle,

    /// The bundle failed BPv7 validation.
    #[error(transparent)]
    InvalidBundle(#[from] hardy_bpv7::Error),

    /// An error of an underlying subsystem.
    #[error(transparent)]
    Internal(#[from] Box<dyn core::error::Error + Send + Sync>),
}

struct DroppedReason<'a>(&'a Option<ReasonCode>);

impl Display for DroppedReason<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(reason) => write!(f, " ({reason:?})"),
            None => Ok(()),
        }
    }
}

/// The bundle status event reported to a service: the four status
/// assertions of RFC 9171 Section 6.1.1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusNotify {
    /// The bundle was received by the reporting node.
    Received,
    /// The bundle was forwarded by the reporting node.
    Forwarded,
    /// The bundle was delivered to its destination endpoint.
    Delivered,
    /// The bundle was deleted by the reporting node.
    Deleted,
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

/// A payload-level endpoint: it receives decoded payloads and sends data the
/// BPA wraps in bundles. For raw bundle access, see [`Service`].
///
/// The application stores the [`ApplicationSink`] it receives in
/// [`on_register`](Self::on_register) for its active lifetime: a dropped
/// sink unregisters it. After unregistration every sink operation fails
/// with [`Error::Disconnected`].
#[async_trait]
pub trait Application: Send + Sync {
    /// Called once the application is registered under `source`, with the
    /// `sink` it stores.
    async fn on_register(&self, source: &Eid, sink: Box<dyn ApplicationSink>);

    /// Called when the application is unregistered, by its own request or
    /// the BPA's shutdown.
    async fn on_unregister(&self);

    /// Called with a payload delivered to this application as a stream of
    /// `total_len` bytes, whose source endpoint is `bundle_id.source`.
    ///
    /// The implementation pulls until [`Segment::Final`]. An
    /// `Err(`[`RecvError`](crate::stream::RecvError)`)` before `Final` is an
    /// aborted delivery, which must not be acted on or answered `Ok`.
    /// Returning `Err` parks the bundle until a service registers on the
    /// same EID again. [`buffer_stream`] gathers the whole payload, with
    /// errors that convert into this module's [`enum@Error`].
    async fn on_deliver(
        &self,
        bundle_id: &Id,
        expiry: OffsetDateTime,
        ack_requested: bool,
        total_len: u64,
        stream: &mut dyn Receiver<Segment>,
    ) -> Result<()>;

    /// Called with a status report received for a bundle this application
    /// sent.
    async fn on_status_notify(
        &self,
        bundle_id: &Id,
        from: &Eid,
        kind: StatusNotify,
        reason: ReasonCode,
        timestamp: Option<OffsetDateTime>,
    );
}

/// Options of a bundle built by [`ApplicationSink::send`]; every field
/// defaults to `false`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SendOptions {
    /// Set the "do not fragment" flag (RFC 9171 Section 4.2.3).
    pub do_not_fragment: bool,
    /// Request an application-level acknowledgement from the destination.
    pub request_ack: bool,
    /// Include timestamps in status reports (RFC 9171 Section 6.1.1).
    pub report_status_time: bool,
    /// Request a "received" status report from each forwarding node.
    pub notify_reception: bool,
    /// Request a "forwarded" status report from each forwarding node.
    pub notify_forwarding: bool,
    /// Request a "delivered" status report from the destination.
    pub notify_delivery: bool,
    /// Request a "deleted" status report if the bundle is deleted.
    pub notify_deletion: bool,
}

/// An [`Application`]'s channel back to the BPA, stored for the
/// application's active lifetime.
#[async_trait]
pub trait ApplicationSink: Send + Sync {
    /// Unregisters the application; the same as dropping the sink.
    async fn unregister(&self);

    /// Sends a payload to `destination`, wrapped in a bundle by the BPA.
    async fn send(
        &self,
        destination: Eid,
        data: Bytes,
        lifetime: Duration,
        options: Option<SendOptions>,
    ) -> Result<Id>;

    /// Sends a payload supplied as a one-shot stream of exactly `total_len`
    /// bytes, wrapped in a bundle by the BPA.
    ///
    /// An over- or under-delivering producer is rejected
    /// ([`PayloadTooLarge`](Error::PayloadTooLarge),
    /// [`PayloadUnderrun`](Error::PayloadUnderrun)), one that goes away
    /// before its final segment cancels the send
    /// ([`StreamCancelled`](Error::StreamCancelled)), and a
    /// creation-timestamp collision is [`DuplicateBundle`](Error::DuplicateBundle).
    /// The provided implementation buffers the stream and delegates to
    /// [`send`](Self::send).
    async fn send_streamed(
        &self,
        destination: Eid,
        total_len: u64,
        stream: &mut dyn Receiver<Segment>,
        lifetime: Duration,
        options: Option<SendOptions>,
    ) -> Result<Id> {
        let data = buffer_stream(stream, total_len).await?;
        self.send(destination, data, lifetime, options).await
    }
}

/// A bundle-level endpoint: it receives raw bundle bytes and sends bundles
/// it built itself, which the BPA parses and validates.
///
/// The service stores the [`ServiceSink`] it receives in
/// [`on_register`](Self::on_register) for its active lifetime: a dropped
/// sink unregisters it. After unregistration every sink operation fails
/// with [`Error::Disconnected`].
#[async_trait]
pub trait Service: Send + Sync {
    /// Called once the service is registered under `endpoint`, with the
    /// `sink` it stores.
    async fn on_register(&self, endpoint: &Eid, sink: Box<dyn ServiceSink>);

    /// Called when the service is unregistered, by its own request or the
    /// BPA's shutdown.
    async fn on_unregister(&self);

    /// Called with a bundle delivered to this service as a stream of
    /// `total_len` bytes.
    ///
    /// The implementation pulls until [`Segment::Final`]. An
    /// `Err(`[`RecvError`](crate::stream::RecvError)`)` before `Final` is an
    /// aborted delivery, which must not be acted on or answered `Ok`.
    /// Returning `Err` parks the bundle until a service registers on the
    /// same EID again. [`buffer_stream`] gathers the whole bundle, with
    /// errors that convert into this module's [`enum@Error`].
    async fn on_deliver(
        &self,
        bundle_id: &Id,
        expiry: OffsetDateTime,
        total_len: u64,
        stream: &mut dyn Receiver<Segment>,
    ) -> Result<()>;

    /// Called with a status report received for a bundle this service sent.
    async fn on_status_notify(
        &self,
        bundle_id: &Id,
        from: &Eid,
        kind: StatusNotify,
        reason: ReasonCode,
        timestamp: Option<OffsetDateTime>,
    );
}

/// A [`Service`]'s channel back to the BPA, stored for the service's active
/// lifetime.
#[async_trait]
pub trait ServiceSink: Send + Sync {
    /// Unregisters the service; the same as dropping the sink.
    async fn unregister(&self);

    /// Sends a bundle as a stream of [`Segment`]s, which the BPA parses and
    /// validates. Dropping the producer before [`Segment::Final`] cancels the
    /// send with [`Error::StreamCancelled`]. A complete bundle in memory is
    /// sent as `sink.send(&mut data)`, since `Bytes` is a [`Receiver`].
    async fn send(&self, stream: &mut dyn Receiver<Segment>) -> Result<Id>;
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub struct NullService;

    #[async_trait]
    impl Service for NullService {
        async fn on_register(&self, _: &Eid, _: Box<dyn ServiceSink>) {}

        async fn on_unregister(&self) {}

        async fn on_deliver(
            &self,
            _: &Id,
            _: OffsetDateTime,
            _: u64,
            _: &mut dyn Receiver<Segment>,
        ) -> Result<()> {
            Ok(())
        }

        async fn on_status_notify(
            &self,
            _: &Id,
            _: &Eid,
            _: StatusNotify,
            _: ReasonCode,
            _: Option<OffsetDateTime>,
        ) {
        }
    }
}
