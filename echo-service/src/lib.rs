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
    async_trait,
    services::StatusNotify,
    stream::{Receiver, Segment, buffer_stream},
};
use hardy_bpv7::{
    // `Flags` is the bundle's; the block's flags are aliased (C20).
    block::{Flags as BlockFlags, Type},
    builder::Builder,
    bundle::{Flags, Id},
    creation_timestamp::CreationTimestamp,
    eid::{Eid, IpnServiceNumber, Service},
    parse::{Parsed, parse},
    status_report::ReasonCode,
};
use time::OffsetDateTime;
#[cfg(feature = "instrument")]
use tracing::instrument;
use tracing::{debug, warn};

// RFC 9171 §4.1: the payload block's block number is 1.
const PAYLOAD_BLOCK_NUMBER: u64 = 1;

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
    sink: Box<dyn hardy_bpa::services::ServiceSink>,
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

    async fn echo(&self, bundle_id: &Id, data: hardy_bpa::Bytes) -> Result<(), hardy_bpa::Error> {
        let Some(Registration { endpoint, sink }) = self.registration.get() else {
            return Ok(());
        };

        // A malformed bundle is a permanent failure: an error would park it
        // for a retry that cannot succeed. Only a failed send is transient.
        let Ok(Parsed { data, bundle, .. }) = parse(data).inspect_err(
            |e| debug!(bundle.id = %bundle_id, error = ?e, "Failed to parse incoming bundle"),
        ) else {
            return Ok(());
        };

        // A bundle from the null endpoint has no return path, and an echoed
        // administrative record would reflect status reports and loop.
        if bundle.primary.id.source.is_null() {
            debug!(bundle.id = %bundle_id, "Not echoing bundle from the null endpoint");
            return Ok(());
        }
        if bundle.primary.flags.is_admin_record {
            debug!(bundle.id = %bundle_id, "Not echoing administrative record");
            return Ok(());
        }

        // draft-ietf-dtn-echo-service §3.3.1: only an echo service sources a
        // bundle from an echo service endpoint, and only a response, so this
        // request is another echo service's response (see docs/design.md,
        // "Requests from echo service endpoints").
        if is_echo_service_endpoint(&bundle.primary.id.source, endpoint) {
            debug!(bundle.id = %bundle_id, "Not echoing bundle from an echo service endpoint");
            return Ok(());
        }

        let Some(payload_block) = bundle.blocks.get(&PAYLOAD_BLOCK_NUMBER) else {
            debug!(bundle.id = %bundle_id, "Incoming bundle has no payload block");
            return Ok(());
        };

        // RFC 9172 §1.4 makes this node the security acceptor of a BCB over the
        // payload, and the service holds no keys (see docs/design.md, "Encrypted
        // payloads").
        if payload_block.bcb.is_some() {
            debug!(bundle.id = %bundle_id, "Not echoing encrypted payload");
            return Ok(());
        }

        let Some(payload) = payload_block.payload(&data) else {
            debug!(bundle.id = %bundle_id, "Incoming bundle has no payload data");
            return Ok(());
        };
        let crc_type = payload_block.crc_type;

        debug!(
            bundle.id = %bundle_id,
            source = %bundle.primary.id.source,
            destination = %bundle.primary.destination,
            "Received bundle, building echo response"
        );

        // The BPA has no bundle lifetime policy to bound the request's lifetime.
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

        // The payload block takes the request payload block's CRC type,
        // including no CRC, so a peer that omits the CRC it cannot verify
        // receives a response without one. RFC 9171 §4.3.2 leaves the CRC of
        // a canonical block optional. The primary block keeps the builder's
        // CRC-32C: it is new content, and §4.3.1 requires its CRC type to be
        // non-zero.
        //
        // Building from a parsed bundle is deterministic, so a failure is
        // permanent too.
        let Ok((_, response)) = builder
            .add_extension_block(Type::Payload)
            .map(|payload_block| {
                payload_block
                    .with_flags(BlockFlags {
                        delete_bundle_on_failure: true,
                        ..Default::default()
                    })
                    .with_crc_type(crc_type)
                    .build(payload.into())
            })
            .and_then(|builder| builder.build(CreationTimestamp::now()))
            .inspect_err(
                |e| debug!(bundle.id = %bundle_id, error = ?e, "Failed to build echo response"),
            )
        else {
            return Ok(());
        };

        debug!(
            bundle.id = %bundle_id,
            source = %bundle.primary.destination,
            destination = %bundle.primary.id.source,
            "Sending echo response"
        );

        sink.send(&mut hardy_bpa::Bytes::from(response))
            .await
            .inspect_err(
                |e| warn!(bundle.id = %bundle_id, error = ?e, "Failed to send echo response"),
            )?;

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
impl hardy_bpa::services::Service for EchoService {
    /// Stores the endpoint and the sink the responses are sent through.
    async fn on_register(&self, endpoint: &Eid, sink: Box<dyn hardy_bpa::services::ServiceSink>) {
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
    ) -> hardy_bpa::services::Result<()> {
        let data = buffer_stream(stream, total_len).await?;
        self.echo(bundle_id, data).await.map_err(Into::into)
    }
}

// The first value of the Standards Action range from which
// draft-ietf-dtn-echo-service §6.1 asks IANA to assign the echo service
// number, written TBD1 in the draft.
const ECHO_SERVICE_NUMBER: IpnServiceNumber = 128;

// draft-ietf-dtn-echo-service §3.3.1: an EID with the well-known echo service
// number, or with the service of the endpoint this service is registered on.
fn is_echo_service_endpoint(source: &Eid, endpoint: &Eid) -> bool {
    match source.service() {
        Some(Service::Ipn(ECHO_SERVICE_NUMBER)) => true,
        Some(service) => endpoint.service() == Some(service),
        None => false,
    }
}

fn requested_status_reports(flags: &Flags) -> bool {
    flags.receipt_report_requested
        || flags.forward_report_requested
        || flags.delivery_report_requested
        || flags.delete_report_requested
}

// draft-ietf-dtn-echo-service §3.3.2.1: the response copies `do_not_fragment`,
// mirrors the four status-report-request flags and `report_status_time` only
// when the request asked for a status report, and takes the default for every
// other bundle processing control flag.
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
