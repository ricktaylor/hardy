use alloc::sync::Arc;

use hardy_bpa::{
    async_trait,
    cla::{Acceptance, Sink},
    service::{
        self, Service, ServiceContext, ServiceFactory, ServiceSink, StatusNotify,
        service_factory_fn,
    },
    stream::{Receiver, Segment, buffer_stream},
};
use hardy_bpv7::{bundle::Id, eid::Eid, status_report::ReasonCode};
use time::OffsetDateTime;
use tracing::{debug, warn};

use crate::{Error, pdu};

/// BIBE Decapsulation Service.
///
/// Receives outer bundles, extracts the inner bundle from the payload,
/// and re-injects it into the BPA through the CLA's sink.
pub struct DecapService {
    /// The BIBE CLA's way into the BPA: an inner bundle is dispatched as
    /// received from the tunnel, which is the CLA's act, not the service's.
    cla_sink: Arc<dyn Sink>,

    /// Communication channel back to the BPA, for the service's whole
    /// active lifetime.
    _sink: Arc<dyn ServiceSink>,
}

impl DecapService {
    /// A factory for a decapsulation service that re-injects the inner
    /// bundles it extracts through `cla_sink`, the BIBE CLA's sink.
    pub fn factory(cla_sink: Arc<dyn Sink>) -> impl ServiceFactory {
        service_factory_fn(move |cx: ServiceContext| {
            Ok(Arc::new(Self {
                cla_sink,
                _sink: cx.sink,
            }))
        })
    }
}

#[async_trait]
impl Service for DecapService {
    // INTERIM BUFFERING: decapsulation parses the whole outer bundle with a
    // whole-buffer codec, so the stream is assembled in memory via
    // `stream::buffer_stream` first. This is a deliberate stepping stone
    // toward the full streaming pipeline; see
    // bpa/docs/streaming_pipeline_design.md.
    async fn on_deliver(
        &self,
        _bundle_id: &Id,
        _expiry: OffsetDateTime,
        total_len: u64,
        stream: &mut dyn Receiver<Segment>,
    ) -> service::Result<()> {
        let data = buffer_stream(stream, total_len).await?;

        // A malformed outer bundle is a permanent failure: log and accept it,
        // so it is not parked for a retry that could never succeed.
        let mut inner = match pdu::decapsulate(data) {
            Ok(inner) => inner,
            Err(e) => {
                warn!("BIBE decapsulation failed: {e}");
                return Ok(());
            }
        };

        debug!("BIBE decapsulated bundle, dispatching");
        // INTERIM BUFFERING: the inner bundle is already whole in memory,
        // so it enters the BPA as a one-segment stream.
        match self.cla_sink.dispatch(None, None, &mut inner).await {
            Ok(Acceptance::Accepted) => Ok(()),
            // A refusal is deterministic for these bytes (the inner cannot
            // outgrow the outer, so this is not a size race): accept the
            // outer bundle rather than park it for a retry that could never
            // succeed — the same rule as a malformed outer.
            Ok(Acceptance::Refused) => {
                warn!("Decapsulated bundle refused by the BPA, outer bundle consumed");
                Ok(())
            }
            // A dispatch fault is transient: propagate it so the outer
            // bundle is parked and retried rather than dropped.
            Err(e) => {
                warn!("Failed to dispatch decapsulated bundle: {e}");
                Err(service::Error::Internal(Error::Cla(e).into()))
            }
        }
    }

    /// No-op; the decapsulation service sends no bundles of its own.
    async fn on_status_notify(
        &self,
        _bundle_id: &Id,
        _from: &Eid,
        _kind: StatusNotify,
        _reason: ReasonCode,
        _timestamp: Option<OffsetDateTime>,
    ) {
        // Do nothing
    }
}
