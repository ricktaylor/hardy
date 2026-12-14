// The echo contract through the `Service` trait: which requests get no
// response, and what the response reflects.

use core::time::Duration;
use std::sync::{Arc, Mutex};

use hardy_bpa::{
    Bytes, async_trait,
    services::{Error, Result, Service as _, ServiceSink},
    stream::{Receiver, Segment},
};
use hardy_bpv7::{
    // `Flags` is the bundle's; the block's flags are aliased (C20).
    block::{Flags as BlockFlags, Type},
    bpsec::{
        encryptor::{Context as EncryptContext, Encryptor},
        key::{EncAlgorithm, Key, Operation, Type as KeyType},
        rfc9173::BcbAesGcm,
    },
    builder::Builder,
    bundle::{Flags, Id},
    crc::CrcType,
    creation_timestamp::CreationTimestamp,
    eid::Eid,
    parse::{Parsed, parse},
};
use hardy_echo_service::EchoService;
use rand::{TryRng, rngs::SysRng};
use time::OffsetDateTime;

// A `ServiceSink` that records the bytes of every bundle the service sends.
struct RecordingSink(Arc<Mutex<Vec<Vec<u8>>>>);

#[async_trait]
impl ServiceSink for RecordingSink {
    async fn unregister(&self) {}

    async fn send(&self, stream: &mut dyn Receiver<Segment>) -> Result<Id> {
        let mut buffer = Vec::new();
        loop {
            match stream.recv().await.map_err(|_| Error::StreamCancelled)? {
                Segment::Next(bytes) => buffer.extend_from_slice(&bytes),
                Segment::Final(bytes) => {
                    buffer.extend_from_slice(&bytes);
                    break;
                }
            }
        }
        self.0.lock().unwrap().push(buffer);
        Ok(Id::default())
    }
}

const ENDPOINT: &str = "ipn:2.7";
const LIFETIME: Duration = Duration::from_secs(7200);

fn request(source: Eid, flags: Flags) -> Box<[u8]> {
    Builder::new(source, ENDPOINT.parse().unwrap())
        .with_flags(flags)
        .with_lifetime(LIFETIME)
        .with_payload(b"echo-me".as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap()
        .1
}

// A request from `ipn:1.1` whose primary block carries `primary` and whose
// payload block carries `payload`.
fn request_with_crc_types(primary: CrcType, payload: CrcType) -> Box<[u8]> {
    Builder::new("ipn:1.1".parse().unwrap(), ENDPOINT.parse().unwrap())
        .with_crc_type(primary)
        .with_lifetime(LIFETIME)
        .add_extension_block(Type::Payload)
        .unwrap()
        .with_flags(BlockFlags {
            delete_bundle_on_failure: true,
            ..Default::default()
        })
        .with_crc_type(payload)
        .build(b"echo-me".as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap()
        .1
}

// Returns the bytes of every response a service registered on `ENDPOINT`
// sends for `data`.
async fn deliver(data: &[u8]) -> Vec<Vec<u8>> {
    deliver_to(ENDPOINT, data).await
}

// Returns the bytes of every response a service registered on `endpoint`
// sends for `data`.
async fn deliver_to(endpoint: &str, data: &[u8]) -> Vec<Vec<u8>> {
    let service = EchoService::new();
    let responses = Arc::new(Mutex::new(Vec::new()));
    service
        .on_register(
            &endpoint.parse().unwrap(),
            Box::new(RecordingSink(responses.clone())),
        )
        .await;

    service
        .on_deliver(
            &Id::default(),
            OffsetDateTime::UNIX_EPOCH,
            data.len() as u64,
            &mut Bytes::copy_from_slice(data),
        )
        .await
        .unwrap();

    responses.lock().unwrap().clone()
}

fn only_response(responses: &[Vec<u8>]) -> Parsed {
    let [response] = responses else {
        panic!("expected exactly one response, got {}", responses.len());
    };
    parse(Bytes::copy_from_slice(response)).unwrap()
}

// A bundle from the null endpoint has no return path.
#[tokio::test]
async fn no_response_to_the_null_source() {
    let request = request(
        Eid::Null,
        Flags {
            do_not_fragment: true,
            ..Default::default()
        },
    );
    assert!(deliver(&request).await.is_empty());
}

// Echoing an administrative record would reflect status reports and loop.
#[tokio::test]
async fn no_response_to_an_administrative_record() {
    let request = request(
        "ipn:1.1".parse().unwrap(),
        Flags {
            is_admin_record: true,
            ..Default::default()
        },
    );
    assert!(deliver(&request).await.is_empty());
}

#[tokio::test]
async fn the_response_swaps_the_endpoints_and_reflects_the_payload() {
    let request = request("ipn:1.1".parse().unwrap(), Flags::default());

    let responses = deliver(&request).await;
    let Parsed { data, bundle, .. } = only_response(&responses);
    assert_eq!(bundle.primary.id.source, ENDPOINT.parse().unwrap());
    assert_eq!(bundle.primary.destination, "ipn:1.1".parse().unwrap());
    assert_eq!(bundle.primary.lifetime, LIFETIME);
    assert_eq!(
        bundle.blocks.get(&1).and_then(|block| block.payload(&data)),
        Some(b"echo-me".as_slice())
    );
    assert_eq!(bundle.primary.flags, Flags::default());
}

// A request that asked for status reports gets a response that asks for the
// same reports, sent to the same report-to endpoint.
#[tokio::test]
async fn the_response_mirrors_the_report_flags_and_report_to() {
    let report_to: Eid = "ipn:9.9".parse().unwrap();
    let request = Builder::new("ipn:1.1".parse().unwrap(), ENDPOINT.parse().unwrap())
        .with_flags(Flags {
            delivery_report_requested: true,
            report_status_time: true,
            ..Default::default()
        })
        .with_report_to(report_to.clone())
        .with_lifetime(LIFETIME)
        .with_payload(b"echo-me".as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap()
        .1;

    let responses = deliver(&request).await;
    let Parsed { bundle, .. } = only_response(&responses);
    assert_eq!(
        bundle.primary.flags,
        Flags {
            delivery_report_requested: true,
            report_status_time: true,
            ..Default::default()
        }
    );
    assert_eq!(bundle.primary.report_to, report_to);
}

// RFC 9171 §4.3.2 leaves the CRC of a canonical block optional, so the
// response payload block takes the request payload block's CRC type.
#[tokio::test]
async fn the_response_payload_block_takes_the_request_payload_crc_type() {
    for crc_type in [CrcType::None, CrcType::CRC16_X25, CrcType::CRC32_CASTAGNOLI] {
        let request = request_with_crc_types(CrcType::CRC32_CASTAGNOLI, crc_type);

        let responses = deliver(&request).await;
        let Parsed { data, bundle, .. } = only_response(&responses);
        let payload_block = bundle.blocks.get(&1).unwrap();
        assert_eq!(payload_block.crc_type, crc_type);
        assert_eq!(payload_block.payload(&data), Some(b"echo-me".as_slice()));
    }
}

// RFC 9171 §4.3.1 requires a non-zero CRC type on the primary block, and the
// response's primary block is new content, so it keeps CRC-32C whatever the
// request's blocks carried.
#[tokio::test]
async fn the_response_primary_block_keeps_crc32c() {
    let request = request_with_crc_types(CrcType::CRC16_X25, CrcType::None);

    let responses = deliver(&request).await;
    let Parsed { bundle, .. } = only_response(&responses);
    assert_eq!(bundle.primary.crc_type, CrcType::CRC32_CASTAGNOLI);
}

// RFC 9172 §1.4 makes the destination the security acceptor of a BCB over the
// payload; the service holds no keys, so it reflects nothing rather than the
// ciphertext.
#[tokio::test]
async fn no_response_to_an_encrypted_payload() {
    let source: Eid = "ipn:1.1".parse().unwrap();
    let (bundle, data) = Builder::new(source.clone(), ENDPOINT.parse().unwrap())
        .with_lifetime(LIFETIME)
        .with_payload(b"echo-me".as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap();

    // Immaterial key value: generated per the no-literal-keys rule.
    let mut key_bytes = vec![0u8; 32];
    SysRng.try_fill_bytes(&mut key_bytes).unwrap();
    let key = Key {
        key_type: KeyType::octet_sequence(key_bytes),
        key_algorithm: None,
        enc_algorithm: Some(EncAlgorithm::A256GCM),
        operations: Some([Operation::Encrypt].into_iter().collect()),
        id: None,
        key_use: None,
    };
    let mut encryptor = Encryptor::new(&bundle, &data);
    encryptor
        .encrypt_block(1, EncryptContext::AES_GCM(BcbAesGcm::direct(&key)), source)
        .unwrap();
    let request = encryptor.rebuild().unwrap();

    assert!(deliver(&request).await.is_empty());
}

// draft-ietf-dtn-echo-service §3.3.1: a request from the well-known echo
// service number is another echo service's response.
#[tokio::test]
async fn no_response_to_a_request_from_the_well_known_echo_service_number() {
    let request = request("ipn:1.128".parse().unwrap(), Flags::default());
    assert!(deliver(&request).await.is_empty());
}

// draft-ietf-dtn-echo-service §3.3.1: so is a request from the service number
// this node registers its echo service on.
#[tokio::test]
async fn no_response_to_a_request_from_the_registered_echo_service_number() {
    let request = request("ipn:1.7".parse().unwrap(), Flags::default());
    assert!(deliver(&request).await.is_empty());
}

// The registered service is compared by its service, so a dtn-scheme echo
// endpoint recognises its own service name on another node.
#[tokio::test]
async fn no_response_to_a_request_from_the_registered_echo_service_name() {
    let endpoint = "dtn://node/echo";
    let request = Builder::new(
        "dtn://other/echo".parse().unwrap(),
        endpoint.parse().unwrap(),
    )
    .with_lifetime(LIFETIME)
    .with_payload(b"echo-me".as_slice().into())
    .build(CreationTimestamp::now())
    .unwrap()
    .1;
    assert!(deliver_to(endpoint, &request).await.is_empty());
}

// draft-ietf-dtn-echo-service §3.3.2: the response is assigned its own
// creation timestamp, never the request's.
#[tokio::test]
async fn the_response_has_its_own_creation_timestamp() {
    let request = request("ipn:1.1".parse().unwrap(), Flags::default());
    let Parsed { bundle, .. } = parse(Bytes::copy_from_slice(&request)).unwrap();
    let request_timestamp = bundle.primary.id.timestamp;

    let responses = deliver(&request).await;
    let Parsed { bundle, .. } = only_response(&responses);
    assert_ne!(bundle.primary.id.timestamp, request_timestamp);
}
