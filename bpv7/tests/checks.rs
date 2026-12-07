use bytes::Bytes;
use hardy_bpv7::parse::Parsed;
use hardy_bpv7::{
    Bundle, Error, block, bpsec, builder, checks, creation_timestamp, editor, eid, parse, rewrite,
};
use std::collections::{HashMap, HashSet};

mod common;
use self::common::{insert_after_primary, make_block, make_unknown_context_asb, rand_k};

#[allow(clippy::type_complexity)]
fn raw_parse_tuple(
    data: Bytes,
) -> Result<
    (
        Bytes,
        Bundle,
        HashMap<u64, bpsec::bcb::OperationSet>,
        HashMap<u64, bpsec::bib::OperationSet>,
    ),
    Error,
> {
    let Parsed {
        data,
        bundle,
        bcbs,
        bibs,
    } = parse::parse(data)?;
    // Every parsed vector doubles as an `encoded_len` check (RFC 9171 §4.1).
    assert_eq!(
        bundle.encoded_len(),
        data.len() as u64,
        "encoded_len must match the wire length"
    );
    Ok((data, bundle, bcbs, bibs))
}

fn empty_keys() -> bpsec::key::KeySet {
    bpsec::key::KeySet::new(vec![])
}

// Composes the helpers as `bpa::bundle::parse` does.
#[allow(clippy::result_large_err)]
fn parse_full_for_test(
    data: &[u8],
    keys: &bpsec::key::KeySet,
) -> Result<(Bundle, Option<Vec<editor::Chunk>>), Error> {
    let bytes = Bytes::copy_from_slice(data);
    let (data, mut raw, bcb_ops, mut bib_ops) = raw_parse_tuple(bytes)?;

    let classification = checks::classify_unsupported(&raw.blocks, &bcb_ops, &bib_ops, &[])?;
    let mut to_remove: HashSet<u64> = HashSet::new();
    to_remove.extend(classification.unrecognised_deletable);
    for n in &classification.bib_deletable {
        to_remove.insert(*n);
        bib_ops.remove(n);
    }

    let mut decrypted = HashMap::new();
    let to_update: HashMap<u64, Vec<u8>> = HashMap::new();
    let facts = checks::verify(
        &data,
        keys,
        &mut raw.blocks,
        &bcb_ops,
        &mut bib_ops,
        &mut decrypted,
        &to_update,
    )?;
    // RFC 9172 §5.1.1: a corrupt payload discards the bundle, a corrupt
    // extension block loses only itself; the cascade drops an emptied BCB.
    for &target in &facts.failed {
        if target == 1 {
            return Err(bpsec::Error::DecryptionFailed.into());
        }
        to_remove.insert(target);
    }

    let chunks = if to_update.is_empty() && to_remove.is_empty() {
        None
    } else {
        rewrite::apply_rewrites(&data, &raw, keys, to_update, to_remove)?.map(
            |(new_raw, chunks)| {
                raw = new_raw;
                chunks
            },
        )
    };

    Ok((raw, chunks))
}

fn build_minimal_bundle() -> Box<[u8]> {
    builder::Builder::new("ipn:1.0".parse().unwrap(), "ipn:2.0".parse().unwrap())
        .with_payload("Hello".as_bytes().into())
        .build(creation_timestamp::CreationTimestamp::now())
        .unwrap()
        .1
}

// Requirement: LLR 1.1.25
#[test]
fn build_parse_roundtrip() {
    let src: eid::Eid = "ipn:1.0".parse().unwrap();
    let dst: eid::Eid = "ipn:2.0".parse().unwrap();
    let (original, data) = builder::Builder::new(src.clone(), dst.clone())
        .with_payload("Roundtrip".as_bytes().into())
        .build(creation_timestamp::CreationTimestamp::now())
        .unwrap();

    let (_data, raw_bundle, bcb_ops, bib_ops) =
        raw_parse_tuple(Bytes::copy_from_slice(&data)).unwrap();
    assert_eq!(raw_bundle.primary.id.source, original.primary.id.source);
    assert_eq!(raw_bundle.primary.destination, original.primary.destination);
    assert_eq!(raw_bundle.primary.report_to, original.primary.report_to);
    assert_eq!(raw_bundle.primary.lifetime, original.primary.lifetime);
    assert!(bcb_ops.is_empty(), "Builder output has no BCBs");
    assert!(bib_ops.is_empty(), "Builder output has no BIBs");
    let classification =
        checks::classify_unsupported(&raw_bundle.blocks, &bcb_ops, &bib_ops, &[]).unwrap();
    assert!(
        classification.unrecognised_deletable.is_empty(),
        "Builder has no unrecognised blocks"
    );
    assert!(
        classification.bib_deletable.is_empty(),
        "Builder has no unsupported BIBs"
    );
    assert!(
        !classification.report_unsupported_block && !classification.report_unsupported_security,
        "Builder has no unsupported blocks"
    );
}

// Requirement: LLR 1.1.30
#[test]
fn unknown_block_discard() {
    let data = build_minimal_bundle();

    // Block 999 flagged delete_block_on_failure (0x10).
    let unknown_block = make_block(999, 2, 0x10, &[0xDE, 0xAD, 0xBE, 0xEF]);
    let modified = insert_after_primary(&data, &[&unknown_block]);

    let (modified, raw_bundle, bcb_ops, bib_ops) =
        raw_parse_tuple(Bytes::copy_from_slice(&modified))
            .expect("parse accepts the unknown block");
    assert!(
        raw_bundle.blocks.contains_key(&2),
        "parse should preserve unknown block 2"
    );
    let classification = checks::classify_unsupported(&raw_bundle.blocks, &bcb_ops, &bib_ops, &[])
        .expect("unknown block has no delete_bundle_on_failure flag");
    assert!(
        classification.unrecognised_deletable.contains(&2),
        "block 2 is marked deletable (delete_block_on_failure flag set) — \
         Preserve-mode callers ignore this list"
    );

    let (bundle, _chunks) = parse_full_for_test(&modified, &empty_keys())
        .unwrap_or_else(|error| panic!("Bundle with unknown block should parse: {error}"));
    assert!(
        !bundle.blocks.contains_key(&2),
        "Full mode should have removed unknown block 2"
    );
    assert!(
        bundle.blocks.contains_key(&1),
        "Payload block should still be present"
    );
}

// A payload-targeting BCB needs must-replicate (0x01) in `flags`.
fn splice_unrecognised_bcb(data: &[u8], flags: u64) -> Vec<u8> {
    // The ASB: targets [1], context 99, no parameters, source EID, one result
    // list.
    let result_val = [0x41u8, 0xAA]; // result value: bytes(0xAA)
    let mut asb = hardy_cbor::encode::emit(&[1u64]).0;
    asb.extend(hardy_cbor::encode::emit(&99u64).0);
    asb.extend(hardy_cbor::encode::emit(&0u64).0);
    asb.extend(hardy_cbor::encode::emit(&"ipn:3.0".parse::<eid::Eid>().unwrap()).0);
    asb.extend(hardy_cbor::encode::emit_array(Some(1), |results| {
        results.emit_array(Some(1), |target_results| {
            target_results.emit(&(1u64, hardy_cbor::encode::Raw(&result_val)));
        });
    }));

    let bcb_block = hardy_cbor::encode::emit_array(Some(5), |a| {
        a.emit(&12u64); // block type: BCB
        a.emit(&2u64); // block number
        a.emit(&flags);
        a.emit(&0u64); // CRC type: none
        a.emit(&hardy_cbor::encode::Bytes(&asb));
    });
    insert_after_primary(data, &[&bcb_block])
}

// RFC 9172 §7.1: the report reason differs for a security block.
#[test]
fn classify_distinguishes_security_kind() {
    // 0x03: must_replicate + report_on_failure.
    let modified = splice_unrecognised_bcb(&build_minimal_bundle(), 0x03);
    let (_, raw_bundle, bcb_ops, bib_ops) = raw_parse_tuple(Bytes::copy_from_slice(&modified))
        .expect("parse accepts an unrecognised-context BCB");
    let classification =
        checks::classify_unsupported(&raw_bundle.blocks, &bcb_ops, &bib_ops, &[]).unwrap();
    assert!(classification.report_unsupported_security);
    assert!(!classification.report_unsupported_block);

    // 0x02: report_on_failure.
    let unknown_block = make_block(999, 2, 0x02, &[0xDE, 0xAD]);
    let modified = insert_after_primary(&build_minimal_bundle(), &[&unknown_block]);
    let (_, raw_bundle, bcb_ops, bib_ops) =
        raw_parse_tuple(Bytes::copy_from_slice(&modified)).unwrap();
    let classification =
        checks::classify_unsupported(&raw_bundle.blocks, &bcb_ops, &bib_ops, &[]).unwrap();
    assert!(classification.report_unsupported_block);
    assert!(!classification.report_unsupported_security);
}

// RFC 9172 §7.1: the security block's own error, so the caller can report
// `UnknownSecurityOperation`.
#[test]
fn unsupported_security_delete_bundle_errors() {
    // 0x05: must_replicate + delete_bundle_on_failure.
    let modified = splice_unrecognised_bcb(&build_minimal_bundle(), 0x05);
    let (_, raw_bundle, bcb_ops, bib_ops) =
        raw_parse_tuple(Bytes::copy_from_slice(&modified)).unwrap();
    assert!(matches!(
        checks::classify_unsupported(&raw_bundle.blocks, &bcb_ops, &bib_ops, &[]),
        Err(Error::InvalidBPSec(bpsec::Error::UnrecognisedContext(99)))
    ));
}

// RFC 9172 §7.1, for a BCB (A2) and a plaintext BIB (A3) alike.
#[test]
fn classify_reports_the_security_facts_with_the_delete_verdict() {
    // 0x07: must_replicate + report + delete bundle.
    let bcb = splice_unrecognised_bcb(&build_minimal_bundle(), 0x07);
    // 0x06: report + delete bundle.
    let bib = insert_after_primary(
        &build_minimal_bundle(),
        &[&make_block(11, 2, 0x06, &make_unknown_context_asb(1))],
    );
    for (kind, modified) in [("BCB", bcb), ("BIB", bib)] {
        let (_, raw_bundle, bcb_ops, bib_ops) =
            raw_parse_tuple(Bytes::copy_from_slice(&modified)).unwrap();
        let (classification, verdict) =
            checks::classify_unsupported_and_verdict(&raw_bundle.blocks, &bcb_ops, &bib_ops, &[]);
        assert!(
            classification.report_unsupported_security,
            "{kind}: the report fact survives the deletion verdict"
        );
        assert!(
            matches!(
                verdict,
                Some(Error::InvalidBPSec(bpsec::Error::UnrecognisedContext(99)))
            ),
            "{kind}: got {verdict:?}"
        );
    }
}

// RFC 9171 §5.6 Step 4 reports, then deletes.
#[test]
fn classify_reports_the_facts_with_the_delete_verdict() {
    // 0x06: report + delete bundle; 0x10: delete block. The BIB's arm (A3)
    // runs after the verdict's (A1).
    let unknown_block = make_block(999, 2, 0x06, &[0xDE, 0xAD]);
    let deletable_bib = make_block(11, 3, 0x10, &make_unknown_context_asb(1));
    let deletable_block = make_block(998, 4, 0x10, &[0xBE, 0xEF]);
    let modified = insert_after_primary(
        &build_minimal_bundle(),
        &[&unknown_block, &deletable_bib, &deletable_block],
    );
    let (_, raw_bundle, bcb_ops, bib_ops) =
        raw_parse_tuple(Bytes::copy_from_slice(&modified)).unwrap();

    let (classification, verdict) =
        checks::classify_unsupported_and_verdict(&raw_bundle.blocks, &bcb_ops, &bib_ops, &[]);
    assert!(classification.report_unsupported_block);
    assert_eq!(classification.bib_deletable.as_slice(), &[3]);
    assert_eq!(classification.unrecognised_deletable.as_slice(), &[4]);
    assert!(matches!(verdict, Some(Error::Unsupported(2))));
    assert!(matches!(
        checks::classify_unsupported(&raw_bundle.blocks, &bcb_ops, &bib_ops, &[]),
        Err(Error::Unsupported(2))
    ));
}

#[cfg(all(feature = "rfc9173", feature = "serde"))]
mod cascade_reencryption_tests {
    use super::*;

    // Fresh per call, so a test binds the key once for every path.
    fn sign_key() -> bpsec::key::Key {
        serde_json::from_value(serde_json::json!({
            "kid": "ipn:2.1",
            "kty": "oct",
            "alg": "HS256",
            "key_ops": ["sign", "verify"],
            "k": rand_k(18)
        }))
        .unwrap()
    }

    // Binds `k` so distinctness from the wrong key can be asserted.
    fn enc_key_with_k(k: &str) -> bpsec::key::Key {
        serde_json::from_value(serde_json::json!({
            "kid": "ipn:2.1",
            "kty": "oct",
            "alg": "A128KW",
            "enc": "A128GCM",
            "key_ops": ["encrypt", "decrypt", "wrapKey", "unwrapKey"],
            "k": k
        }))
        .unwrap()
    }

    fn enc_key() -> bpsec::key::Key {
        enc_key_with_k(&rand_k(16))
    }

    // The unknown block (999, #2, delete_block_on_failure) is what the
    // cascade drops.
    fn build_with_unknown_block() -> Vec<u8> {
        let (_, base) =
            builder::Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
                .with_payload(b"payload data".as_slice().into())
                .build(creation_timestamp::CreationTimestamp::now())
                .unwrap();
        let unknown = make_block(999, 2, 0x10, &[0xDE, 0xAD]);
        insert_after_primary(&base, &[&unknown])
    }

    // The scope leaves the security header out, as targets sharing a BIB
    // require.
    fn sign(bundle_bytes: &[u8], targets: &[u64], key: &bpsec::key::Key) -> Box<[u8]> {
        let (bundle_bytes, raw, _, _) =
            raw_parse_tuple(Bytes::copy_from_slice(bundle_bytes)).expect("parse");
        let mut signer = bpsec::signer::Signer::new(&raw, &bundle_bytes);
        for &t in targets {
            signer = signer
                .sign_block(
                    t,
                    bpsec::signer::Context::HMAC_SHA2(bpsec::rfc9173::ScopeFlags {
                        include_security_header: false,
                        ..bpsec::rfc9173::ScopeFlags::default()
                    }),
                    "ipn:2.1".parse().unwrap(),
                    key,
                )
                .map_err(|(_, e)| e)
                .unwrap();
        }
        signer.rebuild().unwrap()
    }

    // The encryptor also encrypts the BIB and its other targets, one BCB
    // each.
    fn encrypt(bundle_bytes: &[u8], target: u64, enc_k: &bpsec::key::Key) -> Box<[u8]> {
        let (bundle_bytes, raw, _, _) =
            raw_parse_tuple(Bytes::copy_from_slice(bundle_bytes)).expect("parse");
        let flags = bpsec::rfc9173::ScopeFlags {
            include_security_header: false,
            ..bpsec::rfc9173::ScopeFlags::default()
        };
        let encryptor = bpsec::encryptor::Encryptor::new(&raw, &bundle_bytes)
            .encrypt_block(
                target,
                bpsec::encryptor::Context::AES_GCM(flags),
                "ipn:2.1".parse().unwrap(),
                enc_k,
            )
            .map_err(|(_, e)| e)
            .unwrap();
        encryptor.rebuild().unwrap()
    }

    // A structural parse suffices: the BCB operation set is plaintext.
    fn iv_protecting(bundle_bytes: &[u8], target: u64) -> Box<[u8]> {
        let (bundle_bytes, raw, _, _) =
            raw_parse_tuple(Bytes::copy_from_slice(bundle_bytes)).expect("parse");
        let bcb_num = raw
            .blocks
            .get(&target)
            .and_then(|b| b.bcb)
            .expect("target is BCB-encrypted");
        let bcb_block = raw.blocks.get(&bcb_num).expect("BCB block present");
        let bcb_payload = bcb_block
            .payload(&bundle_bytes)
            .expect("BCB body in bundle");
        let opset: bpsec::bcb::OperationSet =
            hardy_cbor::decode::parse(bcb_payload).expect("decode BCB");
        match opset.operations().get(&target).expect("BCB op for target") {
            bpsec::bcb::Operation::AES_GCM(op) => op.parameters.iv.as_slice().into(),
            bpsec::bcb::Operation::Unrecognised(..) => panic!("expected AES-GCM"),
        }
    }

    fn find_bib(bundle: &Bundle) -> Option<u64> {
        bundle
            .blocks
            .iter()
            .find_map(|(&n, b)| matches!(b.block_type, block::Type::BlockIntegrity).then_some(n))
    }

    fn count_type(bundle: &Bundle, ty: block::Type) -> usize {
        bundle
            .blocks
            .values()
            .filter(|b| b.block_type == ty)
            .count()
    }

    #[test]
    fn cascade_reencrypts_surviving_bib() {
        let sign_k = sign_key();
        let enc_k = enc_key();
        let keys = bpsec::key::KeySet::new(vec![sign_k.clone(), enc_k.clone()]);

        let with_unknown = build_with_unknown_block();
        let signed = sign(&with_unknown, &[1, 2], &sign_k);
        let encrypted = encrypt(&signed, 1, &enc_k);

        let (parsed_bundle, _) = parse_full_for_test(&encrypted, &keys)
            .unwrap_or_else(|error| panic!("Pre-cascade inspect failed: {error}"));
        let bib_num = find_bib(&parsed_bundle).expect("BIB present");
        assert!(
            parsed_bundle.blocks[&bib_num].bcb.is_some(),
            "BIB must be BCB-encrypted (the case the helper handles)"
        );
        assert!(matches!(
            parsed_bundle.blocks[&1].bib,
            block::BibCoverage::Some(_)
        ));

        let old_iv = iv_protecting(&encrypted, bib_num);
        assert_eq!(old_iv.len(), 12, "AES-GCM IV is 12 bytes");

        let (new_bundle, new_data_chunks) = match parse_full_for_test(&encrypted, &keys) {
            Ok((bundle, Some(chunks))) => (bundle, chunks),
            Ok((_, None)) => {
                panic!("expected Rewritten — unknown block must trigger cascade")
            }
            Err(error) => panic!("Parse failed: {error}"),
        };
        let new_data = editor::Chunk::flatten(new_data_chunks, &encrypted);

        assert!(!new_bundle.blocks.contains_key(&2), "unknown block dropped");
        assert_eq!(
            count_type(&new_bundle, block::Type::BlockSecurity),
            2,
            "BCB over unknown block must be orphaned and dropped"
        );
        let new_bib_num = find_bib(&new_bundle).expect("BIB survives (still covers payload)");
        assert!(
            new_bundle.blocks[&new_bib_num].bcb.is_some(),
            "Re-encrypted BIB still BCB-protected"
        );

        // The wire bytes must be ciphertext, not the plaintext staged in the
        // editor.
        let new_bib_block = &new_bundle.blocks[&new_bib_num];
        let new_bib_wire = new_bib_block
            .payload(&new_data)
            .expect("BIB body in rewritten bundle");
        assert!(
            hardy_cbor::decode::parse::<bpsec::bib::OperationSet>(new_bib_wire).is_err(),
            "Re-encrypted BIB on the wire must NOT be a plaintext OperationSet — \
             staged plaintext leaked through to wire output"
        );

        // AES-GCM key and IV reuse is catastrophic.
        let new_iv = iv_protecting(&new_data, new_bib_num);
        assert_eq!(new_iv.len(), 12);
        assert_ne!(
            *new_iv, *old_iv,
            "Re-encrypted BCB must use a fresh IV (AES-GCM safety)"
        );

        // `parse_full_for_test` runs `verify_all_bibs`, so success is the
        // payload BIB authenticating.
        let _ = parse_full_for_test(&new_data, &keys)
            .unwrap_or_else(|error| panic!("Re-parse after cascade failed: {error}"));
    }

    #[test]
    fn not_called_when_bib_empties() {
        let sign_k = sign_key();
        let enc_k = enc_key();
        let keys = bpsec::key::KeySet::new(vec![sign_k.clone(), enc_k.clone()]);

        let with_unknown = build_with_unknown_block();
        let signed = sign(&with_unknown, &[2], &sign_k);
        let encrypted = encrypt(&signed, 2, &enc_k);

        let new_bundle = match parse_full_for_test(&encrypted, &keys) {
            Ok((bundle, Some(_))) => bundle,
            Ok((_, None)) => panic!("expected Rewritten"),
            Err(error) => panic!("Parse failed: {error}"),
        };

        assert!(!new_bundle.blocks.contains_key(&2), "unknown block dropped");
        assert_eq!(
            count_type(&new_bundle, block::Type::BlockIntegrity),
            0,
            "BIB (emptied by cascade) must be dropped — helper must NOT be invoked"
        );
        assert_eq!(
            count_type(&new_bundle, block::Type::BlockSecurity),
            0,
            "All BCBs (orphaned by BIB drop) must be dropped"
        );
        assert!(new_bundle.blocks.contains_key(&1), "payload survives");
    }

    // RFC 9172 §5.1.1.
    #[test]
    fn corrupt_covered_bib_is_failure_dropped() {
        let sign_k = sign_key();
        let enc_k_val = rand_k(16);
        let wrong_k_val = rand_k(16);
        assert_ne!(
            enc_k_val, wrong_k_val,
            "the wrong key must differ from the encryption key"
        );
        let enc_k = enc_key_with_k(&enc_k_val);

        let (_, base) =
            builder::Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
                .with_payload(b"payload data".as_slice().into())
                .build(creation_timestamp::CreationTimestamp::now())
                .unwrap();
        let signed = sign(&base, &[1], &sign_k);
        let encrypted = encrypt(&signed, 1, &enc_k);

        let (pre, _) = parse_full_for_test(
            &encrypted,
            &bpsec::key::KeySet::new(vec![sign_k.clone(), enc_k.clone()]),
        )
        .expect("correct keys parse");
        let bib_num = find_bib(&pre).expect("BIB present");
        let bib_bcb_num = pre.blocks[&bib_num].bcb.expect("BIB must be BCB-encrypted");

        // Same kid, wrong bytes: `DecryptionFailed`, not `NoKey`.
        let wrong_enc_k = enc_key_with_k(&wrong_k_val);
        let wrong_keys = bpsec::key::KeySet::new(vec![sign_k, wrong_enc_k]);

        let (bundle, _chunks) = parse_full_for_test(&encrypted, &wrong_keys)
            .expect("§5.1.1 failure-drop: bundle survives a corrupt covered BIB");

        assert!(
            !bundle.blocks.contains_key(&bib_num),
            "corrupt BIB must be dropped"
        );
        assert!(
            !bundle.blocks.contains_key(&bib_bcb_num),
            "BCB protecting the corrupt BIB must be dropped"
        );
        assert!(bundle.blocks.contains_key(&1), "payload must survive");
    }

    // RFC 9172 §5.1.1 with a shared BCB (RFC 9173 Appendix A.4): only the
    // BIB is dropped; queuing the shared BCB would strand the payload.
    #[test]
    fn multi_target_bcb_failure_drop_spares_the_shared_bcb() {
        let mut data = hex_literal::hex!(
            "9f88070000820282010282028202018202820201820018281a000f4240850b0300
             005846438ed6208eb1c1ffb94d952175167df0902902064a2983910c4fb2340790bf
             420a7d1921d5bf7c4721e02ab87a93ab1e0b75cf62e4948727c8b5dae46ed2af0543
             9b88029191850c0201005849820301020182028202018382014c5477656c76653132
             313231328202038204078281820150220ffc45c8a901999ecc60991dd78b29818201
             50d2c51cb2481792dae8b21d848cede99b8501010000582390eab6457593379298a8
             724e16e61f837488e127212b59ac91f8a86287b7d07630a122ff"
        )
        .to_vec();

        // The Appendix A.4 keys, pinned with the capture, so the byte flip is
        // what breaks verification.
        let keys: bpsec::key::KeySet = serde_json::from_value(serde_json::json!({
            "keys": [
                {
                    "kid": "ipn:2.1",
                    "kty": "oct",
                    "alg": "HS384",
                    "key_ops": ["verify"],
                    "k": "GisaKxorGisaKxorGisaKw"
                },
                {
                    "kid": "ipn:2.1",
                    "kty": "oct",
                    "enc": "A256GCM",
                    "key_ops": ["decrypt"],
                    "k": "cXdlcnR5dWlvcGFzZGZnaHF3ZXJ0eXVpb3Bhc2RmZ2g"
                }
            ]
        }))
        .unwrap();

        // The pristine vector verifies, so the byte flip is load-bearing.
        let (pristine, _) = parse_full_for_test(&data, &keys)
            .expect("the pristine A.4 vector must parse cleanly with the pinned keys");
        assert!(pristine.blocks.contains_key(&3), "pristine BIB survives");

        // Block 3's body is the 70-byte string after its `58 46` head.
        let pos = data
            .windows(2)
            .position(|w| w == hex_literal::hex!("5846"))
            .expect("BIB body header present")
            + 2;
        data[pos] ^= 0x01;

        let (bundle, chunks) = parse_full_for_test(&data, &keys)
            .expect("§5.1.1 failure-drop: bundle survives a corrupt target of a shared BCB");
        assert!(chunks.is_some(), "the bundle must be rewritten");
        assert!(!bundle.blocks.contains_key(&3), "corrupt BIB dropped");
        assert!(
            bundle.blocks.contains_key(&2),
            "shared BCB survives, still covering the payload"
        );
        assert!(bundle.blocks.contains_key(&1), "payload survives");
    }

    // RFC 9172 §5.1.1 at the editor level, without `checks::verify`.
    #[test]
    fn remove_blocks_failure_drop_with_undecryptable_bib() {
        let sign_k = sign_key();
        let enc_k_val = rand_k(16);
        let wrong_k_val = rand_k(16);
        assert_ne!(
            enc_k_val, wrong_k_val,
            "the wrong key must differ from the encryption key"
        );
        let enc_k = enc_key_with_k(&enc_k_val);

        // After sign([2]) and encrypt(2): block 2 unknown (encrypted), 3 the
        // BIB over it (encrypted), 4 the BCB over 2, 5 the BCB over 3.
        let base = build_with_unknown_block();
        let signed = sign(&base, &[2], &sign_k);
        let encrypted = encrypt(&signed, 2, &enc_k);

        let (enc_bytes, raw, _, _) = raw_parse_tuple(Bytes::copy_from_slice(&encrypted)).unwrap();
        let bib_num = find_bib(&raw).expect("BIB present");
        let bcb_over_2 = raw.blocks[&2].bcb.expect("block 2 is BCB-encrypted");
        let bcb_over_bib = raw.blocks[&bib_num].bcb.expect("BIB is BCB-encrypted");

        // Same kid, wrong bytes: `DecryptionFailed`, not `NoKey`.
        let wrong_enc_k = enc_key_with_k(&wrong_k_val);
        let wrong_keys = bpsec::key::KeySet::new(vec![sign_k, wrong_enc_k]);

        let to_remove: HashSet<u64> = [2, bib_num, bcb_over_2, bcb_over_bib].into_iter().collect();
        let (bundle, _chunks) =
            rewrite::apply_rewrites(&enc_bytes, &raw, &wrong_keys, HashMap::new(), to_remove)
                .expect("apply_rewrites")
                .expect("at least one block was removed");

        assert!(
            !bundle.blocks.contains_key(&2),
            "corrupt block must be dropped"
        );
        assert!(!bundle.blocks.contains_key(&bib_num), "BIB must be dropped");
        assert!(
            !bundle.blocks.contains_key(&bcb_over_2),
            "BCB over corrupt block must be dropped"
        );
        assert!(
            !bundle.blocks.contains_key(&bcb_over_bib),
            "BCB over BIB must be dropped"
        );
        assert!(bundle.blocks.contains_key(&1), "payload must survive");
    }

    use hardy_bpv7::bpsec::edit::BPSecEditor;
    use hardy_bpv7::editor::Editor;

    #[test]
    fn removing_bib_outright_clears_target_coverage() {
        let sign_k = sign_key();
        let base = build_with_unknown_block();
        let signed = sign(&base, &[1, 2], &sign_k);

        let (bytes, raw, _, _) = raw_parse_tuple(Bytes::copy_from_slice(&signed)).unwrap();
        let bib_num = find_bib(&raw).expect("BIB present");
        assert!(matches!(raw.blocks[&1].bib, block::BibCoverage::Some(n) if n == bib_num));
        assert!(matches!(raw.blocks[&2].bib, block::BibCoverage::Some(n) if n == bib_num));

        let (editor, removed) = Editor::new(&raw, &bytes)
            .remove_blocks(HashSet::from([bib_num]), &empty_keys())
            .map_err(|(_, e)| e)
            .unwrap();
        assert_eq!(removed, HashSet::from([bib_num]));

        let (bundle, _) = editor.rebuild_bundle().unwrap();
        assert!(!bundle.blocks.contains_key(&bib_num), "BIB removed");
        assert!(
            matches!(bundle.blocks[&1].bib, block::BibCoverage::None),
            "target 1 coverage cleared"
        );
        assert!(
            matches!(bundle.blocks[&2].bib, block::BibCoverage::None),
            "target 2 coverage cleared"
        );
    }

    #[test]
    fn remove_blocks_screens_request() {
        let sign_k = sign_key();
        let enc_k = enc_key();
        let base = build_with_unknown_block();

        let (bytes, raw, _, _) = raw_parse_tuple(Bytes::copy_from_slice(&base)).unwrap();
        let (_, err) = Editor::new(&raw, &bytes)
            .remove_blocks(HashSet::from([0u64]), &empty_keys())
            .map(|_| ())
            .unwrap_err();
        assert!(matches!(err, editor::Error::PrimaryBlock), "{err}");
        let (_, err) = Editor::new(&raw, &bytes)
            .remove_blocks(HashSet::from([1u64]), &empty_keys())
            .map(|_| ())
            .unwrap_err();
        assert!(matches!(err, editor::Error::PayloadBlock), "{err}");

        // Alone, the BCB would strand block 2's ciphertext.
        let signed = sign(&base, &[2], &sign_k);
        let encrypted = encrypt(&signed, 2, &enc_k);
        let (bytes, raw, _, _) = raw_parse_tuple(Bytes::copy_from_slice(&encrypted)).unwrap();
        let bcb_over_2 = raw.blocks[&2].bcb.expect("block 2 is BCB-encrypted");
        let (_, err) = Editor::new(&raw, &bytes)
            .remove_blocks(HashSet::from([bcb_over_2]), &empty_keys())
            .map(|_| ())
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("without also removing all of its targets"),
            "{err}"
        );
    }

    #[test]
    fn maybe_covered_target_pulled_back_without_keys() {
        let sign_k = sign_key();
        let enc_k = enc_key();
        let base = build_with_unknown_block();
        let signed = sign(&base, &[2], &sign_k);
        let encrypted = encrypt(&signed, 2, &enc_k);

        let (bytes, raw, _, _) = raw_parse_tuple(Bytes::copy_from_slice(&encrypted)).unwrap();
        let bib_num = find_bib(&raw).expect("BIB present");
        assert!(matches!(raw.blocks[&2].bib, block::BibCoverage::Maybe));

        let (editor, removed) = Editor::new(&raw, &bytes)
            .remove_blocks(HashSet::from([2u64]), &empty_keys())
            .map_err(|(_, e)| e)
            .unwrap();
        assert!(removed.is_empty(), "pulled-back request removes nothing");
        let (bundle, _) = editor.rebuild_bundle().unwrap();
        assert!(
            bundle.blocks.contains_key(&2),
            "Maybe-covered target retained"
        );
        assert!(
            bundle.blocks.contains_key(&bib_num),
            "encrypted BIB retained"
        );

        let result = rewrite::apply_rewrites(
            &bytes,
            &raw,
            &empty_keys(),
            HashMap::new(),
            HashSet::from([2u64]),
        )
        .expect("apply_rewrites");
        assert!(
            result.is_none(),
            "no rewrite for a fully pulled-back request"
        );
    }

    #[test]
    fn phantom_removals_are_not_reported() {
        let base = build_with_unknown_block();
        let (bytes, raw, _, _) = raw_parse_tuple(Bytes::copy_from_slice(&base)).unwrap();

        let (_, removed) = Editor::new(&raw, &bytes)
            .remove_blocks(HashSet::from([99u64]), &empty_keys())
            .map_err(|(_, e)| e)
            .unwrap();
        assert!(removed.is_empty());

        let result = rewrite::apply_rewrites(
            &bytes,
            &raw,
            &empty_keys(),
            HashMap::new(),
            HashSet::from([99u64]),
        )
        .expect("apply_rewrites");
        assert!(
            result.is_none(),
            "phantom request must not read as Rewritten"
        );
    }

    #[test]
    fn remove_encryption_clears_bcb_coverage() {
        let enc_k = enc_key();
        let keys = bpsec::key::KeySet::new(vec![enc_k.clone()]);

        let (_, base) =
            builder::Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
                .with_payload(b"payload data".as_slice().into())
                .build(creation_timestamp::CreationTimestamp::now())
                .unwrap();
        let encrypted = encrypt(&base, 1, &enc_k);
        let (bytes, raw, _, _) = raw_parse_tuple(Bytes::copy_from_slice(&encrypted)).unwrap();
        let bcb_num = raw.blocks[&1].bcb.expect("payload is BCB-encrypted");

        let editor = bpsec::edit::remove_encryption(Editor::new(&raw, &bytes), 1, &keys)
            .map_err(|(_, e)| e)
            .unwrap();
        let (bundle, _) = editor.rebuild_bundle().unwrap();
        assert!(
            !bundle.blocks.contains_key(&bcb_num),
            "single-target BCB dropped"
        );
        assert!(
            bundle.blocks[&1].bcb.is_none(),
            "target's BCB coverage cleared"
        );
    }

    #[test]
    fn producer_output_satisfies_structural_check() {
        let (_, base) =
            builder::Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
                .with_payload(b"payload data".as_slice().into())
                .build(creation_timestamp::CreationTimestamp::now())
                .unwrap();

        let signed = sign(&base, &[1], &sign_key());
        parse::parse(Bytes::copy_from_slice(&signed))
            .expect("signer output must pass structural check");

        let encrypted = encrypt(&signed, 1, &enc_key());
        parse::parse(Bytes::copy_from_slice(&encrypted))
            .expect("encryptor output must pass structural check");
    }
}

#[cfg(all(feature = "rfc9173", feature = "serde"))]
mod deferred_payload_bib_tests {
    use super::*;
    use hardy_bpv7::parse::{BundleParser, ParserProgress};

    fn sign_key() -> bpsec::key::Key {
        serde_json::from_value(serde_json::json!({
            "kid": "ipn:2.1",
            "kty": "oct",
            "alg": "HS256",
            "key_ops": ["sign", "verify"],
            "k": rand_k(18)
        }))
        .unwrap()
    }

    // Far larger than any parser chunk, so the parser reports `Partial`
    // first.
    fn signed_large_payload(key: &bpsec::key::Key) -> Box<[u8]> {
        let (_, base) =
            builder::Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
                .with_payload(vec![0xAB_u8; 50_000].as_slice().into())
                .build(creation_timestamp::CreationTimestamp::now())
                .unwrap();
        let (bytes, raw, _, _) = raw_parse_tuple(Bytes::copy_from_slice(&base)).expect("parse");
        bpsec::signer::Signer::new(&raw, &bytes)
            .sign_block(
                1,
                bpsec::signer::Context::HMAC_SHA2(bpsec::rfc9173::ScopeFlags::default()),
                "ipn:2.1".parse().unwrap(),
                key,
            )
            .map_err(|(_, e)| e)
            .unwrap()
            .rebuild()
            .unwrap()
    }

    fn signed_payload_and_keys() -> (Box<[u8]>, bpsec::key::KeySet) {
        let key = sign_key();
        let full = signed_large_payload(&key);
        (full, bpsec::key::KeySet::new(vec![key]))
    }

    // Pushed in 64-byte runs until the payload's tail comes back.
    fn parse_headers_only(full: &[u8]) -> Parsed {
        let mut parser = BundleParser::new(256);
        for c in full.chunks(64) {
            match parser.push(Bytes::copy_from_slice(c)).unwrap() {
                ParserProgress::NeedMore(_) => {}
                ParserProgress::Partial { consumed, .. } => {
                    return parser.finish(consumed).unwrap();
                }
                ParserProgress::Ready(_) => {
                    panic!("a bundle pushed in pieces must reach Partial, not Ready")
                }
            }
        }
        panic!("parser never reached Partial");
    }

    #[test]
    fn payload_bib_deferred_then_verified() {
        let (full, keys) = signed_payload_and_keys();

        let Parsed {
            data: consumed,
            bundle: mut raw,
            bcbs: bcb_ops,
            bibs: mut bib_ops,
        } = parse_headers_only(&full);
        let bib_block = *bib_ops.keys().next().expect("a BIB op-set");
        assert!(
            raw.blocks.get(&1).unwrap().payload(&consumed).is_none(),
            "payload body must not be resident in the headers-only buffer"
        );

        let mut decrypted = HashMap::new();
        let no_updates = HashMap::new();
        let facts = checks::verify(
            &consumed,
            &keys,
            &mut raw.blocks,
            &bcb_ops,
            &mut bib_ops,
            &mut decrypted,
            &no_updates,
        )
        .unwrap();
        assert!(
            facts.deferred_bibs.contains_key(&bib_block) && facts.deferred_bibs.len() == 1,
            "the block-1 BIB is deferred, not checked inline"
        );
        assert!(
            !bib_ops.contains_key(&bib_block),
            "verify hands the deferred op-set over owned — drained out of bib_ops"
        );

        for (_, mut verifier) in
            checks::begin_payload_verification(&full, &keys, &raw.blocks, &facts.deferred_bibs)
                .expect("verifier construction needs only header material")
        {
            let payload = raw.blocks.get(&1).unwrap().payload(&full).unwrap();
            verifier.update(payload);
            verifier
                .finish()
                .expect("deferred payload BIB verifies against the full bundle");
        }
    }

    fn deferred_setup(
        full: &[u8],
        keys: &bpsec::key::KeySet,
    ) -> (Bytes, hardy_bpv7::bundle::Bundle, checks::VerifyFacts) {
        let Parsed {
            data: consumed,
            bundle: mut raw,
            bcbs: bcb_ops,
            bibs: mut bib_ops,
        } = parse_headers_only(full);
        let mut decrypted = HashMap::new();
        let no_updates = HashMap::new();
        let facts = checks::verify(
            &consumed,
            keys,
            &mut raw.blocks,
            &bcb_ops,
            &mut bib_ops,
            &mut decrypted,
            &no_updates,
        )
        .unwrap();
        (consumed, raw, facts)
    }

    #[test]
    fn payload_bib_verifies_incrementally() {
        let (full, keys) = signed_payload_and_keys();
        let (consumed, raw, facts) = deferred_setup(&full, &keys);
        let bib_block = *facts.deferred_bibs.keys().next().expect("a deferred BIB");

        let mut verifiers =
            checks::begin_payload_verification(&consumed, &keys, &raw.blocks, &facts.deferred_bibs)
                .expect("verifier construction needs only header material");
        assert_eq!(verifiers.len(), 1);
        let (got_bib, mut verifier) = verifiers.pop().unwrap();
        assert_eq!(
            got_bib, bib_block,
            "failure attribution rides the BIB number"
        );

        // `payload_range` is bundle-absolute; `data` alone is extent-relative.
        let data_range = raw.blocks.get(&1).unwrap().payload_range();
        let btsd = &full[data_range.start as usize..data_range.end as usize];
        for chunk in btsd.chunks(7) {
            verifier.update(chunk);
        }
        verifier.finish().expect("streamed payload BIB verifies");
    }

    #[test]
    fn payload_bib_incremental_tamper_fails() {
        let (full, keys) = signed_payload_and_keys();
        let (consumed, raw, facts) = deferred_setup(&full, &keys);

        let mut verifiers =
            checks::begin_payload_verification(&consumed, &keys, &raw.blocks, &facts.deferred_bibs)
                .unwrap();
        let (_, mut verifier) = verifiers.pop().unwrap();

        let data_range = raw.blocks.get(&1).unwrap().payload_range();
        let mut btsd = full[data_range.start as usize..data_range.end as usize].to_vec();
        let mid = btsd.len() / 2;
        btsd[mid] ^= 0xFF;
        for chunk in btsd.chunks(1024) {
            verifier.update(chunk);
        }
        let err = verifier
            .finish()
            .expect_err("tampered streamed payload must fail");
        assert!(
            matches!(err, bpsec::Error::IntegrityCheckFailed),
            "expected IntegrityCheckFailed, got {err:?}"
        );
    }

    #[test]
    fn payload_bib_incremental_nokey_skips() {
        let (full, keys) = signed_payload_and_keys();
        let (consumed, raw, facts) = deferred_setup(&full, &keys);

        let empty_keys = bpsec::key::KeySet::new(vec![]);
        let verifiers = checks::begin_payload_verification(
            &consumed,
            &empty_keys,
            &raw.blocks,
            &facts.deferred_bibs,
        )
        .expect("NoKey is a soft skip, not an error");
        assert!(verifiers.is_empty());
    }

    // The verifier owns its key material so it can cross `await` points.
    #[test]
    fn bib_verifier_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<bpsec::bib::Verifier>();
    }

    // The assert-empty discharge sites enforce nothing if `is_empty` can lie.
    #[test]
    fn verify_all_bibs_defers_nonempty_on_headers_only_buffer() {
        let (full, keys) = signed_payload_and_keys();

        let Parsed {
            data: consumed,
            bundle: raw,
            bibs: bib_ops,
            ..
        } = parse_headers_only(&full);
        let bib_block = *bib_ops.keys().next().expect("a BIB op-set");

        let no_decrypted = HashMap::new();
        let no_updates = HashMap::new();
        let deferred = checks::verify_all_bibs(
            &consumed,
            &keys,
            &raw.blocks,
            &bib_ops,
            &no_decrypted,
            &no_updates,
        )
        .expect("the non-resident payload target defers, it does not fail");
        assert!(
            !deferred.is_empty(),
            "the block-1 BIB must be reported as deferred"
        );
        assert_eq!(deferred.iter().collect::<Vec<_>>(), vec![bib_block]);
    }

    #[test]
    fn all_resident_verifies_inline_without_deferring() {
        let (full, keys) = signed_payload_and_keys();

        let (data, mut raw, bcb_ops, mut bib_ops) =
            raw_parse_tuple(Bytes::copy_from_slice(&full)).unwrap();
        let mut decrypted = HashMap::new();
        let no_updates = HashMap::new();
        let facts = checks::verify(
            &data,
            &keys,
            &mut raw.blocks,
            &bcb_ops,
            &mut bib_ops,
            &mut decrypted,
            &no_updates,
        )
        .unwrap();
        assert!(
            facts.deferred_bibs.is_empty(),
            "nothing is deferred when the payload is resident"
        );
    }
}
