//! Integration tests for `hardy_bpv7::crc::Digest`, the CRC both the parser
//! and the builder run: catalogue check values, agreement with the
//! bit-at-a-time reference at every length and alignment, piecewise input,
//! the zeroed CRC field, and the CRC fields of built bundles.

use bytes::Bytes;
use crc::{CRC_16_IBM_SDLC, CRC_32_ISCSI, Crc, NoTable};
use hardy_bpv7::{
    builder::Builder,
    crc::{CrcType, Digest},
    creation_timestamp::CreationTimestamp,
    parse,
};

// The bit-at-a-time references: the crc crate's catalogue definitions of
// CRC-16/X-25 (`CRC_16_IBM_SDLC`) and CRC-32C (`CRC_32_ISCSI`), computed
// with no lookup table.
const X25_REFERENCE: Crc<u16, NoTable> = Crc::<u16, NoTable>::new(&CRC_16_IBM_SDLC);
const CRC32C_REFERENCE: Crc<u32, NoTable> = Crc::<u32, NoTable>::new(&CRC_32_ISCSI);

const CRC_TYPES: [CrcType; 2] = [CrcType::CRC16_X25, CrcType::CRC32_CASTAGNOLI];

// Deterministic test data (xorshift32, not cryptographic).
fn test_bytes(len: usize) -> Vec<u8> {
    let mut state = 0x9E37_79B9_u32;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state as u8
        })
        .collect()
}

// The reference CRC of `data`, as the big-endian bytes `Digest` emits.
fn reference(crc_type: CrcType, data: &[u8]) -> Vec<u8> {
    match crc_type {
        CrcType::CRC16_X25 => X25_REFERENCE.checksum(data).to_be_bytes().to_vec(),
        CrcType::CRC32_CASTAGNOLI => CRC32C_REFERENCE.checksum(data).to_be_bytes().to_vec(),
        other => panic!("no reference for {other:?}"),
    }
}

fn digest_of(crc_type: CrcType, pieces: &[&[u8]]) -> Vec<u8> {
    let mut digest = Digest::new(crc_type).unwrap();
    for piece in pieces {
        digest.push(piece);
    }
    digest.finalize()
}

// The catalogue check values, the CRC of the ASCII digits "123456789".
#[test]
fn check_values() {
    assert_eq!(
        digest_of(CrcType::CRC16_X25, &[b"123456789"]),
        0x906E_u16.to_be_bytes()
    );
    assert_eq!(
        digest_of(CrcType::CRC32_CASTAGNOLI, &[b"123456789"]),
        0xE306_9283_u32.to_be_bytes()
    );
}

#[test]
fn verify_accepts_the_computed_value() {
    for crc_type in CRC_TYPES {
        let mut digest = Digest::new(crc_type).unwrap();
        digest.push(b"123456789");
        assert!(
            digest.verify(&reference(crc_type, b"123456789")),
            "{crc_type:?}"
        );
    }
}

#[test]
fn verify_refuses_a_different_value() {
    for crc_type in CRC_TYPES {
        let mut value = reference(crc_type, b"123456789");
        value[0] ^= 0x01;
        let mut digest = Digest::new(crc_type).unwrap();
        digest.push(b"123456789");
        assert!(!digest.verify(&value), "{crc_type:?}");
    }
}

#[test]
fn verify_refuses_a_value_of_the_wrong_width() {
    for crc_type in CRC_TYPES {
        let value = reference(crc_type, b"123456789");
        let mut digest = Digest::new(crc_type).unwrap();
        digest.push(b"123456789");
        assert!(!digest.verify(&value[1..]), "{crc_type:?}");
    }
}

// Every length up to 1 KiB at every alignment within 16 bytes, then lengths
// either side of the boundaries where table and hardware implementations
// change strategy (8-byte words, 16-byte strides, the 3 x 256 and 3 x 8192
// interleaved blocks), and a 1 MiB input.
#[test]
fn digest_matches_reference_at_every_length_and_alignment() {
    let data = test_bytes((1 << 20) + 64);
    for crc_type in CRC_TYPES {
        for offset in 0..16 {
            for len in 0..=1024 {
                let input = &data[offset..offset + len];
                assert_eq!(
                    digest_of(crc_type, &[input]),
                    reference(crc_type, input),
                    "{crc_type:?}, offset {offset}, length {len}"
                );
            }
        }
        for base in [768, 1536, 2048, 4096, 8192, 24576, 49152, 65536, 1 << 20] {
            for len in [base - 1, base, base + 1, base + 7, base + 15] {
                for offset in [0, 1, 7, 8, 13] {
                    let input = &data[offset..offset + len];
                    assert_eq!(
                        digest_of(crc_type, &[input]),
                        reference(crc_type, input),
                        "{crc_type:?}, offset {offset}, length {len}"
                    );
                }
            }
        }
    }
}

// Input pushed in pieces, as a streamed payload arrives, digests as it does
// in one piece: split at every point of a 300-byte input, and in runs of
// every size from 1 to 40 bytes over a 100 KiB input.
#[test]
fn piecewise_push_matches_one_shot() {
    let short = test_bytes(300);
    let long = test_bytes(100 << 10);
    for crc_type in CRC_TYPES {
        let expected = reference(crc_type, &short);
        for split in 0..=short.len() {
            let (head, tail) = short.split_at(split);
            assert_eq!(
                digest_of(crc_type, &[head, tail]),
                expected,
                "{crc_type:?}, split at {split}"
            );
        }

        let expected = reference(crc_type, &long);
        for run in 1..=40 {
            let pieces: Vec<&[u8]> = long.chunks(run).collect();
            assert_eq!(
                digest_of(crc_type, &pieces),
                expected,
                "{crc_type:?}, runs of {run}"
            );
        }
    }
}

// `push_zeros` stands in for the CRC field, its width in zero bytes, at the
// start, the middle or the end of the input, and returns that width.
#[test]
fn push_zeros_pushes_a_zeroed_crc_field() {
    let data = test_bytes(200);
    for crc_type in CRC_TYPES {
        let width = reference(crc_type, &[]).len();
        for at in [0, 1, 100, data.len()] {
            let (head, tail) = data.split_at(at);
            let mut digest = Digest::new(crc_type).unwrap();
            digest.push(head);
            assert_eq!(digest.push_zeros(), width, "{crc_type:?}");
            digest.push(tail);

            let mut input = head.to_vec();
            input.resize(at + width, 0);
            input.extend_from_slice(tail);
            assert_eq!(
                digest.finalize(),
                reference(crc_type, &input),
                "{crc_type:?}, CRC field at {at}"
            );
        }
    }
}

// The CRC field of every block of a built bundle, CBOR head 0x42 or 0x44
// then the value, is the reference CRC of the block with that value zeroed
// (RFC 9171 §4.2.2), across payload sizes that put the payload CRC on
// either side of the table and hardware strategy boundaries.
#[test]
fn built_bundle_crcs_match_reference() {
    for crc_type in CRC_TYPES {
        let (head, width) = match crc_type {
            CrcType::CRC16_X25 => (0x42, 2),
            CrcType::CRC32_CASTAGNOLI => (0x44, 4),
            other => panic!("no CRC field for {other:?}"),
        };
        for payload_len in [0, 1, 15, 16, 17, 767, 768, 24_575, 24_576, 100_003] {
            let payload = test_bytes(payload_len);
            let (_, wire) = Builder::new("ipn:1.0".parse().unwrap(), "ipn:2.0".parse().unwrap())
                .with_crc_type(crc_type)
                .with_payload(payload.into())
                .build(CreationTimestamp::now())
                .unwrap();

            let parsed = parse::parse(Bytes::copy_from_slice(&wire)).unwrap();
            for (number, block) in &parsed.bundle.blocks {
                assert_eq!(block.crc_type, crc_type, "block {number}");
                let start = usize::try_from(block.extent.start).unwrap();
                let end = usize::try_from(block.extent.end).unwrap();
                let mut bytes = wire[start..end].to_vec();
                let value_at = bytes.len() - width;
                assert_eq!(bytes[value_at - 1], head, "block {number} CRC head");

                let value = bytes[value_at..].to_vec();
                bytes[value_at..].fill(0);
                assert_eq!(
                    value,
                    reference(crc_type, &bytes),
                    "{crc_type:?}, payload {payload_len} bytes, block {number}"
                );
            }
        }
    }
}
