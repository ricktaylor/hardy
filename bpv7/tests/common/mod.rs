// Different test binaries use different subsets, so unused helpers are
// expected.
#![allow(dead_code)]

use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
use hardy_bpv7::eid::Eid;
use hardy_cbor::{
    decode::skip_value,
    encode::{Bytes, Encoder, emit_array},
};
use rand::{TryRng, rngs::SysRng};

// A flat array whose deepest members are EID and timestamp arrays.
const PRIMARY_BLOCK_SKIP_DEPTH: usize = 16;

pub fn make_block(block_type: u64, block_number: u64, flags: u64, payload: &[u8]) -> Vec<u8> {
    emit_array(Some(5), |a| {
        a.emit(&block_type);
        a.emit(&block_number);
        a.emit(&flags);
        a.emit(&0u64); // CRC type: none
        a.emit(&Bytes(payload));
    })
}

pub fn end_of_primary(data: &[u8]) -> usize {
    assert_eq!(
        data[0], 0x9F,
        "bundle should start with an indefinite array"
    );
    let (_, primary_len) =
        skip_value(&data[1..], PRIMARY_BLOCK_SKIP_DEPTH).expect("should skip the primary block");
    1 + primary_len
}

pub fn insert_after_primary(data: &[u8], blocks: &[&[u8]]) -> Vec<u8> {
    let insert_pos = end_of_primary(data);

    let mut modified = data[..insert_pos].to_vec();
    for block in blocks {
        modified.extend_from_slice(block);
    }
    modified.extend_from_slice(&data[insert_pos..]);
    modified
}

// An ASB is a CBOR sequence, not an array.
pub fn make_unknown_context_asb(target: u64) -> Vec<u8> {
    let mut encoder = Encoder::new();
    encoder.emit_array(Some(1), |a| {
        a.emit(&target);
    });
    encoder.emit(&99u64); // unrecognised context id
    encoder.emit(&0u64); // flags: no context parameters
    encoder.emit(&"ipn:1.0".parse::<Eid>().unwrap()); // security source
    encoder.emit_array(Some(1), |a| {
        a.emit_array(Some(0), |_| {}); // empty result set for the target
    });
    encoder.build()
}

// For tests where the key's value is immaterial.
pub fn rand_k(len: usize) -> String {
    let mut buf = vec![0u8; len];
    SysRng.try_fill_bytes(&mut buf).unwrap();
    BASE64_URL_SAFE_NO_PAD.encode(buf)
}
