use core::time::Duration;
use hardy_bpv7::{
    Bundle,
    block::{BibCoverage, Block, Type},
    bpsec::{self, bcb, bib, edit::BPSecEditor, encryptor, key, rfc9173::ScopeFlags, signer},
    builder::Builder,
    checks,
    creation_timestamp::CreationTimestamp,
    editor::{self, Chunk, Editor},
    parse,
};
use std::collections::HashMap;

mod common;
use self::common::rand_k;
fn count_blocks_of_type(bundle: &Bundle, block_type: Type) -> usize {
    bundle
        .blocks
        .values()
        .filter(|b| b.block_type == block_type)
        .count()
}

// The Signer and Encryptor take a `&Bundle`; a structural re-parse gives one.
fn raw_of(bytes: &[u8]) -> Bundle {
    parse::parse(::bytes::Bytes::copy_from_slice(bytes))
        .expect("parse")
        .bundle
}

#[allow(clippy::type_complexity)]
fn validate_with_keys(
    data: &[u8],
    keys: &key::KeySet,
) -> Result<
    (
        ::bytes::Bytes,
        Bundle,
        HashMap<u64, bpsec::bcb::OperationSet>,
        HashMap<u64, bpsec::bib::OperationSet>,
    ),
    hardy_bpv7::Error,
> {
    let parse::Parsed {
        data,
        mut bundle,
        bcbs: bcb_ops,
        bibs: mut bib_ops,
    } = parse::parse(::bytes::Bytes::copy_from_slice(data))?;

    checks::classify_unsupported(&bundle.blocks, &bcb_ops, &bib_ops, &[])?;

    // `DecryptionFailed` is rejected: this helper is not a Verifier.
    let mut decrypted = HashMap::new();
    let no_updates = HashMap::new();
    let failed_bibs = checks::decrypt_and_validate_covered_bibs(
        &data,
        keys,
        &mut bundle.blocks,
        &bcb_ops,
        &mut bib_ops,
        &mut decrypted,
        &no_updates,
    )?;
    if !failed_bibs.is_empty() {
        return Err(hardy_bpv7::bpsec::Error::DecryptionFailed.into());
    }

    // `verify_all_bibs` borrows, leaving `bib_ops` for the tests that inspect
    // it.
    let deferred = checks::verify_all_bibs(
        &data,
        keys,
        &bundle.blocks,
        &bib_ops,
        &decrypted,
        &no_updates,
    )?;
    assert!(deferred.is_empty(), "a complete buffer defers nothing");

    Ok((data, bundle, bcb_ops, bib_ops))
}

fn verify_block(
    block_number: u64,
    blocks: &HashMap<u64, Block>,
    data: &[u8],
    bcb_ops: &HashMap<u64, bpsec::bcb::OperationSet>,
    bib_ops: &HashMap<u64, bpsec::bib::OperationSet>,
    keys: &key::KeySet,
) -> Result<bool, hardy_bpv7::Error> {
    let target = blocks
        .get(&block_number)
        .ok_or(hardy_bpv7::Error::MissingBlock(block_number))?;
    let bib_block_number = match target.bib {
        hardy_bpv7::block::BibCoverage::Some(n) => n,
        hardy_bpv7::block::BibCoverage::None => return Ok(false),
        hardy_bpv7::block::BibCoverage::Maybe => {
            return Err(hardy_bpv7::Error::InvalidBPSec(bpsec::Error::MaybeHasBib(
                block_number,
            )));
        }
    };
    let opset = bib_ops
        .get(&bib_block_number)
        .ok_or(hardy_bpv7::Error::Altered)?;
    let op = opset
        .operations()
        .get(&block_number)
        .ok_or(hardy_bpv7::Error::Altered)?;
    let block_set = bpsec::DecryptingReader::new(blocks, data, bcb_ops, keys);
    op.verify(
        keys,
        bpsec::bib::OperationArgs {
            bpsec_source: opset.source(),
            target: block_number,
            source: bib_block_number,
            blocks: &block_set,
        },
    )
    .map(|_| true)
    .map_err(hardy_bpv7::Error::InvalidBPSec)
}

fn block_data<'a>(
    block_number: u64,
    blocks: &'a HashMap<u64, Block>,
    data: &'a [u8],
    bcb_ops: &'a HashMap<u64, bpsec::bcb::OperationSet>,
    keys: &'a key::KeySet,
) -> Result<hardy_bpv7::block::Payload<'a>, hardy_bpv7::Error> {
    bpsec::DecryptingReader::new(blocks, data, bcb_ops, keys)
        .block_data(block_number)?
        .ok_or(hardy_bpv7::Error::Altered)
}

#[test]
fn rfc9173_appendix_a_1() {
    // RFC 9173 Appendix A.1.4.
    let data = hex_literal::hex!(
        "9f88070000820282010282028202018202820201820018281a000f4240850b0200
                005856810101018202820201828201078203008181820158403bdc69b3a34a2b5d3a
                8554368bd1e808f606219d2a10a846eae3886ae4ecc83c4ee550fdfb1cc636b904e2
                f1a73e303dcd4b6ccece003e95e8164dcc89a156e185010100005823526561647920
                746f2067656e657261746520612033322d62797465207061796c6f6164ff"
    );
    let keys: key::KeySet = serde_json::from_value(serde_json::json!({
        "keys": [{
            "kid": "ipn:2.1",
            "kty": "oct",
            "alg": "HS512",
            "key_ops": ["verify"],
            "k": "GisaKxorGisaKxorGisaKw"
        }]
    }))
    .unwrap();

    let (data, raw, bcb_ops, bib_ops) = validate_with_keys(&data, &keys).unwrap();
    verify_block(1, &raw.blocks, &data, &bcb_ops, &bib_ops, &keys).expect("Failed to verify");
}

#[test]
fn rfc9173_appendix_a_2() {
    // RFC 9173 Appendix A.2.4.
    let data = hex_literal::hex!(
        "9f88070000820282010282028202018202820201820018281a000f4240850c0201
                0058508101020182028202018482014c5477656c7665313231323132820201820358
                1869c411276fecddc4780df42c8a2af89296fabf34d7fae7008204008181820150ef
                a4b5ac0108e3816c5606479801bc04850101000058233a09c1e63fe23a7f66a59c73
                03837241e070b02619fc59c5214a22f08cd70795e73e9aff"
    );
    let keys: key::KeySet = serde_json::from_value(serde_json::json!({
        "keys": [{
            "kid": "ipn:2.1",
            "kty": "oct",
            "alg": "A128KW",
            "enc": "A128GCM",
            "key_ops": ["unwrapKey", "decrypt"],
            "k": "YWJjZGVmZ2hpamtsbW5vcA"
        }]
    }))
    .unwrap();

    let (data, raw, bcb_ops, _bib_ops) = validate_with_keys(&data, &keys).unwrap();
    block_data(1, &raw.blocks, &data, &bcb_ops, &keys).expect("Failed to decrypt");
}

// RFC 9173 Appendix A.3: a BCB over the payload, a BIB over blocks 0 and 2.
const APPENDIX_A_3: [u8; 239] = hex_literal::hex!(
    "9f88070000820282010282028202018202820201820018281a000f4240850b0300
            00585c8200020101820282030082820105820300828182015820cac6ce8e4c5dae57
            988b757e49a6dd1431dc04763541b2845098265bc817241b81820158203ed614c0d9
            7f49b3633627779aa18a338d212bf3c92b97759d9739cd50725596850c0401005834
            8101020182028202018382014c5477656c7665313231323132820201820400818182
            0150efa4b5ac0108e3816c5606479801bc0485070200004319012c85010100005823
            3a09c1e63fe23a7f66a59c7303837241e070b02619fc59c5214a22f08cd70795e73e
            9aff"
);

#[test]
fn rfc9173_appendix_a_3() {
    let data = APPENDIX_A_3;
    let keys: key::KeySet = serde_json::from_value(serde_json::json!({
        "keys": [
            {
                "kid": "ipn:3.0",
                "kty": "oct",
                "alg": "HS256",
                "key_ops": ["verify"],
                "k": "GisaKxorGisaKxorGisaKw"
            },
            {
                "kid": "ipn:2.1",
                "kty": "oct",
                "alg": "dir",
                "enc": "A128GCM",
                "key_ops": ["decrypt"],
                "k": "cXdlcnR5dWlvcGFzZGZnaA"
            }
        ]
    }))
    .unwrap();

    let (data, raw, bcb_ops, bib_ops) = validate_with_keys(&data, &keys).unwrap();
    verify_block(2, &raw.blocks, &data, &bcb_ops, &bib_ops, &keys).expect("Failed to verify");
    verify_block(0, &raw.blocks, &data, &bcb_ops, &bib_ops, &keys).expect("Failed to verify");
    block_data(1, &raw.blocks, &data, &bcb_ops, &keys).expect("Failed to decrypt");
}

#[test]
fn rfc9173_appendix_a_4() {
    // RFC 9173 Appendix A.4.5.
    let data = hex_literal::hex!(
        "9f88070000820282010282028202018202820201820018281a000f4240850b0300
                005846438ed6208eb1c1ffb94d952175167df0902902064a2983910c4fb2340790bf
                420a7d1921d5bf7c4721e02ab87a93ab1e0b75cf62e4948727c8b5dae46ed2af0543
                9b88029191850c0201005849820301020182028202018382014c5477656c76653132
                313231328202038204078281820150220ffc45c8a901999ecc60991dd78b29818201
                50d2c51cb2481792dae8b21d848cede99b8501010000582390eab6457593379298a8
                724e16e61f837488e127212b59ac91f8a86287b7d07630a122ff"
    );
    let keys: key::KeySet = serde_json::from_value(serde_json::json!({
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

    let (data, raw, bcb_ops, bib_ops) = validate_with_keys(&data, &keys).unwrap();
    block_data(1, &raw.blocks, &data, &bcb_ops, &keys).expect("Failed to decrypt");
    verify_block(1, &raw.blocks, &data, &bcb_ops, &bib_ops, &keys).expect("Failed to verify");
}

// Requirement: LLR 2.2.4, 2.2.7
#[test]
fn test_wrapped_key_sign_and_verify() {
    let (_bundle, bundle_bytes) =
        Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
            .with_payload(b"key-wrap test".as_slice().into())
            .build(CreationTimestamp::now())
            .unwrap();

    let kek: key::Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "HS256+A128KW",
        "key_ops": ["sign", "verify", "wrapKey", "unwrapKey"],
        "k": rand_k(16)
    }))
    .unwrap();
    let keys = key::KeySet::new(vec![kek.clone()]);

    let raw = raw_of(&bundle_bytes);
    let signer = signer::Signer::new(&raw, &bundle_bytes)
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(ScopeFlags::default()),
            "ipn:2.1".parse().unwrap(),
            &kek,
        )
        .map_err(|(_, e)| e)
        .expect("Failed to sign with key wrapping");
    let signed_bytes = signer.rebuild().expect("Failed to rebuild");

    let (signed_bytes, parsed, bcb_ops, bib_ops) =
        validate_with_keys(&signed_bytes, &keys).expect("Failed to parse signed bundle");
    verify_block(1, &parsed.blocks, &signed_bytes, &bcb_ops, &bib_ops, &keys)
        .expect("Key-wrap verification should succeed");
}

// Requirement: LLR 2.2.4, 2.2.7
#[test]
fn test_wrapped_key_wrong_kek() {
    let (_bundle, bundle_bytes) =
        Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
            .with_payload(b"key-wrap fail test".as_slice().into())
            .build(CreationTimestamp::now())
            .unwrap();

    let kek_k = rand_k(16);
    let wrong_k = rand_k(16);
    assert_ne!(
        kek_k, wrong_k,
        "the wrong KEK must differ from the signing KEK"
    );

    let sign_kek: key::Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "HS256+A128KW",
        "key_ops": ["sign", "wrapKey"],
        "k": kek_k
    }))
    .unwrap();

    let raw = raw_of(&bundle_bytes);
    let signer = signer::Signer::new(&raw, &bundle_bytes)
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(ScopeFlags::default()),
            "ipn:2.1".parse().unwrap(),
            &sign_kek,
        )
        .map_err(|(_, e)| e)
        .expect("Failed to sign");
    let signed_bytes = signer.rebuild().expect("Failed to rebuild");

    let wrong_kek: key::Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "HS256+A128KW",
        "key_ops": ["verify", "unwrapKey"],
        "k": wrong_k
    }))
    .unwrap();
    let wrong_keys = key::KeySet::new(vec![wrong_kek]);

    let result = validate_with_keys(&signed_bytes, &wrong_keys);
    assert!(result.is_err(), "Verification with wrong KEK should fail");
}

#[test]
fn test_sign_then_encrypt() {
    let (_bundle, bundle_bytes) =
        Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
            .with_report_to("ipn:2.1".parse().unwrap())
            .with_lifetime(Duration::from_millis(1000))
            .with_payload(b"hello".as_slice().into())
            .build(CreationTimestamp::now())
            .unwrap();

    let sign_key: key::Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "HS256",
        "key_ops": ["sign", "verify"],
        "k": rand_k(18)
    }))
    .unwrap();
    let enc_key: key::Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "A128KW",
        "enc": "A128GCM",
        "key_ops": ["encrypt", "decrypt", "wrapKey", "unwrapKey"],
        "k": rand_k(16)
    }))
    .unwrap();
    let sign_keys = key::KeySet::new(vec![sign_key.clone()]);
    let enc_keys = key::KeySet::new(vec![enc_key.clone()]);
    let all_keys = key::KeySet::new(vec![sign_key.clone(), enc_key.clone()]);

    let raw = raw_of(&bundle_bytes);
    let signer = signer::Signer::new(&raw, &bundle_bytes)
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(ScopeFlags::default()),
            "ipn:2.1".parse().unwrap(),
            &sign_key,
        )
        .map_err(|(_, e)| e)
        .expect("Failed to sign block");
    let signed_bytes = signer.rebuild().expect("Failed to rebuild signed bundle");

    validate_with_keys(&signed_bytes, &sign_keys).expect("Failed to parse signed bundle");

    // The security header stays out of the AAD: the BCB header mutates.
    let flags = ScopeFlags {
        include_security_header: false,
        ..ScopeFlags::default()
    };

    let raw = raw_of(&signed_bytes);
    let encryptor = encryptor::Encryptor::new(&raw, &signed_bytes)
        .encrypt_block(
            1,
            encryptor::Context::AES_GCM(flags),
            "ipn:2.1".parse().unwrap(),
            &enc_key,
        )
        .map_err(|(_, e)| e)
        .expect("Failed to encrypt block");
    let encrypted_bytes = encryptor
        .rebuild()
        .expect("Failed to rebuild encrypted bundle");

    let (encrypted_bytes, parsed_enc, bcb_ops, bib_ops) =
        validate_with_keys(&encrypted_bytes, &enc_keys).expect("Failed to parse encrypted bundle");

    if let Some(bib_num) = parsed_enc.blocks.get(&1).and_then(|b| match b.bib {
        hardy_bpv7::block::BibCoverage::Some(n) => Some(n),
        _ => None,
    }) {
        block_data(
            bib_num,
            &parsed_enc.blocks,
            &encrypted_bytes,
            &bcb_ops,
            &enc_keys,
        )
        .expect("BIB Decryption failed");
    }

    verify_block(
        1,
        &parsed_enc.blocks,
        &encrypted_bytes,
        &bcb_ops,
        &bib_ops,
        &all_keys,
    )
    .expect("Verification failed");

    let payload = block_data(1, &parsed_enc.blocks, &encrypted_bytes, &bcb_ops, &enc_keys)
        .expect("Decryption failed");
    assert_eq!(payload.as_ref(), b"hello");
}

#[test]
fn test_rfc9173_decrypt_payload_leaves_bib_encrypted() {
    // RFC 9173 §4.3.1: AES-GCM needs a unique IV per target, so the payload
    // and the BIB get separate BCBs; decrypting the payload leaves the BIB's.
    // decrypting the payload to also decrypt the BIB in the same operation.

    let (_bundle, bundle_bytes) =
        Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
            .with_report_to("ipn:2.1".parse().unwrap())
            .with_lifetime(Duration::from_millis(1000))
            .with_payload(b"test payload data".as_slice().into())
            .build(CreationTimestamp::now())
            .unwrap();

    let sign_key: key::Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "HS256",
        "key_ops": ["sign", "verify"],
        "k": rand_k(18)
    }))
    .unwrap();
    let enc_key: key::Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "A128KW",
        "enc": "A128GCM",
        "key_ops": ["encrypt", "decrypt", "wrapKey", "unwrapKey"],
        "k": rand_k(16)
    }))
    .unwrap();
    let all_keys = key::KeySet::new(vec![sign_key.clone(), enc_key.clone()]);

    let raw = raw_of(&bundle_bytes);
    let signer = signer::Signer::new(&raw, &bundle_bytes)
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(ScopeFlags::default()),
            "ipn:2.1".parse().unwrap(),
            &sign_key,
        )
        .map_err(|(_, e)| e)
        .expect("Failed to sign block");
    let signed_bytes = signer.rebuild().expect("Failed to rebuild signed bundle");

    validate_with_keys(&signed_bytes, &all_keys).expect("Failed to parse signed bundle");

    let flags = ScopeFlags {
        include_security_header: false,
        ..ScopeFlags::default()
    };

    let raw = raw_of(&signed_bytes);
    let encryptor = encryptor::Encryptor::new(&raw, &signed_bytes)
        .encrypt_block(
            1,
            encryptor::Context::AES_GCM(flags),
            "ipn:2.1".parse().unwrap(),
            &enc_key,
        )
        .map_err(|(_, e)| e)
        .expect("Failed to encrypt block");
    let encrypted_bytes = encryptor
        .rebuild()
        .expect("Failed to rebuild encrypted bundle");

    let (encrypted_bytes, parsed_enc, _bcb_ops, _bib_ops) =
        validate_with_keys(&encrypted_bytes, &all_keys).expect("Failed to parse encrypted bundle");

    let bcb_count = count_blocks_of_type(&parsed_enc, Type::BlockSecurity);
    assert_eq!(
        bcb_count, 2,
        "BCB-AES-GCM should create 2 separate BCBs (one for payload, one for BIB)"
    );

    let bib_count = count_blocks_of_type(&parsed_enc, Type::BlockIntegrity);
    assert_eq!(bib_count, 1, "Should have 1 BIB block");

    let raw = raw_of(&encrypted_bytes);
    let editor = bpsec::edit::remove_encryption(Editor::new(&raw, &encrypted_bytes), 1, &all_keys)
        .map_err(|(_, e)| e)
        .expect("Failed to remove BCB from payload");
    let decrypted_bytes = editor
        .rebuild()
        .map(|c| Chunk::flatten(c, &encrypted_bytes))
        .expect("Failed to rebuild after removing payload BCB");

    let (decrypted_bytes, parsed_decrypted, _bcb_ops, _bib_ops) =
        validate_with_keys(&decrypted_bytes, &all_keys).expect("Failed to parse decrypted bundle");

    let bcb_count_after = count_blocks_of_type(&parsed_decrypted, Type::BlockSecurity);
    assert_eq!(
        bcb_count_after, 1,
        "BIB's BCB should remain (RFC 9173 creates separate BCBs due to IV uniqueness)"
    );

    let bib_count_after = count_blocks_of_type(&parsed_decrypted, Type::BlockIntegrity);
    assert_eq!(
        bib_count_after, 1,
        "BIB should remain encrypted (RFC 9173 creates separate BCBs)"
    );

    let payload_block = parsed_decrypted
        .blocks
        .get(&1)
        .expect("Payload block missing");
    let payload_data = payload_block
        .payload(&decrypted_bytes)
        .expect("No payload data");
    assert_eq!(
        payload_data, b"test payload data",
        "Payload should be decrypted"
    );

    assert!(
        matches!(payload_block.crc_type, hardy_bpv7::crc::CrcType::None),
        "Payload should not have CRC when BIB exists"
    );
}

#[test]
fn test_bib_removal_and_readd() {
    let (_bundle, bundle_bytes) =
        Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
            .with_report_to("ipn:2.1".parse().unwrap())
            .with_lifetime(Duration::from_millis(1000))
            .with_payload(b"test payload".as_slice().into())
            .build(CreationTimestamp::now())
            .unwrap();

    let sign_key: key::Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "HS256",
        "key_ops": ["sign", "verify"],
        "k": rand_k(18)
    }))
    .unwrap();
    let keys = key::KeySet::new(vec![sign_key.clone()]);

    let raw = raw_of(&bundle_bytes);
    let signer = signer::Signer::new(&raw, &bundle_bytes)
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(ScopeFlags::default()),
            "ipn:2.1".parse().unwrap(),
            &sign_key,
        )
        .map_err(|(_, e)| e)
        .expect("Failed to sign block");
    let signed_bytes = signer.rebuild().expect("Failed to rebuild signed bundle");

    let (signed_bytes, parsed_signed, bcb_ops, bib_ops) =
        validate_with_keys(&signed_bytes, &keys).expect("Failed to parse signed bundle");

    verify_block(
        1,
        &parsed_signed.blocks,
        &signed_bytes,
        &bcb_ops,
        &bib_ops,
        &keys,
    )
    .expect("Signature verification should succeed");

    let bib_count = count_blocks_of_type(&parsed_signed, Type::BlockIntegrity);
    assert_eq!(bib_count, 1, "Should have 1 BIB after signing");

    let raw = raw_of(&signed_bytes);
    let editor = Editor::new(&raw, &signed_bytes)
        .remove_integrity(1)
        .map_err(|(_, e)| e)
        .expect("Failed to remove BIB");
    let unsigned_bytes = editor
        .rebuild()
        .map(|c| Chunk::flatten(c, &signed_bytes))
        .expect("Failed to rebuild after BIB removal");

    let (unsigned_bytes, parsed_unsigned, bcb_ops, bib_ops) =
        validate_with_keys(&unsigned_bytes, &keys).expect("Failed to parse unsigned bundle");

    let bib_count_after = count_blocks_of_type(&parsed_unsigned, Type::BlockIntegrity);
    assert_eq!(bib_count_after, 0, "Should have 0 BIBs after removal");

    let verify_result = verify_block(
        1,
        &parsed_unsigned.blocks,
        &unsigned_bytes,
        &bcb_ops,
        &bib_ops,
        &keys,
    )
    .expect("verify_block should not error");
    assert!(
        !verify_result,
        "Signature verification should return false when BIB is removed"
    );

    let raw = raw_of(&unsigned_bytes);
    let signer = signer::Signer::new(&raw, &unsigned_bytes)
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(ScopeFlags::default()),
            "ipn:2.1".parse().unwrap(),
            &sign_key,
        )
        .map_err(|(_, e)| e)
        .expect("Failed to re-sign block");
    let resigned_bytes = signer
        .rebuild()
        .expect("Failed to rebuild re-signed bundle");

    let (resigned_bytes, parsed_resigned, bcb_ops, bib_ops) =
        validate_with_keys(&resigned_bytes, &keys).expect("Failed to parse re-signed bundle");

    verify_block(
        1,
        &parsed_resigned.blocks,
        &resigned_bytes,
        &bcb_ops,
        &bib_ops,
        &keys,
    )
    .expect("Signature verification should succeed after re-signing");
}

#[test]
fn test_encrypt_then_sign_fails() {
    // The signer needs plaintext.

    let (_bundle, bundle_bytes) =
        Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
            .with_report_to("ipn:2.1".parse().unwrap())
            .with_lifetime(Duration::from_millis(1000))
            .with_payload(b"payload data".as_slice().into())
            .build(CreationTimestamp::now())
            .unwrap();

    let sign_key: key::Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "HS256",
        "key_ops": ["sign", "verify"],
        "k": rand_k(18)
    }))
    .unwrap();
    let enc_key: key::Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "A128KW",
        "enc": "A128GCM",
        "key_ops": ["encrypt", "decrypt", "wrapKey", "unwrapKey"],
        "k": rand_k(16)
    }))
    .unwrap();
    let all_keys = key::KeySet::new(vec![sign_key.clone(), enc_key.clone()]);

    let flags = ScopeFlags {
        include_security_header: false,
        ..ScopeFlags::default()
    };

    let raw = raw_of(&bundle_bytes);
    let encryptor = encryptor::Encryptor::new(&raw, &bundle_bytes)
        .encrypt_block(
            1,
            encryptor::Context::AES_GCM(flags),
            "ipn:2.1".parse().unwrap(),
            &enc_key,
        )
        .map_err(|(_, e)| e)
        .expect("Failed to encrypt block");
    let encrypted_bytes = encryptor
        .rebuild()
        .expect("Failed to rebuild encrypted bundle");

    validate_with_keys(&encrypted_bytes, &all_keys).expect("Failed to parse encrypted bundle");

    let raw = raw_of(&encrypted_bytes);
    let sign_result = signer::Signer::new(&raw, &encrypted_bytes).sign_block(
        1,
        signer::Context::HMAC_SHA2(ScopeFlags::default()),
        "ipn:2.1".parse().unwrap(),
        &sign_key,
    );

    assert!(
        sign_result.is_err(),
        "Signing an encrypted block should fail"
    );
}

#[test]
fn test_signature_tamper_detection() {
    let (_bundle, bundle_bytes) =
        Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
            .with_report_to("ipn:2.1".parse().unwrap())
            .with_lifetime(Duration::from_millis(1000))
            .with_payload(b"original payload".as_slice().into())
            .build(CreationTimestamp::now())
            .unwrap();

    let sign_key: key::Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "HS256",
        "key_ops": ["sign", "verify"],
        "k": rand_k(18)
    }))
    .unwrap();
    let keys = key::KeySet::new(vec![sign_key.clone()]);

    let raw = raw_of(&bundle_bytes);
    let signer = signer::Signer::new(&raw, &bundle_bytes)
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(ScopeFlags::default()),
            "ipn:2.1".parse().unwrap(),
            &sign_key,
        )
        .map_err(|(_, e)| e)
        .expect("Failed to sign block");
    let signed_bytes = signer.rebuild().expect("Failed to rebuild signed bundle");

    let (signed_bytes, parsed_signed, bcb_ops, bib_ops) =
        validate_with_keys(&signed_bytes, &keys).expect("Failed to parse signed bundle");

    verify_block(
        1,
        &parsed_signed.blocks,
        &signed_bytes,
        &bcb_ops,
        &bib_ops,
        &keys,
    )
    .expect("Signature verification should succeed on untampered bundle");

    let mut tampered_bytes = signed_bytes.to_vec();

    let payload_block = parsed_signed.blocks.get(&1).expect("Payload block missing");
    let payload_range = payload_block.payload_range();
    tampered_bytes[payload_range.end as usize - 1] ^= 0xFF;

    let parse_result = validate_with_keys(&tampered_bytes, &keys);
    assert!(
        matches!(
            parse_result,
            Err(hardy_bpv7::Error::InvalidBPSec(
                hardy_bpv7::bpsec::Error::IntegrityCheckFailed
            ))
        ),
        "Tampered bundle should fail to parse with IntegrityCheckFailed, got error: {:?}",
        parse_result.as_ref().err()
    );
}

#[test]
fn test_bcb_without_bib_removal() {
    let (_bundle, bundle_bytes) =
        Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
            .with_report_to("ipn:2.1".parse().unwrap())
            .with_lifetime(Duration::from_millis(1000))
            .with_payload(b"encrypted data".as_slice().into())
            .build(CreationTimestamp::now())
            .unwrap();

    let enc_key: key::Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "A128KW",
        "enc": "A128GCM",
        "key_ops": ["encrypt", "decrypt", "wrapKey", "unwrapKey"],
        "k": rand_k(16)
    }))
    .unwrap();
    let keys = key::KeySet::new(vec![enc_key.clone()]);

    let flags = ScopeFlags {
        include_security_header: false,
        ..ScopeFlags::default()
    };

    let raw = raw_of(&bundle_bytes);
    let encryptor = encryptor::Encryptor::new(&raw, &bundle_bytes)
        .encrypt_block(
            1,
            encryptor::Context::AES_GCM(flags),
            "ipn:2.1".parse().unwrap(),
            &enc_key,
        )
        .map_err(|(_, e)| e)
        .expect("Failed to encrypt block");
    let encrypted_bytes = encryptor
        .rebuild()
        .expect("Failed to rebuild encrypted bundle");

    let (encrypted_bytes, parsed_enc, _bcb_ops, _bib_ops) =
        validate_with_keys(&encrypted_bytes, &keys).expect("Failed to parse encrypted bundle");

    let bcb_count = count_blocks_of_type(&parsed_enc, Type::BlockSecurity);
    assert_eq!(bcb_count, 1, "Should have 1 BCB after encryption");

    let raw = raw_of(&encrypted_bytes);
    let editor = bpsec::edit::remove_encryption(Editor::new(&raw, &encrypted_bytes), 1, &keys)
        .map_err(|(_, e)| e)
        .expect("Failed to remove BCB");
    let decrypted_bytes = editor
        .rebuild()
        .map(|c| Chunk::flatten(c, &encrypted_bytes))
        .expect("Failed to rebuild after BCB removal");

    let (decrypted_bytes, parsed_decrypted, _bcb_ops, _bib_ops) =
        validate_with_keys(&decrypted_bytes, &keys).expect("Failed to parse decrypted bundle");

    let bcb_count_after = count_blocks_of_type(&parsed_decrypted, Type::BlockSecurity);
    assert_eq!(bcb_count_after, 0, "Should have 0 BCBs after removal");

    let payload_block = parsed_decrypted
        .blocks
        .get(&1)
        .expect("Payload block missing");
    let payload_data = payload_block
        .payload(&decrypted_bytes)
        .expect("No payload data");
    assert_eq!(
        payload_data, b"encrypted data",
        "Payload should match original after decryption"
    );
}

#[test]
fn test_remove_encryption_fails_on_unencrypted_block() {
    let keys: key::KeySet = serde_json::from_value(serde_json::json!({
        "keys": [{
            "kid": "ipn:2.1",
            "kty": "oct",
            "alg": "A128KW",
            "enc": "A128GCM",
            "key_ops": ["wrapKey", "encrypt", "unwrapKey", "decrypt"],
            "k": rand_k(16)
        }]
    }))
    .unwrap();

    let (bundle, bundle_bytes) =
        Builder::new("ipn:1.1".parse().unwrap(), "ipn:2.1".parse().unwrap())
            .with_payload(b"not encrypted".as_slice().into())
            .build(CreationTimestamp::now())
            .expect("Failed to build bundle");

    // The raw parse is inspected; the Builder's `bundle` is consumed by the
    // Editor below.
    let raw = raw_of(&bundle_bytes);
    let bcb_count = count_blocks_of_type(&raw, Type::BlockSecurity);
    assert_eq!(bcb_count, 0, "Should have 0 BCBs (bundle is not encrypted)");
    let _ = bundle;

    let result = bpsec::edit::remove_encryption(Editor::new(&raw, &bundle_bytes), 1, &keys);

    let Err((_, e)) = result else {
        panic!("Expected remove_encryption to fail on unencrypted block");
    };
    assert!(
        e.to_string().contains("not the target of a BCB"),
        "Expected NotEncrypted error, got: {}",
        e
    );
}

#[test]
fn test_remove_integrity_fails_on_unsigned_block() {
    let (bundle, bundle_bytes) =
        Builder::new("ipn:1.1".parse().unwrap(), "ipn:2.1".parse().unwrap())
            .with_payload(b"not signed".as_slice().into())
            .build(CreationTimestamp::now())
            .expect("Failed to build bundle");

    let raw = raw_of(&bundle_bytes);
    let bib_count = count_blocks_of_type(&raw, Type::BlockIntegrity);
    assert_eq!(bib_count, 0, "Should have 0 BIBs (bundle is not signed)");
    let _ = bundle;

    let result = Editor::new(&raw, &bundle_bytes).remove_integrity(1);

    let Err((_, e)) = result else {
        panic!("Expected remove_integrity to fail on unsigned block");
    };
    assert!(
        e.to_string().contains("not the target of a BIB"),
        "Expected NotSigned error, got: {}",
        e
    );
}

#[test]
fn test_encrypt_bib_directly_fails() {
    // RFC 9172 §3.8: a BCB must not target a BIB unless it shares a security
    // target.

    let (_bundle, bundle_bytes) =
        Builder::new("ipn:1.1".parse().unwrap(), "ipn:2.1".parse().unwrap())
            .with_payload(b"test payload".as_slice().into())
            .build(CreationTimestamp::now())
            .expect("Failed to build bundle");

    let sign_key: key::Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "HS256",
        "key_ops": ["sign", "verify"],
        "k": rand_k(18)
    }))
    .unwrap();

    let raw = raw_of(&bundle_bytes);
    let signer = signer::Signer::new(&raw, &bundle_bytes)
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(ScopeFlags::default()),
            "ipn:2.1".parse().unwrap(),
            &sign_key,
        )
        .map_err(|(_, e)| e)
        .expect("Failed to sign block");
    let signed_bytes = signer.rebuild().expect("Failed to rebuild signed bundle");

    let sign_keys = key::KeySet::new(vec![sign_key]);
    let (signed_bytes, parsed_signed, _bcb_ops, _bib_ops) =
        validate_with_keys(&signed_bytes, &sign_keys).expect("Failed to parse signed bundle");

    let bib_block_num = parsed_signed
        .blocks
        .get(&1)
        .and_then(|b| match b.bib {
            hardy_bpv7::block::BibCoverage::Some(n) => Some(n),
            _ => None,
        })
        .expect("BIB not found on payload block");

    let enc_key: key::Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "A128KW",
        "enc": "A128GCM",
        "key_ops": ["encrypt", "decrypt", "wrapKey", "unwrapKey"],
        "k": rand_k(16)
    }))
    .unwrap();

    let raw = raw_of(&signed_bytes);
    let result = encryptor::Encryptor::new(&raw, &signed_bytes).encrypt_block(
        bib_block_num,
        encryptor::Context::AES_GCM(ScopeFlags::default()),
        "ipn:2.1".parse().unwrap(),
        &enc_key,
    );

    assert!(matches!(
        result,
        Err((_, encryptor::Error::InvalidTarget(n))) if n == bib_block_num
    ));
}

#[test]
fn test_sign_primary_block_with_crc() {
    // RFC 9171 §4.3.1 allows both a CRC and a BIB on the primary block.

    let (bundle, bundle_bytes) =
        Builder::new("ipn:1.1".parse().unwrap(), "ipn:2.1".parse().unwrap())
            .with_payload(b"test payload".as_slice().into())
            .build(CreationTimestamp::now())
            .expect("Failed to build bundle");

    let primary = bundle.blocks.get(&0).expect("Primary block missing");
    assert!(
        !matches!(primary.crc_type, hardy_bpv7::crc::CrcType::None),
        "Primary block should have a CRC"
    );

    let sign_key: key::Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "HS256",
        "key_ops": ["sign", "verify"],
        "k": rand_k(18)
    }))
    .unwrap();

    let raw = raw_of(&bundle_bytes);
    let signer = signer::Signer::new(&raw, &bundle_bytes)
        .sign_block(
            0, // Sign the primary block
            signer::Context::HMAC_SHA2(ScopeFlags::default()),
            "ipn:2.1".parse().unwrap(),
            &sign_key,
        )
        .map_err(|(_, e)| e)
        .expect("Failed to sign primary block");

    let signed_bytes = signer
        .rebuild()
        .expect("Failed to rebuild bundle after signing primary block");

    let keys = key::KeySet::new(vec![sign_key]);
    let (signed_bytes, parsed, bcb_ops, bib_ops) =
        validate_with_keys(&signed_bytes, &keys).expect("Failed to parse signed bundle");

    let bib_count = count_blocks_of_type(&parsed, Type::BlockIntegrity);
    assert_eq!(
        bib_count, 1,
        "Should have 1 BIB after signing primary block"
    );

    // RFC 9173 §3.8.1: signing removes the target's CRC, the primary's
    // included.
    let signed_primary = parsed.blocks.get(&0).expect("Primary block missing");
    assert!(
        matches!(signed_primary.crc_type, hardy_bpv7::crc::CrcType::None),
        "Primary block CRC must be removed by signing (RFC 9173 §3.8.1)"
    );

    verify_block(0, &parsed.blocks, &signed_bytes, &bcb_ops, &bib_ops, &keys)
        .expect("Failed to verify signature on primary block");
}

#[test]
fn test_sign_primary_block_with_crc_no_scope_flags() {
    let (_bundle, bundle_bytes) =
        Builder::new("ipn:1.1".parse().unwrap(), "ipn:2.1".parse().unwrap())
            .with_payload(b"test payload".as_slice().into())
            .build(CreationTimestamp::now())
            .expect("Failed to build bundle");

    let sign_key: key::Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "HS256",
        "key_ops": ["sign", "verify"],
        "k": rand_k(18)
    }))
    .unwrap();

    let raw = raw_of(&bundle_bytes);
    let signer = signer::Signer::new(&raw, &bundle_bytes)
        .sign_block(
            0,
            signer::Context::HMAC_SHA2(ScopeFlags::NONE),
            "ipn:2.1".parse().unwrap(),
            &sign_key,
        )
        .map_err(|(_, e)| e)
        .expect("Failed to sign primary block with NONE flags");

    let signed_bytes = signer
        .rebuild()
        .expect("Failed to rebuild bundle after signing primary block with NONE flags");

    let keys = key::KeySet::new(vec![sign_key]);
    let (signed_bytes, parsed, bcb_ops, bib_ops) =
        validate_with_keys(&signed_bytes, &keys).expect("Failed to parse signed bundle");

    verify_block(0, &parsed.blocks, &signed_bytes, &bcb_ops, &bib_ops, &keys)
        .expect("Failed to verify signature on primary block with NONE flags");
}

#[test]
fn test_sign_removes_crc_from_target_block() {
    let (bundle, bundle_bytes) =
        Builder::new("ipn:1.1".parse().unwrap(), "ipn:2.1".parse().unwrap())
            .with_payload(b"test payload".as_slice().into())
            .build(CreationTimestamp::now())
            .expect("Failed to build bundle");

    let payload_block = bundle.blocks.get(&1).expect("Payload block missing");
    assert!(
        !matches!(payload_block.crc_type, hardy_bpv7::crc::CrcType::None),
        "Payload block should have a CRC before signing"
    );

    let sign_key: key::Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "HS256",
        "key_ops": ["sign", "verify"],
        "k": rand_k(18)
    }))
    .unwrap();

    let raw = raw_of(&bundle_bytes);
    let signer = signer::Signer::new(&raw, &bundle_bytes)
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(ScopeFlags::default()),
            "ipn:2.1".parse().unwrap(),
            &sign_key,
        )
        .map_err(|(_, e)| e)
        .expect("Failed to sign payload block");

    let signed_bytes = signer
        .rebuild()
        .expect("Failed to rebuild bundle after signing");

    let keys = key::KeySet::new(vec![sign_key]);
    let (signed_bytes, parsed, bcb_ops, bib_ops) =
        validate_with_keys(&signed_bytes, &keys).expect("Failed to parse signed bundle");

    let signed_payload = parsed.blocks.get(&1).expect("Payload block missing");
    assert!(
        matches!(signed_payload.crc_type, hardy_bpv7::crc::CrcType::None),
        "Payload block CRC type should be None after signing, got {:?}",
        signed_payload.crc_type
    );

    verify_block(1, &parsed.blocks, &signed_bytes, &bcb_ops, &bib_ops, &keys)
        .expect("Failed to verify signature on payload block");

    // 0x85: five elements, so no CRC value survives.
    let payload_extent = signed_payload.extent.start as usize..signed_payload.extent.end as usize;
    let payload_cbor = &signed_bytes[payload_extent];

    assert_eq!(
        payload_cbor[0], 0x85,
        "Payload block CBOR should be array of 5 elements (0x85), got 0x{:02x}",
        payload_cbor[0]
    );
}

// RFC 9173 §3.3.3 and §4.3.4 name exactly three bits.
#[test]
fn scope_flags_name_exactly_the_rfc_bits() {
    let named = [
        (
            0,
            ScopeFlags {
                include_primary_block: true,
                ..ScopeFlags::NONE
            },
        ),
        (
            1,
            ScopeFlags {
                include_target_header: true,
                ..ScopeFlags::NONE
            },
        ),
        (
            2,
            ScopeFlags {
                include_security_header: true,
                ..ScopeFlags::NONE
            },
        ),
    ];
    for bit in 0..64 {
        let value = 1u64 << bit;
        let decoded = ScopeFlags::from(value);
        assert!(
            decoded.is_canonical(),
            "bit {bit}: a decoded value is canonical"
        );
        let named_flags = named
            .iter()
            .find(|(named_bit, _)| *named_bit == bit)
            .map(|(_, flags)| flags.clone());
        let expected = named_flags.clone().unwrap_or(ScopeFlags {
            unrecognised: value,
            ..ScopeFlags::NONE
        });
        // Both canonical, so equal encodings mean equal fields.
        assert_eq!(
            decoded, expected,
            "bit {bit}: decodes to the field RFC 9173 names, or as unrecognised"
        );
        assert_eq!(u64::from(&decoded), value, "bit {bit} round-trips");
        let alias = ScopeFlags {
            unrecognised: value,
            ..ScopeFlags::NONE
        };
        assert_eq!(
            u64::from(&alias),
            value,
            "bit {bit}: an alias encodes as its bit"
        );
        assert_eq!(
            alias.is_canonical(),
            named_flags.is_none(),
            "bit {bit}: an alias of a named bit is not canonical"
        );
        let folded = alias.clone().canonicalize();
        assert!(folded.is_canonical(), "bit {bit}: the alias folds");
        assert_eq!(
            folded, decoded,
            "bit {bit}: the alias folds to the decoded value"
        );
        assert_eq!(alias, decoded, "bit {bit}: an alias equals what it encodes");
    }
}

// Folds to a primary-only scope, not the default, so the operation emits it
// as its parameter.
fn primary_scope_alias() -> ScopeFlags {
    ScopeFlags {
        unrecognised: 1 << 0,
        ..ScopeFlags::NONE
    }
}

fn primary_scope() -> ScopeFlags {
    ScopeFlags {
        include_primary_block: true,
        ..ScopeFlags::NONE
    }
}

#[test]
fn signing_canonicalizes_an_alias_scope_bit() {
    let (_bundle, bundle_bytes) =
        Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
            .with_payload(b"aliased scope".as_slice().into())
            .build(CreationTimestamp::now())
            .unwrap();
    let sign_key: key::Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "HS256",
        "key_ops": ["sign", "verify"],
        "k": rand_k(18)
    }))
    .unwrap();
    let keys = key::KeySet::new(vec![sign_key.clone()]);

    let raw = raw_of(&bundle_bytes);
    let signed_bytes = signer::Signer::new(&raw, &bundle_bytes)
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(primary_scope_alias()),
            "ipn:2.1".parse().unwrap(),
            &sign_key,
        )
        .map_err(|(_, e)| e)
        .expect("signing accepts the alias scope")
        .rebuild()
        .expect("the signed bundle rebuilds");

    let (signed_bytes, parsed, bcb_ops, bib_ops) =
        validate_with_keys(&signed_bytes, &keys).expect("the signed bundle verifies at parse");
    let bib::Operation::HMAC_SHA2(op) = &bib_ops
        .values()
        .next()
        .expect("the bundle carries one BIB")
        .operations()[&1]
    else {
        panic!("the BIB is BIB-HMAC-SHA2");
    };
    assert_eq!(op.parameters.flags, primary_scope());
    assert!(
        verify_block(1, &parsed.blocks, &signed_bytes, &bcb_ops, &bib_ops, &keys)
            .expect("the BIB verifies under the scope the parameter states"),
        "a BIB covers the payload"
    );
}

#[test]
fn encryption_canonicalizes_an_alias_scope_bit() {
    let plaintext = b"aliased scope";
    let (_bundle, bundle_bytes) =
        Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
            .with_payload(plaintext.as_slice().into())
            .build(CreationTimestamp::now())
            .unwrap();
    let enc_key: key::Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "A128KW",
        "enc": "A128GCM",
        "key_ops": ["encrypt", "decrypt", "wrapKey", "unwrapKey"],
        "k": rand_k(16)
    }))
    .unwrap();
    let keys = key::KeySet::new(vec![enc_key.clone()]);

    let raw = raw_of(&bundle_bytes);
    let encrypted_bytes = encryptor::Encryptor::new(&raw, &bundle_bytes)
        .encrypt_block(
            1,
            encryptor::Context::AES_GCM(primary_scope_alias()),
            "ipn:2.1".parse().unwrap(),
            &enc_key,
        )
        .map_err(|(_, e)| e)
        .expect("encryption accepts the alias scope")
        .rebuild()
        .expect("the encrypted bundle rebuilds");

    let (encrypted_bytes, parsed, bcb_ops, _bib_ops) =
        validate_with_keys(&encrypted_bytes, &keys).expect("the encrypted bundle parses");
    let bcb::Operation::AES_GCM(op) = &bcb_ops
        .values()
        .next()
        .expect("the bundle carries one BCB")
        .operations()[&1]
    else {
        panic!("the BCB is BCB-AES-GCM");
    };
    assert_eq!(op.parameters.flags, primary_scope());
    let decrypted = block_data(1, &parsed.blocks, &encrypted_bytes, &bcb_ops, &keys)
        .expect("the payload decrypts under the scope the parameter states");
    assert_eq!(decrypted.as_ref(), plaintext);
}

// Scope equality compares the encoding, so the two scopes are one context.
#[test]
fn aliased_and_canonical_scopes_share_one_bib() {
    let (_bundle, bundle_bytes) =
        Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
            .add_extension_block(Type::Unrecognised(200))
            .unwrap()
            .build(b"ext-data".as_slice().into())
            .with_payload(b"aliased scope".as_slice().into())
            .build(CreationTimestamp::now())
            .unwrap();
    let sign_key: key::Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "HS256",
        "key_ops": ["sign", "verify"],
        "k": rand_k(18)
    }))
    .unwrap();
    let keys = key::KeySet::new(vec![sign_key.clone()]);

    let raw = raw_of(&bundle_bytes);
    let ext = *raw
        .blocks
        .iter()
        .find(|(_, b)| b.block_type == Type::Unrecognised(200))
        .expect("the extension block is present")
        .0;
    let signed_bytes = signer::Signer::new(&raw, &bundle_bytes)
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(primary_scope_alias()),
            "ipn:2.1".parse().unwrap(),
            &sign_key,
        )
        .map_err(|(_, e)| e)
        .expect("signing accepts the alias scope")
        .sign_block(
            ext,
            signer::Context::HMAC_SHA2(primary_scope()),
            "ipn:2.1".parse().unwrap(),
            &sign_key,
        )
        .map_err(|(_, e)| e)
        .expect("signing accepts the canonical scope")
        .rebuild()
        .expect("the signed bundle rebuilds");

    let (_, _, _, bib_ops) =
        validate_with_keys(&signed_bytes, &keys).expect("the signed bundle verifies at parse");
    assert_eq!(bib_ops.len(), 1, "one BIB for the one scope");
    assert_eq!(bib_ops.values().next().unwrap().operations().len(), 2);
}

// Generated, as its value is immaterial.
fn hs256_key() -> key::Key {
    serde_json::from_value(serde_json::json!({
        "kty": "oct",
        "alg": "HS256",
        "key_ops": ["sign", "verify"],
        "k": rand_k(32)
    }))
    .unwrap()
}

// The session repeats so that both group orders occur (64 draws).
#[test]
fn two_groups_signing_a_crc_primary_verify_in_either_order() {
    let (_, bundle_bytes) = Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
        .with_payload(b"two groups".as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap();
    let raw = raw_of(&bundle_bytes);
    assert!(
        !matches!(raw.primary.crc_type, hardy_bpv7::crc::CrcType::None),
        "precondition: the primary carries a CRC"
    );
    let sign_key = hs256_key();
    let keys = key::KeySet::new(vec![sign_key.clone()]);

    for _ in 0..64 {
        let signed_bytes = signer::Signer::new(&raw, &bundle_bytes)
            .sign_block(
                0,
                signer::Context::HMAC_SHA2(ScopeFlags::default()),
                "ipn:2.1".parse().unwrap(),
                &sign_key,
            )
            .map_err(|(_, e)| e)
            .expect("sign the primary")
            .sign_block(
                1,
                signer::Context::HMAC_SHA2(ScopeFlags::default()),
                "ipn:3.1".parse().unwrap(),
                &sign_key,
            )
            .map_err(|(_, e)| e)
            .expect("sign the payload")
            .rebuild()
            .expect("rebuild the signed bundle");
        let (signed_bytes, parsed, bcb_ops, bib_ops) =
            validate_with_keys(&signed_bytes, &keys).expect("the signed bundle validates");
        assert_eq!(count_blocks_of_type(&parsed, Type::BlockIntegrity), 2);
        for target in [0, 1] {
            verify_block(
                target,
                &parsed.blocks,
                &signed_bytes,
                &bcb_ops,
                &bib_ops,
                &keys,
            )
            .expect("each group's signature verifies");
        }
    }
}

// RFC 9173 §3.8.1: signing a CRC primary removes the CRC, which an
// operation scoping the primary forbids.
#[test]
fn signing_a_crc_primary_refused_over_a_primary_scoped_operation() {
    let (_, bundle_bytes) = Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
        .with_payload(b"later primary".as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap();
    let raw = raw_of(&bundle_bytes);
    let sign_key = hs256_key();
    let sign_payload = |scope: ScopeFlags| {
        let bytes = signer::Signer::new(&raw, &bundle_bytes)
            .sign_block(
                1,
                signer::Context::HMAC_SHA2(scope),
                "ipn:3.1".parse().unwrap(),
                &sign_key,
            )
            .map_err(|(_, e)| e)
            .expect("sign the payload")
            .rebuild()
            .expect("rebuild the signed bundle");
        (raw_of(&bytes), bytes)
    };
    let sign_primary = |bundle: &Bundle, bytes: &[u8]| {
        signer::Signer::new(bundle, bytes)
            .sign_block(
                0,
                signer::Context::HMAC_SHA2(ScopeFlags::default()),
                "ipn:2.1".parse().unwrap(),
                &sign_key,
            )
            .map(|signer| signer.rebuild().expect("rebuild the signed bundle"))
            .map_err(|(_, e)| e)
    };

    let (signed, signed_bytes) = sign_payload(ScopeFlags::default());
    let hardy_bpv7::block::BibCoverage::Some(payload_bib) = signed.blocks[&1].bib else {
        panic!("the payload is signed");
    };
    assert!(matches!(
        sign_primary(&signed, &signed_bytes),
        Err(signer::Error::Editor(editor::Error::PrimaryInSecurityScope(n))) if n == payload_bib
    ));

    let (signed, signed_bytes) = sign_payload(ScopeFlags {
        include_primary_block: false,
        ..ScopeFlags::default()
    });
    let both = sign_primary(&signed, &signed_bytes).expect("the primary is signed");
    let keys = key::KeySet::new(vec![sign_key.clone()]);
    let (both, parsed, bcb_ops, bib_ops) =
        validate_with_keys(&both, &keys).expect("the signed bundle validates");
    for target in [0, 1] {
        verify_block(target, &parsed.blocks, &both, &bcb_ops, &bib_ops, &keys)
            .expect("each signature verifies");
    }
}

#[test]
fn signing_a_target_twice_in_one_session_is_refused() {
    let (_, bundle_bytes) = Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
        .with_payload(b"twice".as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap();
    let raw = raw_of(&bundle_bytes);
    let sign_key = hs256_key();
    let result = signer::Signer::new(&raw, &bundle_bytes)
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(ScopeFlags::default()),
            "ipn:2.1".parse().unwrap(),
            &sign_key,
        )
        .map_err(|(_, e)| e)
        .expect("sign the payload")
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(ScopeFlags::default()),
            "ipn:3.1".parse().unwrap(),
            &sign_key,
        );
    assert!(matches!(result, Err((_, signer::Error::AlreadySigned(1)))));
}

// RFC 9173 §3.8.2: one wrapped CEK keys every target; the scope leaves the
// security header out so the targets share.
#[test]
fn a_key_wrapped_multi_target_bib_verifies_every_target() {
    let (_, bundle_bytes) = Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
        .add_extension_block(Type::Unrecognised(200))
        .unwrap()
        .build(b"ext-data".as_slice().into())
        .with_payload(b"wrapped".as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap();
    let raw = raw_of(&bundle_bytes);
    let ext = *raw
        .blocks
        .iter()
        .find(|(_, b)| b.block_type == Type::Unrecognised(200))
        .expect("the extension block is present")
        .0;
    let kek: key::Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "HS256+A128KW",
        "key_ops": ["sign", "verify", "wrapKey", "unwrapKey"],
        "k": rand_k(16)
    }))
    .unwrap();

    let signed_bytes = signer::Signer::new(&raw, &bundle_bytes)
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(shareable_scope()),
            "ipn:2.1".parse().unwrap(),
            &kek,
        )
        .map_err(|(_, e)| e)
        .expect("sign the payload")
        .sign_block(
            ext,
            signer::Context::HMAC_SHA2(shareable_scope()),
            "ipn:2.1".parse().unwrap(),
            &kek,
        )
        .map_err(|(_, e)| e)
        .expect("sign the extension block")
        .rebuild()
        .expect("rebuild the signed bundle");
    let keys = key::KeySet::new(vec![kek]);
    let (signed_bytes, parsed, bcb_ops, bib_ops) =
        validate_with_keys(&signed_bytes, &keys).expect("the signed bundle validates");
    assert_eq!(count_blocks_of_type(&parsed, Type::BlockIntegrity), 1);
    for target in [1, ext] {
        verify_block(
            target,
            &parsed.blocks,
            &signed_bytes,
            &bcb_ops,
            &bib_ops,
            &keys,
        )
        .expect("each target verifies under the one wrapped key");
    }
}

// RFC 9172 erratum 8723: no security header, so targets share.
fn shareable_scope() -> ScopeFlags {
    ScopeFlags {
        include_security_header: false,
        ..ScopeFlags::default()
    }
}

fn sign_payload_and_extension(
    scope: ScopeFlags,
    first: &key::Key,
    second: &key::Key,
) -> (Box<[u8]>, u64) {
    let (_, bundle_bytes) = Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
        .add_extension_block(Type::Unrecognised(200))
        .unwrap()
        .build(b"ext-data".as_slice().into())
        .with_payload(b"two targets".as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap();
    let raw = raw_of(&bundle_bytes);
    let ext = *raw
        .blocks
        .iter()
        .find(|(_, b)| b.block_type == Type::Unrecognised(200))
        .expect("the extension block is present")
        .0;
    let signed_bytes = signer::Signer::new(&raw, &bundle_bytes)
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(scope.clone()),
            "ipn:2.1".parse().unwrap(),
            first,
        )
        .map_err(|(_, e)| e)
        .expect("sign the payload")
        .sign_block(
            ext,
            signer::Context::HMAC_SHA2(scope),
            "ipn:2.1".parse().unwrap(),
            second,
        )
        .map_err(|(_, e)| e)
        .expect("sign the extension block")
        .rebuild()
        .expect("rebuild the signed bundle");
    (signed_bytes, ext)
}

// RFC 9172 erratum 8723.
#[test]
fn a_security_header_scope_signs_each_target_alone() {
    let key = hs256_key();
    let (signed_bytes, ext) = sign_payload_and_extension(ScopeFlags::default(), &key, &key);
    let keys = key::KeySet::new(vec![key]);
    let (signed_bytes, parsed, bcb_ops, bib_ops) =
        validate_with_keys(&signed_bytes, &keys).expect("the signed bundle validates");
    assert_eq!(count_blocks_of_type(&parsed, Type::BlockIntegrity), 2);
    for target in [1, ext] {
        verify_block(
            target,
            &parsed.blocks,
            &signed_bytes,
            &bcb_ops,
            &bib_ops,
            &keys,
        )
        .expect("each target verifies");
    }
}

// Different keys mean different security acceptors (RFC 9172 §3.3).
#[test]
fn targets_under_different_keys_get_separate_bibs() {
    let (first, second) = (hs256_key(), hs256_key());
    let (signed_bytes, ext) = sign_payload_and_extension(shareable_scope(), &first, &second);
    let no_keys = key::KeySet::new(Vec::new());
    let (signed_bytes, parsed, bcb_ops, bib_ops) =
        validate_with_keys(&signed_bytes, &no_keys).expect("the signed bundle parses");
    assert_eq!(count_blocks_of_type(&parsed, Type::BlockIntegrity), 2);
    for (target, key) in [(1, first), (ext, second)] {
        let keys = key::KeySet::new(vec![key]);
        assert!(
            verify_block(
                target,
                &parsed.blocks,
                &signed_bytes,
                &bcb_ops,
                &bib_ops,
                &keys,
            )
            .expect("each target verifies under its own key"),
            "target {target} carries a BIB"
        );
    }
}

// RFC 9172 §3.9: the BIB over the Bundle Age also covers the primary,
// which no BCB can target.
#[test]
fn encrypting_under_a_bib_that_covers_the_primary_is_refused() {
    let raw = raw_of(&APPENDIX_A_3);
    let BibCoverage::Some(bib) = raw.blocks[&2].bib else {
        panic!("the Bundle Age block is signed");
    };
    assert!(
        matches!(raw.blocks[&0].bib, BibCoverage::Some(n) if n == bib),
        "precondition: one BIB covers the primary and the Bundle Age block"
    );
    let enc_key: key::Key = serde_json::from_value(serde_json::json!({
        "kty": "oct",
        "alg": "dir",
        "enc": "A128GCM",
        "key_ops": ["encrypt", "decrypt"],
        "k": rand_k(16)
    }))
    .unwrap();
    let result = encryptor::Encryptor::new(&raw, &APPENDIX_A_3).encrypt_block(
        2,
        encryptor::Context::AES_GCM(ScopeFlags::default()),
        "ipn:2.1".parse().unwrap(),
        &enc_key,
    );
    assert!(matches!(
        result,
        Err((_, encryptor::Error::BibCoversPrimary(n))) if n == bib
    ));
}
