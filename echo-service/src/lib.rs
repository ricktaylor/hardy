//! Bundle echo service for the Hardy BPA.
//!
//! Implements the echo service of draft-ietf-dtn-echo-service: for each
//! request bundle delivered to a registered endpoint, the service builds a
//! response bundle, sourced from that endpoint and addressed to the request's
//! source, with its own creation timestamp and the request's payload in a
//! payload block with the request payload block's CRC type. The response is
//! submitted to the BPA, which forwards it like any bundle the node sources.
//!
//! # Key types
//!
//! - [`EchoService`] — the service implementation, one instance per registered endpoint.
//!
//! # Feature flags
//!
//! - `std` — the standard library (default); `hardy-bpa` does not build without it yet.
//! - `instrument` — a `tracing` span on each delivery, carrying the bundle id.

use core::fmt::{self, Debug, Formatter};

use hardy_async::sync::spin::Once;
use hardy_bpa::{
    Bytes, async_trait,
    services::{self, Service, ServiceSink, StatusNotify},
    stream::{Receiver, Segment, buffer_stream},
};
use hardy_bpv7::{bundle::Id, eid::Eid, status_report::ReasonCode};
use time::OffsetDateTime;
#[cfg(feature = "instrument")]
use tracing::instrument;
use tracing::{debug, warn};

mod response;

/// A BPA service that echoes received bundles back to their source.
///
/// A bundle delivered to the registered endpoint is answered with a response
/// bundle that carries its payload back to its source, as ICMP echo does for
/// IP.
#[derive(Default)]
pub struct EchoService {
    /// Set once, when the BPA registers the service.
    registration: Once<Registration>,
}

/// The endpoint the service is registered on, and the sink the BPA handed it.
struct Registration {
    endpoint: Eid,
    sink: Box<dyn ServiceSink>,
}

impl EchoService {
    /// Creates an `EchoService` with no BPA sink attached.
    ///
    /// The service reflects a payload of any length the BPA delivers.
    /// draft-ietf-dtn-echo-service §5.3 asks that the size of the requests an
    /// echo service answers be limited, and lets the BPA provide the limit
    /// before delivery; here the BPA's bound on the size of a bundle it
    /// accepts is that limit, since a response is the same size as its
    /// request and a path size probe (`bp ping -s`) needs the largest payload
    /// the network carries.
    pub fn new() -> Self {
        EchoService {
            registration: Once::new(),
        }
    }

    /// Unregisters the service from the BPA, if it was registered.
    pub async fn unregister(&self) {
        if let Some(registration) = self.registration.get() {
            registration.sink.unregister().await;
        }
    }

    async fn echo(&self, bundle_id: &Id, data: Bytes) -> services::Result<()> {
        let Some(Registration { endpoint, sink }) = self.registration.get() else {
            return Ok(());
        };

        // `Ok` for a request that gets no response completes its delivery; an
        // `Err` would have the BPA retry a delivery that cannot succeed. Only
        // a failed send is transient.
        let Ok(response) = response::build(endpoint, data)
            .inspect_err(|reason| debug!(bundle.id = %bundle_id, %reason, "Not echoing bundle"))
        else {
            return Ok(());
        };

        sink.send(&mut Bytes::from(response))
            .await
            .inspect_err(|e| {
                warn!(bundle.id = %bundle_id, error = ?e, "Failed to send echo response");
            })?;
        Ok(())
    }
}

// By hand: the sink is a trait object without `Debug`.
impl Debug for EchoService {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("EchoService")
            .field("registered", &self.registration.is_completed())
            .finish()
    }
}

#[async_trait]
impl Service for EchoService {
    /// Stores the endpoint and the sink the responses are sent through.
    async fn on_register(&self, endpoint: &Eid, sink: Box<dyn ServiceSink>) {
        self.registration.call_once(|| Registration {
            endpoint: endpoint.clone(),
            sink,
        });
    }

    /// Does nothing: the sink is the only resource.
    async fn on_unregister(&self) {}

    /// Does nothing: a status report is not echoed.
    async fn on_status_notify(
        &self,
        _bundle_id: &Id,
        _from: &Eid,
        _kind: StatusNotify,
        _reason: ReasonCode,
        _timestamp: Option<OffsetDateTime>,
    ) {
    }

    // Interim: the request is buffered whole before it is parsed (see
    // bpa/docs/streaming_pipeline_design.md).
    #[cfg_attr(
        feature = "instrument",
        instrument(skip_all, fields(bundle.id = %bundle_id))
    )]
    async fn on_deliver(
        &self,
        bundle_id: &Id,
        _expiry: OffsetDateTime,
        total_len: u64,
        stream: &mut dyn Receiver<Segment>,
    ) -> services::Result<()> {
        let data = buffer_stream(stream, total_len).await?;
        self.echo(bundle_id, data).await
    }
}
