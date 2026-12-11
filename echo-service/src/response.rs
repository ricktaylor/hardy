//! The response bundle derived from a request, as draft-ietf-dtn-echo-service
//! §3.3 specifies it, and the reasons a request gets none.

use hardy_bpa::Bytes;
use hardy_bpv7::{
    // `Error` is this module's; the bpv7 crate's is aliased (C20).
    Error as Bpv7Error,
    // `Flags` is the bundle's; the block's flags are aliased (C20).
    block::{Flags as BlockFlags, Type},
    builder::{self, Builder},
    bundle::{Bundle, Flags},
    creation_timestamp::CreationTimestamp,
    eid::{Eid, IpnServiceNumber, Service},
    parse::{Parsed, parse},
};
use thiserror::Error;

/// The reason a request gets no response.
#[derive(Debug, Error)]
pub enum Error {
    /// The request does not parse as a bundle.
    #[error("malformed request: {0}")]
    Malformed(#[from] Bpv7Error),
    /// The request comes from the null endpoint and has no return path.
    #[error("the source is the null endpoint")]
    NullSource,
    /// The request's payload is an administrative record.
    ///
    /// Reflecting one would echo status reports and loop.
    #[error("the payload is an administrative record")]
    AdministrativeRecord,
    /// The request comes from an echo service endpoint, so it is another echo
    /// service's response (draft-ietf-dtn-echo-service §3.3.1).
    #[error("the source is an echo service endpoint")]
    EchoServiceSource,
    /// The request has no payload block, or its payload is not in the
    /// delivered data.
    #[error("no payload")]
    NoPayload,
    /// The payload block is the target of a Block Confidentiality Block.
    #[error("the payload block is under a BCB")]
    EncryptedPayload,
    /// The `Builder` fails to build the response bundle.
    #[error("response not built: {0}")]
    Build(#[from] builder::Error),
}

pub type Result<T> = core::result::Result<T, Error>;

// RFC 9171 §4.1: the payload block's block number is 1.
const PAYLOAD_BLOCK_NUMBER: u64 = 1;

// The first value of the Standards Action range from which
// draft-ietf-dtn-echo-service §6.1 asks IANA to assign the echo service
// number, written TBD1 in the draft.
const ECHO_SERVICE_NUMBER: IpnServiceNumber = 128;

/// Builds the response to the request `data`, delivered to the echo service
/// endpoint `endpoint`.
///
/// The response is a new bundle from `endpoint` back to the request's source.
/// It carries the request's payload in a payload block with the request
/// payload block's CRC type, under the request's lifetime and the flags
/// [`flags`] derives.
pub fn build(endpoint: &Eid, data: Bytes) -> Result<Box<[u8]>> {
    let Parsed {
        data,
        bundle: Bundle { primary, blocks },
        ..
    } = parse(data)?;

    if primary.id.source.is_null() {
        return Err(Error::NullSource);
    }
    if primary.flags.is_admin_record {
        return Err(Error::AdministrativeRecord);
    }
    // draft-ietf-dtn-echo-service §3.3.1: only an echo service sources a
    // bundle from an echo service endpoint, and only a response, so this
    // request is another echo service's response (see docs/design.md,
    // "Requests from echo service endpoints").
    if is_echo_service_endpoint(&primary.id.source, endpoint) {
        return Err(Error::EchoServiceSource);
    }

    let payload_block = blocks.get(&PAYLOAD_BLOCK_NUMBER).ok_or(Error::NoPayload)?;
    // RFC 9172 §1.4 makes this node the security acceptor of a BCB over the
    // payload, and the service holds no keys (see docs/design.md, "Encrypted
    // payloads").
    if payload_block.bcb.is_some() {
        return Err(Error::EncryptedPayload);
    }
    let payload = payload_block.payload(&data).ok_or(Error::NoPayload)?;

    // The BPA has no bundle lifetime policy to bound the request's lifetime.
    let mut builder = Builder::new(primary.destination, primary.id.source)
        .with_lifetime(primary.lifetime)
        .with_flags(flags(&primary.flags));

    // The response's status reports go to the request's report-to EID, so an
    // observer follows both legs of the exchange (draft §3.3.2).
    if requested_status_reports(&primary.flags) {
        builder = builder.with_report_to(primary.report_to);
    }

    // The payload block carries the request payload block's CRC type, no CRC
    // included: RFC 9171 §4.3.2 leaves a canonical block's CRC optional, and a
    // peer that omits a CRC it cannot verify receives none back. The primary
    // block keeps CRC-32C; §4.3.1 requires its CRC type to be non-zero.
    let (_, response) = builder
        .add_extension_block(Type::Payload)?
        .with_flags(BlockFlags {
            delete_bundle_on_failure: true,
            ..Default::default()
        })
        .with_crc_type(payload_block.crc_type)
        .build(payload.into())
        .build(CreationTimestamp::now())?;
    Ok(response)
}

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
fn flags(request: &Flags) -> Flags {
    let mut response = Flags {
        do_not_fragment: request.do_not_fragment,
        ..Default::default()
    };
    if requested_status_reports(request) {
        response.report_status_time = request.report_status_time;
        response.receipt_report_requested = request.receipt_report_requested;
        response.forward_report_requested = request.forward_report_requested;
        response.delivery_report_requested = request.delivery_report_requested;
        response.delete_report_requested = request.delete_report_requested;
    }
    response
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
            flags(&request),
            Flags {
                do_not_fragment: true,
                ..Default::default()
            }
        );
        assert_eq!(flags(&Flags::default()), Flags::default());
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
            flags(&request),
            Flags {
                delivery_report_requested: true,
                delete_report_requested: true,
                report_status_time: true,
                ..Default::default()
            }
        );
    }
}
