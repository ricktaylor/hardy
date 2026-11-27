//! Bundle echo service for the Hardy BPA.
//!
//! Implements a simple echo (ping) service: for each received bundle it builds a
//! fresh response bundle that reflects the payload back to the sender, conforming
//! to the BPv7 Echo Service specification (draft-taylor-dtn-echo-service). The
//! response is a freshly-sourced bundle (new creation timestamp) sourced from the
//! pinged endpoint and addressed to the request's source; only the payload is
//! reflected. The response is submitted to the BPA for normal forwarding.
//!
//! # Key types
//!
//! - [`EchoService`] — the service implementation; one instance serves every
//!   endpoint it is registered on, answering each request from the endpoint
//!   that was pinged.

use std::{
    collections::HashMap,
    fmt::{self, Debug, Formatter},
    sync::Arc,
};

use hardy_async::sync::spin::Mutex;
use hardy_bpa::{
    Bytes, Error, async_trait,
    services::{ServiceSink, StatusNotify},
    stream::{Receiver, Segment, buffer_stream},
};
use hardy_bpv7::{
    builder::Builder,
    bundle::{Flags, Id},
    creation_timestamp::CreationTimestamp,
    eid::Eid,
    parse::{Parsed, parse},
    status_report::ReasonCode,
};
use tracing::{debug, warn};

/// A BPA service that echoes received bundles back to their source.
///
/// A bundle delivered to a registered endpoint is answered with a fresh
/// bundle that reflects the payload back to its source: the DTN equivalent of
/// ICMP echo. One instance may be registered on several endpoints: each has
/// its own sink, and a response is sent through the sink of the endpoint that
/// was pinged.
pub struct EchoService {
    /// The communication channel back to the BPA for each registered endpoint.
    sinks: Mutex<HashMap<Eid, Arc<dyn ServiceSink>>>,
}

impl Debug for EchoService {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let endpoints: Vec<Eid> = self.sinks.lock().keys().cloned().collect();
        f.debug_struct("EchoService")
            .field("endpoints", &endpoints)
            .finish_non_exhaustive()
    }
}

impl Default for EchoService {
    fn default() -> Self {
        Self::new()
    }
}

impl EchoService {
    /// Creates a new `EchoService`, registered on no endpoint.
    pub fn new() -> Self {
        EchoService {
            sinks: Mutex::new(HashMap::new()),
        }
    }

    /// Unregisters every endpoint this service is registered on.
    pub async fn unregister(&self) {
        let sinks: Vec<_> = self.sinks.lock().values().cloned().collect();
        for sink in sinks {
            sink.unregister().await;
        }
    }

    async fn echo(&self, endpoint: &Eid, data: Bytes) -> Result<(), Error> {
        // The sink is cloned out, so the lock is not held across the send.
        let Some(sink) = self.sinks.lock().get(endpoint).cloned() else {
            return Ok(());
        };

        // A malformed bundle is a permanent failure: an error would park it
        // for a retry that cannot succeed. Only a failed send is transient.
        let Ok(Parsed { data, bundle, .. }) =
            parse(data).inspect_err(|e| debug!("Failed to parse incoming bundle: {e:?}"))
        else {
            return Ok(());
        };

        // A bundle from the null endpoint has no return path, and an echoed
        // administrative record would reflect status reports and loop.
        if bundle.primary.id.source.is_null() {
            debug!("Not echoing bundle from the null endpoint");
            return Ok(());
        }
        if bundle.primary.flags.is_admin_record {
            debug!("Not echoing administrative record");
            return Ok(());
        }

        let Some(payload) = bundle.blocks.get(&1).and_then(|block| block.payload(&data)) else {
            debug!("Incoming bundle has no payload block");
            return Ok(());
        };

        debug!(
            source = %bundle.primary.id.source,
            destination = %bundle.primary.destination,
            "Received bundle, building echo response"
        );

        // The response is a fresh bundle from the pinged endpoint back to the
        // request's source, with the request's lifetime, which the BPA bounds
        // as for any bundle.
        let mut builder = Builder::new(
            bundle.primary.destination.clone(),
            bundle.primary.id.source.clone(),
        )
        .with_lifetime(bundle.primary.lifetime)
        .with_flags(response_flags(&bundle.primary.flags));

        // The response's reports go to the request's report-to, so an observer
        // follows both legs of the exchange.
        if requested_status_reports(&bundle.primary.flags) {
            builder = builder.with_report_to(bundle.primary.report_to.clone());
        }

        // Building from a parsed bundle is deterministic, so a failure is
        // permanent too.
        let Ok((_, response)) = builder
            .with_payload(payload.into())
            .build(CreationTimestamp::now())
            .inspect_err(|e| debug!("Failed to build echo response: {e:?}"))
        else {
            return Ok(());
        };

        debug!(
            source = %bundle.primary.destination,
            destination = %bundle.primary.id.source,
            "Sending echo response"
        );

        sink.send(&mut hardy_bpa::Bytes::from(response))
            .await
            .inspect_err(|e| {
                warn!("Failed to send echo response: {e:?}");
            })?;

        Ok(())
    }
}

#[async_trait]
impl hardy_bpa::services::Service for EchoService {
    /// Stores the endpoint's sink, for echoing bundles delivered to it.
    async fn on_register(&self, endpoint: &Eid, sink: Box<dyn ServiceSink>) {
        self.sinks.lock().insert(endpoint.clone(), Arc::from(sink));
    }

    /// Releases the endpoint's sink.
    async fn on_unregister(&self, endpoint: &Eid) {
        self.sinks.lock().remove(endpoint);
    }

    /// Does nothing: a status report is not echoed.
    async fn on_status_notify(
        &self,
        _bundle_id: &Id,
        _from: &Eid,
        _kind: StatusNotify,
        _reason: ReasonCode,
        _timestamp: Option<time::OffsetDateTime>,
    ) {
    }

    // Interim: the request is buffered whole before it is parsed (see
    // bpa/docs/streaming_pipeline_design.md).
    async fn on_deliver(
        &self,
        endpoint: &Eid,
        _bundle_id: &Id,
        _expiry: time::OffsetDateTime,
        total_len: u64,
        stream: &mut dyn Receiver<Segment>,
    ) -> hardy_bpa::services::Result<()> {
        let data = buffer_stream(stream, total_len).await?;
        self.echo(endpoint, data).await.map_err(Into::into)
    }
}

fn requested_status_reports(flags: &Flags) -> bool {
    flags.receipt_report_requested
        || flags.forward_report_requested
        || flags.delivery_report_requested
        || flags.delete_report_requested
}

// draft-taylor-dtn-echo-service: the response reflects do-not-fragment,
// mirrors the status-report flags and report-status-time only when the
// request asked for reports, and takes the node-sourced default for every
// other flag.
fn response_flags(request: &Flags) -> Flags {
    let mut flags = Flags {
        do_not_fragment: request.do_not_fragment,
        ..Default::default()
    };
    if requested_status_reports(request) {
        flags.report_status_time = request.report_status_time;
        flags.receipt_report_requested = request.receipt_report_requested;
        flags.forward_report_requested = request.forward_report_requested;
        flags.delivery_report_requested = request.delivery_report_requested;
        flags.delete_report_requested = request.delete_report_requested;
    }
    flags
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requested_status_reports_is_true_for_any_report_flag() {
        assert!(!requested_status_reports(&Flags::default()));

        for set in [
            |f: &mut Flags| f.receipt_report_requested = true,
            |f: &mut Flags| f.forward_report_requested = true,
            |f: &mut Flags| f.delivery_report_requested = true,
            |f: &mut Flags| f.delete_report_requested = true,
        ] {
            let mut flags = Flags::default();
            set(&mut flags);
            assert!(requested_status_reports(&flags));
        }
    }

    #[test]
    fn response_flags_without_a_report_request_mirror_only_do_not_fragment() {
        let request = Flags {
            do_not_fragment: true,
            report_status_time: true,
            is_admin_record: true,
            app_ack_requested: true,
            ..Default::default()
        };

        assert_eq!(
            response_flags(&request),
            Flags {
                do_not_fragment: true,
                ..Default::default()
            }
        );
        assert_eq!(response_flags(&Flags::default()), Flags::default());
    }

    #[test]
    fn response_flags_with_a_report_request_mirror_the_report_flags() {
        let request = Flags {
            delivery_report_requested: true,
            delete_report_requested: true,
            report_status_time: true,
            ..Default::default()
        };

        assert_eq!(
            response_flags(&request),
            Flags {
                delivery_report_requested: true,
                delete_report_requested: true,
                report_status_time: true,
                ..Default::default()
            }
        );
    }
}
