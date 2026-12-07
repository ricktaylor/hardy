#![cfg(all(feature = "rfc9173", feature = "serde"))]

use hardy_bpv7::{
    Bundle, block,
    bpsec::{self, edit::BPSecEditor, key, rfc9173::ScopeFlags, signer},
    builder::Builder,
    checks, crc,
    creation_timestamp::CreationTimestamp,
    editor::Editor,
    parse,
};
use std::collections::HashMap;

mod common;
use self::common::rand_k;
fn reparse(
    bytes: &[u8],
) -> (
    ::bytes::Bytes,
    Bundle,
    HashMap<u64, bpsec::bib::OperationSet>,
) {
    let parse::Parsed {
        data, bundle, bibs, ..
    } = parse::parse(::bytes::Bytes::copy_from_slice(bytes)).expect("Failed to parse");
    (data, bundle, bibs)
}

// RFC 9173 §3.8.1: the target's CRC is removed before the IPPT, with no
// primary exemption.
#[test]
fn sign_primary_removes_crc_and_verifies() {
    let (_bundle, bundle_bytes) =
        Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
            .with_payload(b"sign-primary test".as_slice().into())
            .build(CreationTimestamp::now())
            .unwrap();
    let (_, raw, _) = reparse(&bundle_bytes);
    assert_ne!(
        raw.blocks[&0].crc_type,
        crc::CrcType::None,
        "primary starts with a CRC"
    );

    let key: key::Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "HS256",
        "key_ops": ["sign", "verify"],
        "k": rand_k(18)
    }))
    .unwrap();
    let keys = key::KeySet::new(vec![key.clone()]);

    let signed_bytes = signer::Signer::new(&raw, &bundle_bytes)
        .sign_block(
            0,
            signer::Context::HMAC_SHA2(ScopeFlags::default()),
            "ipn:2.1".parse().unwrap(),
            &key,
        )
        .map_err(|(_, e)| e)
        .expect("Failed to sign")
        .rebuild()
        .expect("Failed to rebuild");

    let (data, signed, bibs) = reparse(&signed_bytes);
    let deferred = checks::verify_all_bibs(
        &data,
        &keys,
        &signed.blocks,
        &bibs,
        &HashMap::new(),
        &HashMap::new(),
    )
    .expect("signed primary bundle must verify");
    assert!(deferred.is_empty(), "a complete buffer defers nothing");

    assert_eq!(
        signed.blocks[&0].crc_type,
        crc::CrcType::None,
        "signing the primary must remove its CRC (RFC 9173 §3.8.1)"
    );
    assert!(matches!(signed.blocks[&0].bib, block::BibCoverage::Some(_)));
}

#[test]
fn remove_integrity_clears_target_coverage() {
    let (_bundle, bundle_bytes) =
        Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
            .with_payload(b"remove-integrity coverage test".as_slice().into())
            .build(CreationTimestamp::now())
            .unwrap();
    let (_, raw, _) = reparse(&bundle_bytes);

    let key: key::Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "HS256",
        "key_ops": ["sign", "verify"],
        "k": rand_k(18)
    }))
    .unwrap();
    let keys = key::KeySet::new(vec![key.clone()]);

    let signed_bytes = signer::Signer::new(&raw, &bundle_bytes)
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(ScopeFlags::default()),
            "ipn:2.1".parse().unwrap(),
            &key,
        )
        .map_err(|(_, e)| e)
        .expect("Failed to sign")
        .rebuild()
        .expect("Failed to rebuild");

    let (data, signed, bibs) = reparse(&signed_bytes);
    let deferred = checks::verify_all_bibs(
        &data,
        &keys,
        &signed.blocks,
        &bibs,
        &HashMap::new(),
        &HashMap::new(),
    )
    .expect("Failed to verify signed bundle");
    assert!(deferred.is_empty(), "a complete buffer defers nothing");
    assert!(
        matches!(signed.blocks[&1].bib, block::BibCoverage::Some(_)),
        "payload block should report BIB coverage after signing"
    );
    // RFC 9173 §3.8.1 removes only the target's CRC; the primary is not the
    // target here.
    assert_ne!(
        signed.blocks[&0].crc_type,
        crc::CrcType::None,
        "primary is IPPT scope context, not a target, so its CRC is retained"
    );

    // `remove_integrity` takes the target block number, not the BIB's.
    let (rebuilt, _chunks) = Editor::new(&signed, &data)
        .remove_integrity(1)
        .map_err(|(_, e)| e)
        .expect("Failed to remove integrity")
        .rebuild_bundle()
        .expect("Failed to rebuild bundle");

    assert_eq!(
        rebuilt.blocks[&1].bib,
        block::BibCoverage::None,
        "coverage must be cleared after remove_integrity"
    );
    assert!(
        !rebuilt
            .blocks
            .values()
            .any(|b| b.block_type == block::Type::BlockIntegrity),
        "no BIB block should remain after remove_integrity"
    );
}
