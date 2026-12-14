use core::time::Duration;
use std::{
    collections::{HashMap, HashSet},
    iter::once,
};

use aes_kw::{IV_LEN, KeyInit, KwAes128};
use bytes::Bytes;
use hardy_bpv7::{
    Bundle,
    block::{BibCoverage, Block, Flags, Type},
    bpsec::{
        self, Decrypted, SecurityService, bcb, bib,
        checks::Checked,
        edit::BPSecEditor,
        encryptor::{self, Encryptor},
        key::{self, Key, KeySet, KeySource},
        rfc9173::{AesVariant, BcbAesGcm, BibHmacSha2, ScopeFlags, ShaVariant},
        signer::{self, Signer},
    },
    builder::{self, Builder},
    crc::CrcType,
    creation_timestamp::CreationTimestamp,
    editor::{self, Chunk, Editor},
    eid::Eid,
    parse::{self, parse},
    reader::PlainReader,
};
// The CBOR byte-string wrapper is aliased beside `bytes::Bytes`.
use hardy_cbor::encode::{Bytes as CborBytes, Encoder};
use serde_json::{from_value, json};
use zeroize::Zeroizing;

mod common;
use self::common::{
    accept_all, direct_enc_key, enc_key, make_block, rand_k, verify_all_bibs, verify_as_receiver,
    with_block_crc32c,
};
// Helper function to count blocks of a specific type
fn count_blocks_of_type(bundle: &Bundle, block_type: Type) -> usize {
    bundle
        .blocks
        .values()
        .filter(|b| b.block_type == block_type)
        .count()
}

// Signer/Encryptor take a `&Bundle`; re-parse the bytes structurally to
// get one. The bundle and bytes are produced together by Builder, so this
// is a pure type-shape conversion.
fn raw_of(bytes: &[u8]) -> Bundle {
    parse::parse(::bytes::Bytes::copy_from_slice(bytes))
        .expect("parse")
        .bundle
}

// === Local keyed-validation helpers =================================
//
// An explicit composition of the per-section bpv7 helpers — same shape as
// bpv7-tools' `cmd::parse_with_keys` / `block_data` / `verify_block`, kept
// local to this test.

// Runs §A and the keyed checks, then verifies every BIB over the bundle as its
// destination reads it, returning the structural parse's parts. A missing BIB
// key is soft.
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
    let mut parsed = parse(Bytes::copy_from_slice(data))?;

    // The parser's classification (§A) decides the bundle's deletion.
    if let Some(error) = parsed.classification.delete_bundle.take() {
        return Err(error);
    }

    // The helper is not a Verifier, so a failed decryption or integrity check
    // is rejected.
    let facts = verify_as_receiver(&mut parsed, keys, &HashSet::new())?;
    let failed = |service| facts.targets_of(service, Checked::Failed).next().is_some();
    if failed(SecurityService::Confidentiality) {
        return Err(bpsec::Error::DecryptionFailed.into());
    }
    if failed(SecurityService::Integrity) {
        return Err(bpsec::Error::IntegrityCheckFailed.into());
    }

    // Every BIB, an encrypted one included, is verified over the plaintext.
    let copy = accept_all(&parsed, keys).map_err(|e| match e {
        editor::Error::Bpsec(e) => e.into(),
        editor::Error::Builder(builder::Error::InternalError(e)) => e,
        e => panic!("removing the encryption failed outside BPSec: {e}"),
    })?;
    verify_all_bibs(&copy.data, keys)?;

    Ok((parsed.data, parsed.bundle, parsed.bcbs, parsed.bibs))
}

// Returns `Ok(true)` for a verified BIB-covered block, `Ok(false)` for one
// with no BIB, and an error otherwise, `NoKey` included. `DecryptingReader`
// decrypts a BCB-encrypted target (RFC 9172 §3.10 sign-before-encrypt).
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
        // Every BIB the keys decrypt is plaintext by here, so a coverage
        // still unresolved is a BIB the keys cannot decrypt.
        hardy_bpv7::block::BibCoverage::Maybe => {
            return Err(hardy_bpv7::Error::InvalidBPSec(bpsec::Error::NoKey));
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
            source: opset.source(),
            target: block_number,
            security_block: bib_block_number,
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
    // RFC 9173 Appendix A.1.4's final bundle with the Bundle Age block RFC 9173
    // erratum 9291 adds (RFC 9171 §4.4.2), which no result covers, so every
    // result is the RFC's. Its primary has no CRC; the BPA checks that in its
    // admission checks.
    let data = hex_literal::hex!(
        "9f88070000820282010282028202018202820201820018281a000f4240850b0200
                005856810101018202820201828201078203008181820158403bdc69b3a34a2b5d3a
                8554368bd1e808f606219d2a10a846eae3886ae4ecc83c4ee550fdfb1cc636b904e2
                f1a73e303dcd4b6ccece003e95e8164dcc89a156e185070300004319012c85010100
                005823526561647920746f2067656e657261746520612033322d6279746520706179
                6c6f6164ff"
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
    // RFC 9173 Appendix A.2.4's final bundle with the Bundle Age block RFC 9173
    // erratum 9291 adds (RFC 9171 §4.4.2), which no result covers, so every
    // result is the RFC's. Its primary has no CRC; the BPA checks that in its
    // admission checks.
    let data = hex_literal::hex!(
        "9f88070000820282010282028202018202820201820018281a000f4240850c0201
                0058508101020182028202018482014c5477656c7665313231323132820201820358
                1869c411276fecddc4780df42c8a2af89296fabf34d7fae7008204008181820150ef
                a4b5ac0108e3816c5606479801bc0485070300004319012c850101000058233a09c1
                e63fe23a7f66a59c7303837241e070b02619fc59c5214a22f08cd70795e73e9aff"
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

// The payload's decrypt stage, begun on the headers alone and fed the payload
// in runs, recovers RFC 9173's plaintext from Appendix A.2's and A.4's bundles,
// each with the Bundle Age block RFC 9173 erratum 9291 adds.
#[test]
fn rfc9173_payloads_decrypt_as_they_stream() {
    // RFC 9173 Appendix A.1.1.2: "Ready to generate a 32-byte payload".
    const PLAINTEXT: &[u8] = b"Ready to generate a 32-byte payload";
    let a2 = hex_literal::hex!(
        "9f88070000820282010282028202018202820201820018281a000f4240850c0201
                0058508101020182028202018482014c5477656c7665313231323132820201820358
                1869c411276fecddc4780df42c8a2af89296fabf34d7fae7008204008181820150ef
                a4b5ac0108e3816c5606479801bc0485070300004319012c850101000058233a09c1
                e63fe23a7f66a59c7303837241e070b02619fc59c5214a22f08cd70795e73e9aff"
    );
    let a2_keys: KeySet = from_value(json!({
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
    let a4 = hex_literal::hex!(
        "9f88070000820282010282028202018202820201820018281a000f4240850b0300
                005846438ed6208eb1c1ffb94d952175167df0902902064a2983910c4fb2340790bf
                420a7d1921d5bf7c4721e02ab87a93ab1e0b75cf62e4948727c8b5dae46ed2af0543
                9b88029191850c0201005849820301020182028202018382014c5477656c76653132
                313231328202038204078281820150220ffc45c8a901999ecc60991dd78b29818201
                50d2c51cb2481792dae8b21d848cede99b85070400004319012c8501010000582390
                eab6457593379298a8724e16e61f837488e127212b59ac91f8a86287b7d07630a122
                ff"
    );
    let a4_keys: KeySet = from_value(json!({
        "keys": [{
            "kid": "ipn:2.1",
            "kty": "oct",
            "enc": "A256GCM",
            "key_ops": ["decrypt"],
            "k": "cXdlcnR5dWlvcGFzZGZnaHF3ZXJ0eXVpb3Bhc2RmZ2g"
        }]
    }))
    .unwrap();

    for (name, data, keys) in [("A.2", &a2[..], a2_keys), ("A.4", &a4[..], a4_keys)] {
        let parsed = parse(Bytes::copy_from_slice(data)).unwrap();
        let payload = parsed.bundle.blocks[&1].payload_range();
        let headers = &data[..usize::try_from(payload.start).unwrap()];
        let ciphertext =
            &data[usize::try_from(payload.start).unwrap()..usize::try_from(payload.end).unwrap()];

        let bcb = parsed.bundle.blocks[&1]
            .bcb
            .expect("a BCB covers the payload");
        let ops = &parsed.bcbs[&bcb];
        let mut decryptor = ops.operations()[&1]
            .begin_decrypt(
                &keys,
                &bcb::OperationArgs {
                    source: ops.source(),
                    target: 1,
                    security_block: bcb,
                    blocks: &PlainReader {
                        blocks: &parsed.bundle.blocks,
                        source_data: headers,
                    },
                },
                ciphertext.len() as u64,
            )
            .unwrap_or_else(|e| panic!("{name}: the decryption begins: {e}"));
        assert_eq!(decryptor.plaintext_len(), PLAINTEXT.len() as u64, "{name}");
        for run in ciphertext.chunks(7) {
            decryptor.update(run);
        }
        let plaintext = decryptor
            .finish()
            .unwrap_or_else(|e| panic!("{name}: the payload decrypts: {e}"));
        assert_eq!(plaintext.as_ref(), PLAINTEXT, "{name}");
    }
}

// The final bundle of RFC 9173 Appendix A.3: a BCB over the payload, and a
// BIB over the primary block (0) and the Bundle Age block (2).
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
    // RFC 9173 Appendix A.4.5's final bundle with the Bundle Age block RFC 9173
    // erratum 9291 adds (RFC 9171 §4.4.2), which no result covers, so every
    // result is the RFC's. Its primary has no CRC; the BPA checks that in its
    // admission checks.
    let data = hex_literal::hex!(
        "9f88070000820282010282028202018202820201820018281a000f4240850b0300
                005846438ed6208eb1c1ffb94d952175167df0902902064a2983910c4fb2340790bf
                420a7d1921d5bf7c4721e02ab87a93ab1e0b75cf62e4948727c8b5dae46ed2af0543
                9b88029191850c0201005849820301020182028202018382014c5477656c76653132
                313231328202038204078281820150220ffc45c8a901999ecc60991dd78b29818201
                50d2c51cb2481792dae8b21d848cede99b85070400004319012c8501010000582390
                eab6457593379298a8724e16e61f837488e127212b59ac91f8a86287b7d07630a122
                ff"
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

    let (data, raw, bcb_ops, _) = validate_with_keys(&data, &keys).unwrap();
    block_data(1, &raw.blocks, &data, &bcb_ops, &keys).expect("Failed to decrypt");
    // The payload's BIB is encrypted: it is verified as the destination
    // reads it.
    let copy = accept_all(&parse(data).unwrap(), &keys).unwrap();
    verify_block(
        1,
        &copy.bundle.blocks,
        &copy.data,
        &copy.bcbs,
        &copy.bibs,
        &keys,
    )
    .expect("Failed to verify");
}

// LLR 2.2.4, 2.2.7: Wrapped Key Unwrap
#[test]
fn test_wrapped_key_sign_and_verify() {
    // Use A128KW key-wrapping with HS256 HMAC — the sign operation generates
    // a random CEK, wraps it with the KEK, and includes the wrapped CEK in
    // the BIB parameters. Verification unwraps the CEK and uses it to verify.

    let (_bundle, bundle_bytes) =
        Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
            .with_payload(b"key-wrap test".as_slice().into())
            .build(CreationTimestamp::now())
            .unwrap();

    // Key with A128KW wrapping + HS256 HMAC
    let kek: key::Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "HS256+A128KW",
        "key_ops": ["sign", "verify", "wrapKey", "unwrapKey"],
        "k": rand_k(16)
    }))
    .unwrap();
    let keys = key::KeySet::new(vec![kek.clone()]);

    // Sign with key wrapping
    let raw = raw_of(&bundle_bytes);
    let mut signer = Signer::new(&raw, &bundle_bytes);
    signer
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(BibHmacSha2::wrapped(&kek)),
            "ipn:2.1".parse().unwrap(),
        )
        .expect("Failed to sign with key wrapping");
    let signed_bytes = signer.rebuild().expect("Failed to rebuild");

    // Verify — this unwraps the CEK from the BIB parameters
    let (signed_bytes, parsed, bcb_ops, bib_ops) =
        validate_with_keys(&signed_bytes, &keys).expect("Failed to parse signed bundle");
    verify_block(1, &parsed.blocks, &signed_bytes, &bcb_ops, &bib_ops, &keys)
        .expect("Key-wrap verification should succeed");
}

// LLR 2.2.4, 2.2.7: Wrapped Key Unwrap Failure
#[test]
fn test_wrapped_key_wrong_kek() {
    // Sign with one KEK, attempt to verify with a different KEK — unwrap should fail

    let (_bundle, bundle_bytes) =
        Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
            .with_payload(b"key-wrap fail test".as_slice().into())
            .build(CreationTimestamp::now())
            .unwrap();

    // Two distinct KEKs: signing uses one, verification the other.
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

    // Sign with the correct KEK
    let raw = raw_of(&bundle_bytes);
    let mut signer = Signer::new(&raw, &bundle_bytes);
    signer
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(BibHmacSha2::wrapped(&sign_kek)),
            "ipn:2.1".parse().unwrap(),
        )
        .expect("Failed to sign");
    let signed_bytes = signer.rebuild().expect("Failed to rebuild");

    // Verify with a DIFFERENT KEK — unwrap should fail
    let wrong_kek: key::Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "HS256+A128KW",
        "key_ops": ["verify", "unwrapKey"],
        "k": wrong_k
    }))
    .unwrap();
    let wrong_keys = key::KeySet::new(vec![wrong_kek]);

    // The wrapped key does not unwrap under the wrong KEK: a failed
    // integrity check, not a missing key.
    let error = validate_with_keys(&signed_bytes, &wrong_keys).err();
    assert!(
        matches!(
            error,
            Some(hardy_bpv7::Error::InvalidBPSec(
                bpsec::Error::IntegrityCheckFailed
            ))
        ),
        "{error:?}"
    );
}

// Signs a bundle's payload under `context`, then asks `require_key` and
// `verify` whether `keys` serves the BIB.
fn bib_key_verdicts(
    context: BibHmacSha2<'_>,
    keys: &dyn KeySource,
) -> (Result<(), bpsec::Error>, Result<(), bpsec::Error>) {
    let (_, bundle_bytes) = Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
        .with_payload(b"key acceptance".as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap();
    let raw = raw_of(&bundle_bytes);
    let mut signer = Signer::new(&raw, &bundle_bytes);
    signer
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(context),
            "ipn:2.1".parse().unwrap(),
        )
        .expect("the payload signs");
    let signed = signer.rebuild().expect("the signed bundle rebuilds");
    let parsed = parse(Bytes::copy_from_slice(&signed)).expect("parse");
    let (&bib_number, opset) = parsed.bibs.iter().next().expect("one BIB");
    let operation = &opset.operations()[&1];
    let reader = PlainReader {
        blocks: &parsed.bundle.blocks,
        source_data: &parsed.data,
    };
    (
        operation.require_key(keys, opset.source()),
        operation.verify(
            keys,
            bib::OperationArgs {
                source: opset.source(),
                target: 1,
                security_block: bib_number,
                blocks: &reader,
            },
        ),
    )
}

// Encrypts a bundle's payload under `context`, then asks `require_key` and
// `decrypt` whether `keys` serves the BCB.
fn bcb_key_verdicts(
    context: BcbAesGcm<'_>,
    keys: &dyn KeySource,
) -> (Result<(), bpsec::Error>, Result<(), bpsec::Error>) {
    let (_, bundle_bytes) = Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
        .with_payload(b"key acceptance".as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap();
    let flags = ScopeFlags {
        include_security_header: false,
        ..ScopeFlags::default()
    };
    let raw = raw_of(&bundle_bytes);
    let mut encryptor = Encryptor::new(&raw, &bundle_bytes);
    encryptor
        .encrypt_block(
            1,
            encryptor::Context::AES_GCM(context.aad_scope_flags(flags)),
            "ipn:2.1".parse().unwrap(),
        )
        .expect("the payload encrypts");
    let encrypted = encryptor.rebuild().expect("the encrypted bundle rebuilds");
    let parsed = parse(Bytes::copy_from_slice(&encrypted)).expect("parse");
    let (&bcb_number, opset) = parsed.bcbs.iter().next().expect("one BCB");
    let operation = &opset.operations()[&1];
    let reader = PlainReader {
        blocks: &parsed.bundle.blocks,
        source_data: &parsed.data,
    };
    (
        operation.require_key(keys, opset.source()),
        operation
            .decrypt(
                keys,
                bcb::OperationArgs {
                    source: opset.source(),
                    target: 1,
                    security_block: bcb_number,
                    blocks: &reader,
                },
            )
            .map(|_| ()),
    )
}

// A key held for the BIB's source that does not fit its operation is no
// key: `require_key` and verification both report `NoKey`, as they do when
// none is held, never a failed integrity check.
#[test]
fn a_bib_key_that_does_not_fit_the_operation_is_no_key() {
    let hs256 = hs256_key();
    let hs384: Key = from_value(json!({
        "kty": "oct",
        "alg": "HS384",
        "key_ops": ["sign"],
        "k": rand_k(48)
    }))
    .unwrap();
    let kek: Key = from_value(json!({
        "kty": "oct",
        "alg": "HS256+A128KW",
        "key_ops": ["sign", "wrapKey"],
        "k": rand_k(16)
    }))
    .unwrap();
    let rows = [
        (
            "an HS512 key against an HMAC 256/256 operation",
            BibHmacSha2::direct(&hs256),
            json!({
                "kty": "oct",
                "alg": "HS512",
                "key_ops": ["verify"],
                "k": rand_k(32)
            }),
        ),
        (
            "an elliptic-curve key",
            BibHmacSha2::direct(&hs256),
            json!({ "kty": "EC", "alg": "HS256", "key_ops": ["verify"] }),
        ),
        (
            "a 24-byte key-encryption key for A128KW",
            BibHmacSha2::wrapped(&kek),
            json!({
                "kty": "oct",
                "alg": "HS256+A128KW",
                "key_ops": ["verify", "unwrapKey"],
                "k": rand_k(24)
            }),
        ),
        (
            "a key with no key wrap against a wrapped key",
            BibHmacSha2::wrapped(&kek),
            json!({
                "kty": "oct",
                "alg": "HS256",
                "key_ops": ["verify", "unwrapKey"],
                "k": rand_k(16)
            }),
        ),
        (
            "an HS256+A128KW key against a direct operation",
            BibHmacSha2::direct(&hs256),
            json!({
                "kty": "oct",
                "alg": "HS256+A128KW",
                "key_ops": ["verify", "unwrapKey"],
                "k": rand_k(16)
            }),
        ),
        (
            "a bare A128KW key against a direct HMAC 384/384 operation",
            BibHmacSha2::direct(&hs384),
            json!({
                "kty": "oct",
                "alg": "A128KW",
                "key_ops": ["verify", "unwrapKey"],
                "k": rand_k(16)
            }),
        ),
    ];
    let failures: Vec<String> = rows
        .into_iter()
        .filter_map(|(case, context, held_key)| {
            let keys = KeySet::new(vec![from_value(held_key).unwrap()]);
            let verdicts = bib_key_verdicts(context, &keys);
            (!matches!(
                verdicts,
                (Err(bpsec::Error::NoKey), Err(bpsec::Error::NoKey))
            ))
            .then(|| format!("{case}: {verdicts:?}"))
        })
        .collect();
    assert!(failures.is_empty(), "{failures:#?}");
}

// A key-encryption key that fits a wrapped-key BIB, here for the 32-byte
// A256KW, unwraps its HMAC key and verifies it.
#[test]
fn a_bib_key_that_fits_the_operation_verifies() {
    let k = rand_k(32);
    let signing_key: Key = from_value(json!({
        "kty": "oct",
        "alg": "HS256+A256KW",
        "key_ops": ["sign", "wrapKey"],
        "k": k
    }))
    .unwrap();
    let held_key = from_value(json!({
        "kty": "oct",
        "alg": "HS256+A256KW",
        "key_ops": ["verify", "unwrapKey"],
        "k": k
    }))
    .unwrap();
    let verdicts = bib_key_verdicts(
        BibHmacSha2::wrapped(&signing_key),
        &KeySet::new(vec![held_key]),
    );
    assert!(matches!(verdicts, (Ok(()), Ok(()))), "{verdicts:?}");
}

// A key held for the BCB's source that does not fit its operation is no
// key: `require_key` and decryption both report `NoKey`, as they do when
// none is held, never a failed decryption.
#[test]
fn a_bcb_key_that_does_not_fit_the_operation_is_no_key() {
    let wrapping = enc_key();
    let direct = direct_enc_key();
    let rows = [
        (
            "an A256GCM key against an A128GCM operation",
            BcbAesGcm::wrapped(&wrapping),
            json!({
                "kty": "oct",
                "alg": "A128KW",
                "enc": "A256GCM",
                "key_ops": ["decrypt", "unwrapKey"],
                "k": rand_k(16)
            }),
        ),
        (
            "an elliptic-curve key",
            BcbAesGcm::wrapped(&wrapping),
            json!({
                "kty": "EC",
                "alg": "A128KW",
                "enc": "A128GCM",
                "key_ops": ["decrypt", "unwrapKey"]
            }),
        ),
        (
            "a 24-byte key-encryption key for A128KW",
            BcbAesGcm::wrapped(&wrapping),
            json!({
                "kty": "oct",
                "alg": "A128KW",
                "enc": "A128GCM",
                "key_ops": ["decrypt", "unwrapKey"],
                "k": rand_k(24)
            }),
        ),
        (
            "a direct key against a wrapped key",
            BcbAesGcm::wrapped(&wrapping),
            json!({
                "kty": "oct",
                "alg": "dir",
                "enc": "A128GCM",
                "key_ops": ["decrypt", "unwrapKey"],
                "k": rand_k(16)
            }),
        ),
        (
            "a 16-byte direct key for A256GCM",
            BcbAesGcm::direct(&direct),
            json!({
                "kty": "oct",
                "alg": "dir",
                "enc": "A256GCM",
                "key_ops": ["decrypt"],
                "k": rand_k(16)
            }),
        ),
        (
            "a key-encryption key against a direct operation",
            BcbAesGcm::direct(&direct),
            json!({
                "kty": "oct",
                "alg": "A256KW",
                "enc": "A256GCM",
                "key_ops": ["decrypt"],
                "k": rand_k(32)
            }),
        ),
    ];
    let failures: Vec<String> = rows
        .into_iter()
        .filter_map(|(case, context, held_key)| {
            let keys = KeySet::new(vec![from_value(held_key).unwrap()]);
            let verdicts = bcb_key_verdicts(context, &keys);
            (!matches!(
                verdicts,
                (Err(bpsec::Error::NoKey), Err(bpsec::Error::NoKey))
            ))
            .then(|| format!("{case}: {verdicts:?}"))
        })
        .collect();
    assert!(failures.is_empty(), "{failures:#?}");
}

// A direct key with no `enc` fits an A256GCM operation, the variant an
// absent `enc` names, and decrypts it.
#[test]
fn a_bcb_key_that_fits_the_operation_decrypts() {
    let k = rand_k(32);
    let encrypting_key: Key = from_value(json!({
        "kty": "oct",
        "alg": "dir",
        "enc": "A256GCM",
        "key_ops": ["encrypt"],
        "k": k
    }))
    .unwrap();
    let held_key = from_value(json!({
        "kty": "oct",
        "alg": "dir",
        "key_ops": ["decrypt"],
        "k": k
    }))
    .unwrap();
    let verdicts = bcb_key_verdicts(
        BcbAesGcm::direct(&encrypting_key),
        &KeySet::new(vec![held_key]),
    );
    assert!(matches!(verdicts, (Ok(()), Ok(()))), "{verdicts:?}");
}

// A key source of one key, which it returns whatever operations are asked
// for, as a source that does not honour `key_ops` may: the security
// context's own check of the key is then all that refuses it.
struct OneKey(Key);

impl KeySource for OneKey {
    fn keys<'a>(
        &'a self,
        _source: &Eid,
        _operations: &'a [key::Operation],
    ) -> Box<dyn Iterator<Item = &'a Key> + 'a> {
        Box::new(once(&self.0))
    }
}

// Under key wrap, a key whose `key_ops` does not list `unwrapKey` is no key
// for a BIB, even from a key source that returns it.
#[test]
fn a_bib_key_not_permitted_to_unwrap_is_no_key() {
    let k = rand_k(16);
    let signing_key: Key = from_value(json!({
        "kty": "oct",
        "alg": "HS256+A128KW",
        "key_ops": ["sign", "wrapKey"],
        "k": k
    }))
    .unwrap();
    let held_key = from_value(json!({
        "kty": "oct",
        "alg": "HS256+A128KW",
        "key_ops": ["verify"],
        "k": k
    }))
    .unwrap();
    let verdicts = bib_key_verdicts(BibHmacSha2::wrapped(&signing_key), &OneKey(held_key));
    assert!(
        matches!(
            verdicts,
            (Err(bpsec::Error::NoKey), Err(bpsec::Error::NoKey))
        ),
        "{verdicts:?}"
    );
}

// Under key wrap, a key whose `key_ops` does not list `unwrapKey` is no key
// for a BCB, even from a key source that returns it.
#[test]
fn a_bcb_key_not_permitted_to_unwrap_is_no_key() {
    let k = rand_k(16);
    let encrypting_key: Key = from_value(json!({
        "kty": "oct",
        "alg": "A128KW",
        "enc": "A128GCM",
        "key_ops": ["encrypt", "wrapKey"],
        "k": k
    }))
    .unwrap();
    let held_key = from_value(json!({
        "kty": "oct",
        "alg": "A128KW",
        "enc": "A128GCM",
        "key_ops": ["decrypt"],
        "k": k
    }))
    .unwrap();
    let verdicts = bcb_key_verdicts(BcbAesGcm::wrapped(&encrypting_key), &OneKey(held_key));
    assert!(
        matches!(
            verdicts,
            (Err(bpsec::Error::NoKey), Err(bpsec::Error::NoKey))
        ),
        "{verdicts:?}"
    );
}

// A key source may hold several keys for one security source, as across a
// key rollover. In direct mode the HMAC key is the first held key that fits,
// past one that does not and whatever fits after it.
#[test]
fn a_direct_bib_key_is_the_first_held_key_that_fits() {
    let signing_key = hs256_key();
    let other_variant: Key = from_value(json!({
        "kty": "oct",
        "alg": "HS384",
        "key_ops": ["verify"],
        "k": rand_k(48)
    }))
    .unwrap();
    let keys = KeySet::new(vec![other_variant, signing_key.clone(), hs256_key()]);
    let verdicts = bib_key_verdicts(BibHmacSha2::direct(&signing_key), &keys);
    assert!(matches!(verdicts, (Ok(()), Ok(()))), "{verdicts:?}");
}

// Under key wrap, each held key-encryption key that fits is tried in turn
// until one unwraps the wrapped key: one that does not unwrap it is passed
// over, for a BIB and a BCB alike.
#[test]
fn a_wrapped_key_unwraps_under_the_first_held_key_that_unwraps_it() {
    let bib_k = rand_k(16);
    let signing_kek: Key = from_value(json!({
        "kty": "oct",
        "alg": "HS256+A128KW",
        "key_ops": ["sign", "wrapKey"],
        "k": bib_k
    }))
    .unwrap();
    let bib_keys = KeySet::new(vec![
        from_value(json!({
            "kty": "oct",
            "alg": "HS256+A128KW",
            "key_ops": ["verify", "unwrapKey"],
            "k": rand_k(16)
        }))
        .unwrap(),
        from_value(json!({
            "kty": "oct",
            "alg": "HS256+A128KW",
            "key_ops": ["verify", "unwrapKey"],
            "k": bib_k
        }))
        .unwrap(),
    ]);
    let bcb_k = rand_k(16);
    let encrypting_kek: Key = from_value(json!({
        "kty": "oct",
        "alg": "A128KW",
        "enc": "A128GCM",
        "key_ops": ["encrypt", "wrapKey"],
        "k": bcb_k
    }))
    .unwrap();
    let bcb_keys = KeySet::new(vec![
        from_value(json!({
            "kty": "oct",
            "alg": "A128KW",
            "enc": "A128GCM",
            "key_ops": ["decrypt", "unwrapKey"],
            "k": rand_k(16)
        }))
        .unwrap(),
        from_value(json!({
            "kty": "oct",
            "alg": "A128KW",
            "enc": "A128GCM",
            "key_ops": ["decrypt", "unwrapKey"],
            "k": bcb_k
        }))
        .unwrap(),
    ]);
    let verdicts = (
        bib_key_verdicts(BibHmacSha2::wrapped(&signing_kek), &bib_keys),
        bcb_key_verdicts(BcbAesGcm::wrapped(&encrypting_kek), &bcb_keys),
    );
    assert!(
        matches!(verdicts, ((Ok(()), Ok(())), (Ok(()), Ok(())))),
        "{verdicts:?}"
    );
}

// A BCB's key is the first held key that fits, past one that does not: in
// direct mode the content-encryption key, under key wrap the key-encryption
// key.
#[test]
fn a_bcb_key_is_the_first_held_key_that_fits() {
    let direct_k = rand_k(32);
    let direct_key: Key = from_value(json!({
        "kty": "oct",
        "alg": "dir",
        "enc": "A256GCM",
        "key_ops": ["encrypt"],
        "k": direct_k
    }))
    .unwrap();
    let direct_keys = KeySet::new(vec![
        from_value(json!({
            "kty": "oct",
            "alg": "dir",
            "enc": "A128GCM",
            "key_ops": ["decrypt"],
            "k": rand_k(16)
        }))
        .unwrap(),
        from_value(json!({
            "kty": "oct",
            "alg": "dir",
            "enc": "A256GCM",
            "key_ops": ["decrypt"],
            "k": direct_k
        }))
        .unwrap(),
    ]);
    let kek_k = rand_k(16);
    let encrypting_kek: Key = from_value(json!({
        "kty": "oct",
        "alg": "A128KW",
        "enc": "A128GCM",
        "key_ops": ["encrypt", "wrapKey"],
        "k": kek_k
    }))
    .unwrap();
    let wrapped_keys = KeySet::new(vec![
        from_value(json!({
            "kty": "oct",
            "alg": "dir",
            "enc": "A128GCM",
            "key_ops": ["decrypt"],
            "k": rand_k(16)
        }))
        .unwrap(),
        from_value(json!({
            "kty": "oct",
            "alg": "A128KW",
            "enc": "A128GCM",
            "key_ops": ["decrypt", "unwrapKey"],
            "k": kek_k
        }))
        .unwrap(),
    ]);
    let verdicts = (
        bcb_key_verdicts(BcbAesGcm::direct(&direct_key), &direct_keys),
        bcb_key_verdicts(BcbAesGcm::wrapped(&encrypting_kek), &wrapped_keys),
    );
    assert!(
        matches!(verdicts, ((Ok(()), Ok(())), (Ok(()), Ok(())))),
        "{verdicts:?}"
    );
}

// An octet-sequence key `len` bytes long, without an `alg` or an `enc`
// where `None`.
fn octet_key(alg: Option<&str>, enc: Option<&str>, key_ops: &[&str], len: usize) -> Key {
    let mut jwk = json!({ "kty": "oct", "key_ops": key_ops, "k": rand_k(len) });
    if let Some(alg) = alg {
        jwk["alg"] = json!(alg);
    }
    if let Some(enc) = enc {
        jwk["enc"] = json!(enc);
    }
    from_value(jwk).unwrap()
}

// Signs a bundle's payload under `context`: what `sign_block` refuses, or
// the SHA variant and the length of the wrapped key the BIB carries.
fn bib_parameters(context: BibHmacSha2<'_>) -> Result<(ShaVariant, Option<usize>), signer::Error> {
    let (_, bundle_bytes) = Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
        .with_payload(b"keying".as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap();
    let raw = raw_of(&bundle_bytes);
    let mut signer = Signer::new(&raw, &bundle_bytes);
    signer.sign_block(
        1,
        signer::Context::HMAC_SHA2(context),
        "ipn:2.1".parse().unwrap(),
    )?;
    let signed = signer.rebuild().expect("the signed bundle rebuilds");
    let parsed = parse(Bytes::copy_from_slice(&signed)).expect("parse");
    let opset = parsed.bibs.values().next().expect("one BIB");
    let bib::Operation::HMAC_SHA2(operation) = &opset.operations()[&1] else {
        panic!("a BIB-HMAC-SHA2 operation");
    };
    Ok((
        operation.parameters.sha_variant,
        operation
            .parameters
            .wrapped_key
            .as_ref()
            .map(|key| key.len()),
    ))
}

// Encrypts a bundle's payload under `context`: what `encrypt_block`
// refuses, or the AES variant and the length of the wrapped key the BCB
// carries.
fn bcb_parameters(context: BcbAesGcm<'_>) -> Result<(AesVariant, Option<usize>), encryptor::Error> {
    let (_, bundle_bytes) = Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
        .with_payload(b"keying".as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap();
    let raw = raw_of(&bundle_bytes);
    let mut encryptor = Encryptor::new(&raw, &bundle_bytes);
    encryptor.encrypt_block(
        1,
        encryptor::Context::AES_GCM(context),
        "ipn:2.1".parse().unwrap(),
    )?;
    let encrypted = encryptor.rebuild().expect("the encrypted bundle rebuilds");
    let parsed = parse(Bytes::copy_from_slice(&encrypted)).expect("parse");
    let opset = parsed.bcbs.values().next().expect("one BCB");
    let bcb::Operation::AES_GCM(operation) = &opset.operations()[&1] else {
        panic!("a BCB-AES-GCM operation");
    };
    Ok((
        operation.parameters.aes_variant,
        operation
            .parameters
            .wrapped_key
            .as_ref()
            .map(|key| key.len()),
    ))
}

// A BIB's SHA variant is the one its context sets, else the one the key's
// `alg` names, else HMAC 384/384 (RFC 9173 §3.3.1). Under key wrap the BIB
// carries an HMAC key of the variant's length (§3.5), wrapped by a
// key-encryption key that need not permit signing, and an `alg`-less
// key-encryption key wraps with the key wrap its length takes.
#[test]
fn a_bib_carries_the_sha_variant_its_context_and_key_name() {
    let alg_less_key = octet_key(None, None, &["sign"], 32);
    let hs256 = octet_key(Some("HS256"), None, &["sign"], 32);
    let hs512_kek = octet_key(Some("HS512+A128KW"), None, &["wrapKey"], 16);
    let bare_kek = octet_key(Some("A128KW"), None, &["wrapKey"], 16);
    let alg_less_kek = octet_key(None, None, &["wrapKey"], 24);
    let rows = [
        (
            "an alg-less key",
            BibHmacSha2::direct(&alg_less_key),
            (ShaVariant::HMAC_384_384, None),
        ),
        (
            "a variant the context sets",
            BibHmacSha2::direct(&alg_less_key).sha_variant(ShaVariant::HMAC_512_512),
            (ShaVariant::HMAC_512_512, None),
        ),
        (
            "an HS256 key",
            BibHmacSha2::direct(&hs256),
            (ShaVariant::HMAC_256_256, None),
        ),
        (
            "an HS512+A128KW key-encryption key",
            BibHmacSha2::wrapped(&hs512_kek),
            (ShaVariant::HMAC_512_512, Some(72)),
        ),
        (
            "a bare A128KW key-encryption key",
            BibHmacSha2::wrapped(&bare_kek),
            (ShaVariant::HMAC_384_384, Some(56)),
        ),
        (
            "an alg-less 24-byte key-encryption key",
            BibHmacSha2::wrapped(&alg_less_kek).sha_variant(ShaVariant::HMAC_256_256),
            (ShaVariant::HMAC_256_256, Some(40)),
        ),
    ];
    let failures: Vec<String> = rows
        .into_iter()
        .filter_map(|(case, context, expected)| {
            let parameters = bib_parameters(context);
            (!matches!(&parameters, Ok(found) if *found == expected))
                .then(|| format!("{case}: {parameters:?}"))
        })
        .collect();
    assert!(failures.is_empty(), "{failures:#?}");
}

// `sign_block` refuses, before it queues the target, a key that does not
// fit its keying: a direct key lists `sign` and names an HMAC or nothing, a
// key-encryption key lists `wrapKey` and is the length its key wrap takes,
// and a variant the context sets agrees with the one the key's `alg` names.
#[test]
fn sign_block_refuses_a_key_that_does_not_fit_its_keying() {
    let verify_only_key = octet_key(Some("HS256"), None, &["verify"], 32);
    let hs256 = octet_key(Some("HS256"), None, &["sign", "wrapKey"], 32);
    let kek = octet_key(Some("HS256+A128KW"), None, &["sign", "wrapKey"], 16);
    let bare_kek = octet_key(Some("A128KW"), None, &["sign", "wrapKey"], 16);
    let sign_only_kek = octet_key(Some("HS256+A128KW"), None, &["sign"], 16);
    let long_kek = octet_key(Some("HS256+A128KW"), None, &["wrapKey"], 24);
    let alg_less_key = octet_key(None, None, &["sign", "wrapKey"], 20);
    let rows = [
        (
            "a direct key without sign",
            BibHmacSha2::direct(&verify_only_key),
            key::Operation::Sign,
        ),
        (
            "an HS256+A128KW key as a direct key",
            BibHmacSha2::direct(&kek),
            key::Operation::Sign,
        ),
        (
            "a bare A128KW key as a direct key",
            BibHmacSha2::direct(&bare_kek),
            key::Operation::Sign,
        ),
        (
            "a variant other than the direct key's",
            BibHmacSha2::direct(&hs256).sha_variant(ShaVariant::HMAC_512_512),
            key::Operation::Sign,
        ),
        (
            "an HS256 key as a key-encryption key",
            BibHmacSha2::wrapped(&hs256),
            key::Operation::WrapKey,
        ),
        (
            "a key-encryption key without wrapKey",
            BibHmacSha2::wrapped(&sign_only_kek),
            key::Operation::WrapKey,
        ),
        (
            "a 24-byte key-encryption key for A128KW",
            BibHmacSha2::wrapped(&long_kek),
            key::Operation::WrapKey,
        ),
        (
            "an alg-less key no key wrap takes",
            BibHmacSha2::wrapped(&alg_less_key),
            key::Operation::WrapKey,
        ),
        (
            "a variant other than the key-encryption key's",
            BibHmacSha2::wrapped(&kek).sha_variant(ShaVariant::HMAC_384_384),
            key::Operation::WrapKey,
        ),
    ];
    let failures: Vec<String> = rows
        .into_iter()
        .filter_map(|(case, context, operation)| {
            let refusal = bib_parameters(context);
            (!matches!(
                &refusal,
                Err(signer::Error::Editor(editor::Error::Bpsec(bpsec::Error::InvalidKey(refused, _))))
                    if *refused == operation
            ))
            .then(|| format!("{case}: {refusal:?}"))
        })
        .collect();
    assert!(failures.is_empty(), "{failures:#?}");
    let refusal =
        bib_parameters(BibHmacSha2::direct(&hs256).sha_variant(ShaVariant::Unrecognised(99)));
    assert!(
        matches!(
            refusal,
            Err(signer::Error::Editor(editor::Error::Bpsec(
                bpsec::Error::UnsupportedOperation
            )))
        ),
        "{refusal:?}"
    );
}

// A BCB's AES variant is the one its context sets, else the one the key's
// `enc` names, else A256GCM (RFC 9173 §4.3.2). Under key wrap the BCB
// carries a content-encryption key of the variant's length, wrapped by a
// key-encryption key that need not permit encryption, and an `alg`-less
// key-encryption key wraps with the key wrap its length takes.
#[test]
fn a_bcb_carries_the_aes_variant_its_context_and_key_name() {
    let a128gcm_key = octet_key(None, Some("A128GCM"), &["encrypt"], 16);
    let alg_less_key = octet_key(None, None, &["encrypt"], 32);
    let short_key = octet_key(Some("dir"), None, &["encrypt"], 16);
    let kek = octet_key(Some("A128KW"), None, &["wrapKey"], 16);
    let alg_less_kek = octet_key(None, None, &["wrapKey"], 24);
    let rows = [
        (
            "an A128GCM key",
            BcbAesGcm::direct(&a128gcm_key),
            (AesVariant::A128GCM, None),
        ),
        (
            "an alg-less key",
            BcbAesGcm::direct(&alg_less_key),
            (AesVariant::A256GCM, None),
        ),
        (
            "a variant the context sets",
            BcbAesGcm::direct(&short_key).aes_variant(AesVariant::A128GCM),
            (AesVariant::A128GCM, None),
        ),
        (
            "an A128KW key-encryption key",
            BcbAesGcm::wrapped(&kek),
            (AesVariant::A256GCM, Some(40)),
        ),
        (
            "an alg-less 24-byte key-encryption key",
            BcbAesGcm::wrapped(&alg_less_kek).aes_variant(AesVariant::A128GCM),
            (AesVariant::A128GCM, Some(24)),
        ),
    ];
    let failures: Vec<String> = rows
        .into_iter()
        .filter_map(|(case, context, expected)| {
            let parameters = bcb_parameters(context);
            (!matches!(&parameters, Ok(found) if *found == expected))
                .then(|| format!("{case}: {parameters:?}"))
        })
        .collect();
    assert!(failures.is_empty(), "{failures:#?}");
}

// `encrypt_block` refuses, before it queues the target, a key that does not
// fit its keying: a direct key lists `encrypt`, has no `alg` or `dir` and
// is the AES variant's length, a key-encryption key lists `wrapKey` and is
// the length its key wrap takes, and a variant the context sets agrees with
// the one the key's `enc` names.
#[test]
fn encrypt_block_refuses_a_key_that_does_not_fit_its_keying() {
    let decrypt_only_key = octet_key(Some("dir"), None, &["decrypt"], 32);
    let kek = octet_key(Some("A128KW"), Some("A128GCM"), &["encrypt", "wrapKey"], 16);
    let short_key = octet_key(None, None, &["encrypt"], 16);
    let a128gcm_key = octet_key(None, Some("A128GCM"), &["encrypt"], 16);
    let dir_key = octet_key(Some("dir"), None, &["encrypt", "wrapKey"], 32);
    let encrypt_only_kek = octet_key(Some("A128KW"), None, &["encrypt"], 16);
    let long_kek = octet_key(Some("A128KW"), None, &["wrapKey"], 24);
    let alg_less_key = octet_key(None, None, &["encrypt", "wrapKey"], 20);
    let rows = [
        (
            "a direct key without encrypt",
            BcbAesGcm::direct(&decrypt_only_key),
            key::Operation::Encrypt,
        ),
        (
            "an A128KW key as a direct key",
            BcbAesGcm::direct(&kek),
            key::Operation::Encrypt,
        ),
        (
            "a 16-byte direct key for A256GCM",
            BcbAesGcm::direct(&short_key),
            key::Operation::Encrypt,
        ),
        (
            "a variant other than the direct key's",
            BcbAesGcm::direct(&a128gcm_key).aes_variant(AesVariant::A256GCM),
            key::Operation::Encrypt,
        ),
        (
            "a dir key as a key-encryption key",
            BcbAesGcm::wrapped(&dir_key),
            key::Operation::WrapKey,
        ),
        (
            "a key-encryption key without wrapKey",
            BcbAesGcm::wrapped(&encrypt_only_kek),
            key::Operation::WrapKey,
        ),
        (
            "a 24-byte key-encryption key for A128KW",
            BcbAesGcm::wrapped(&long_kek),
            key::Operation::WrapKey,
        ),
        (
            "an alg-less key no key wrap takes",
            BcbAesGcm::wrapped(&alg_less_key),
            key::Operation::WrapKey,
        ),
        (
            "a variant other than the key-encryption key's",
            BcbAesGcm::wrapped(&kek).aes_variant(AesVariant::A256GCM),
            key::Operation::WrapKey,
        ),
    ];
    let failures: Vec<String> = rows
        .into_iter()
        .filter_map(|(case, context, operation)| {
            let refusal = bcb_parameters(context);
            (!matches!(
                &refusal,
                Err(encryptor::Error::Editor(editor::Error::Bpsec(bpsec::Error::InvalidKey(refused, _))))
                    if *refused == operation
            ))
            .then(|| format!("{case}: {refusal:?}"))
        })
        .collect();
    assert!(failures.is_empty(), "{failures:#?}");
    let refusal =
        bcb_parameters(BcbAesGcm::direct(&a128gcm_key).aes_variant(AesVariant::Unrecognised(9)));
    assert!(
        matches!(
            refusal,
            Err(encryptor::Error::Editor(editor::Error::Bpsec(
                bpsec::Error::UnsupportedOperation
            )))
        ),
        "{refusal:?}"
    );
}

// RFC 9173 §3.5: an HMAC key is as long as the HMAC's output, whichever key
// wrap carries it; the wrapping adds one 64-bit block (RFC 3394 §2.2.1).
#[test]
fn test_wrapped_key_is_as_long_as_the_hmac_output() {
    let (_bundle, bundle_bytes) =
        Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
            .with_payload(b"key-wrap length test".as_slice().into())
            .build(CreationTimestamp::now())
            .unwrap();

    for (alg, kek_len, hmac_len) in [
        ("HS256+A128KW", 16, 32),
        ("HS256+A192KW", 24, 32),
        ("HS256+A256KW", 32, 32),
        ("HS384+A128KW", 16, 48),
        ("HS384+A192KW", 24, 48),
        ("HS384+A256KW", 32, 48),
        ("HS512+A128KW", 16, 64),
        ("HS512+A192KW", 24, 64),
        ("HS512+A256KW", 32, 64),
        // A bare key wrap names no SHA variant, so it signs with the default,
        // HMAC 384/384 (RFC 9173 §3.3.1).
        ("A128KW", 16, 48),
        ("A192KW", 24, 48),
        ("A256KW", 32, 48),
    ] {
        let kek: key::Key = serde_json::from_value(serde_json::json!({
            "kid": "ipn:2.1",
            "kty": "oct",
            "alg": alg,
            "key_ops": ["sign", "verify", "wrapKey", "unwrapKey"],
            "k": rand_k(kek_len)
        }))
        .unwrap();
        let keys = key::KeySet::new(vec![kek.clone()]);

        let raw = raw_of(&bundle_bytes);
        let mut signer = signer::Signer::new(&raw, &bundle_bytes);
        signer
            .sign_block(
                1,
                signer::Context::HMAC_SHA2(BibHmacSha2::wrapped(&kek)),
                "ipn:2.1".parse().unwrap(),
            )
            .expect("Failed to sign with key wrapping");
        let signed_bytes = signer.rebuild().expect("Failed to rebuild");

        let (_, _, _, bib_ops) =
            validate_with_keys(&signed_bytes, &keys).expect("the signed bundle verifies");
        let bib::Operation::HMAC_SHA2(op) = &bib_ops
            .values()
            .next()
            .expect("the bundle carries one BIB")
            .operations()[&1]
        else {
            panic!("the BIB is BIB-HMAC-SHA2");
        };
        let wrapped_key = op
            .parameters
            .wrapped_key
            .as_ref()
            .expect("the BIB carries a Wrapped Key");
        assert_eq!(wrapped_key.len(), hmac_len + 8, "{alg}");
    }
}

fn oct_key(jwk: &key::Key) -> &[u8] {
    let key::Type::OctetSequence { key } = &jwk.key_type else {
        panic!("not an oct key");
    };
    key.expose_secret()
}

// Re-encodes block 1's BIB with `wrapped_key` as its Wrapped Key parameter
// (RFC 9173 §3.3.2). The parameter is not in the IPPT (§3.7), so the BIB's
// result stays the HMAC of the target.
fn with_wrapped_key(bundle_bytes: &[u8], wrapped_key: &[u8]) -> Vec<u8> {
    let bundle = raw_of(bundle_bytes);
    let BibCoverage::Some(bib_number) = bundle.blocks[&1].bib else {
        panic!("block 1 is not signed");
    };
    let bib = &bundle.blocks[&bib_number];
    let signed_asb = bib.payload(bundle_bytes).unwrap();
    // The HMAC 256/256 result is the last item of the ASB.
    let tag = &signed_asb[signed_asb.len() - 32..];

    let mut asb = Encoder::new();
    asb.emit_array(Some(1), |a| {
        a.emit(&1u64);
    });
    asb.emit(&bpsec::Context::BIB_HMAC_SHA2);
    asb.emit(&1u64); // flags: parameters present
    asb.emit(&"ipn:2.1".parse::<Eid>().unwrap());
    asb.emit_array(Some(2), |a| {
        a.emit(&(1u64, 5u64)); // SHA variant: HMAC 256/256
        a.emit(&(2u64, CborBytes(wrapped_key)));
    });
    asb.emit_array(Some(1), |a| {
        a.emit_array(Some(1), |r| {
            r.emit(&(1u64, CborBytes(tag)));
        });
    });
    let block = make_block(
        u64::from(bib.block_type),
        bib_number,
        u64::from(&bib.flags),
        &asb.build(),
    );

    let extent_start = usize::try_from(bib.extent.start).unwrap();
    let extent_end = usize::try_from(bib.extent.end).unwrap();
    [
        &bundle_bytes[..extent_start],
        &block,
        &bundle_bytes[extent_end..],
    ]
    .concat()
}

// The wrapped key length a parse refused, from the RFC 9173 parameters error
// it reports under the BIB's operation set.
fn refused_wrapped_key_length(verdict: &Result<(), hardy_bpv7::Error>) -> Option<usize> {
    let Err(hardy_bpv7::Error::MalformedBlock { source, .. }) = verdict else {
        return None;
    };
    let hardy_bpv7::Error::InvalidField {
        field: "BIB operation set",
        source,
    } = source.as_ref()
    else {
        return None;
    };
    let hardy_bpv7::Error::InvalidBPSec(bpsec::Error::InvalidField {
        field: "RFC9173 HMAC-SHA2 parameters",
        source,
    }) = source.as_ref()
    else {
        return None;
    };
    match source.as_ref() {
        bpsec::Error::InvalidWrappedKeyLength(len) => Some(*len),
        _ => None,
    }
}

// RFC 3394 §2: a wrapped key holds at least two 64-bit blocks of key data.
// The wrapping of none is the RFC 3394 IV alone, which unwraps to an empty
// HMAC key under every KEK, so a BIB forged with it needs no key at all. The
// wrapping of a 32-byte key, re-encoded the same way, verifies.
#[test]
fn test_wrapped_key_shorter_than_two_blocks() {
    let (_bundle, bundle_bytes) =
        Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
            .with_payload(b"key-wrap length test".as_slice().into())
            .build(CreationTimestamp::now())
            .unwrap();

    let kek: key::Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "HS256+A128KW",
        "key_ops": ["verify", "unwrapKey"],
        "k": rand_k(16)
    }))
    .unwrap();
    let keys = key::KeySet::new(vec![kek.clone()]);

    let verdicts = [String::new(), rand_k(8), rand_k(32)].map(|hmac_k| {
        // Signing directly under the key computes the result that its
        // wrapping verifies against.
        let hmac_key: key::Key = serde_json::from_value(serde_json::json!({
            "kty": "oct",
            "alg": "HS256",
            "key_ops": ["sign"],
            "k": hmac_k
        }))
        .unwrap();
        let raw = raw_of(&bundle_bytes);
        let mut signer = signer::Signer::new(&raw, &bundle_bytes);
        signer
            .sign_block(
                1,
                signer::Context::HMAC_SHA2(BibHmacSha2::direct(&hmac_key)),
                "ipn:2.1".parse().unwrap(),
            )
            .expect("Failed to sign");
        let signed_bytes = signer.rebuild().expect("Failed to rebuild");

        let key_data = oct_key(&hmac_key);
        let mut wrapped_key = vec![0u8; key_data.len() + IV_LEN];
        KwAes128::new_from_slice(oct_key(&kek))
            .unwrap()
            .wrap_key(key_data, &mut wrapped_key)
            .unwrap();

        validate_with_keys(&with_wrapped_key(&signed_bytes, &wrapped_key), &keys).map(|_| ())
    });
    assert_eq!(
        verdicts.each_ref().map(refused_wrapped_key_length),
        [Some(8), Some(16), None],
        "{verdicts:?}"
    );
    assert!(verdicts[2].is_ok(), "{verdicts:?}");
}

#[test]
fn test_sign_then_encrypt() {
    // 1. Create a bundle
    let (_bundle, bundle_bytes) =
        Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
            .with_report_to("ipn:2.1".parse().unwrap())
            .with_lifetime(Duration::from_millis(1000))
            .with_payload(b"hello".as_slice().into())
            .build(CreationTimestamp::now())
            .unwrap();

    // Keys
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

    // 2. Sign
    let raw = raw_of(&bundle_bytes);
    let mut signer = Signer::new(&raw, &bundle_bytes);
    signer
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(BibHmacSha2::direct(&sign_key)),
            "ipn:2.1".parse().unwrap(),
        )
        .expect("Failed to sign block");
    let signed_bytes = signer.rebuild().expect("Failed to rebuild signed bundle");
    // println!("Bundle bytes: {:02x?}", signed_bytes);

    validate_with_keys(&signed_bytes, &sign_keys).expect("Failed to parse signed bundle");

    // 3. Encrypt
    // Exclude the security header from AAD to avoid mismatches due to BCB header mutation
    let flags = ScopeFlags {
        include_security_header: false,
        ..ScopeFlags::default()
    };

    let raw = raw_of(&signed_bytes);
    let mut encryptor = Encryptor::new(&raw, &signed_bytes);
    encryptor
        .encrypt_block(
            1,
            encryptor::Context::AES_GCM(BcbAesGcm::wrapped(&enc_key).aad_scope_flags(flags)),
            "ipn:2.1".parse().unwrap(),
        )
        .expect("Failed to encrypt block");
    let encrypted_bytes = encryptor
        .rebuild()
        .expect("Failed to rebuild encrypted bundle");
    // println!("Bundle bytes: {:02x?}", encrypted_bytes);

    // 4. Decrypt and Verify
    let (encrypted_bytes, parsed_enc, bcb_ops, _) =
        validate_with_keys(&encrypted_bytes, &enc_keys).expect("Failed to parse encrypted bundle");

    // Decrypt the BIB first, to isolate decryption issues from verification
    // issues.
    let bib_num = parsed_enc
        .blocks
        .iter()
        .find_map(|(&n, b)| (b.block_type == Type::BlockIntegrity).then_some(n))
        .expect("the BIB is present");
    block_data(
        bib_num,
        &parsed_enc.blocks,
        &encrypted_bytes,
        &bcb_ops,
        &enc_keys,
    )
    .expect("BIB Decryption failed");

    // The payload's BIB is encrypted: it is verified as the destination
    // reads it.
    let copy = accept_all(&parse(encrypted_bytes.clone()).unwrap(), &enc_keys).unwrap();
    verify_block(
        1,
        &copy.bundle.blocks,
        &copy.data,
        &copy.bcbs,
        &copy.bibs,
        &all_keys,
    )
    .expect("Verification failed");

    // Also check decryption of payload directly
    let payload = block_data(1, &parsed_enc.blocks, &encrypted_bytes, &bcb_ops, &enc_keys)
        .expect("Decryption failed");
    assert_eq!(payload.as_ref(), b"hello");
}

// Removing the payload's encryption removes the encryption of the BIB over
// it too, all or none: the BIB stays, in plaintext, with its operation.
#[test]
fn test_rfc9173_decrypt_payload_takes_its_encrypted_bib() {
    // 1. Create a bundle
    let (_bundle, bundle_bytes) =
        Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
            .with_report_to("ipn:2.1".parse().unwrap())
            .with_lifetime(Duration::from_millis(1000))
            .with_payload(b"test payload data".as_slice().into())
            .build(CreationTimestamp::now())
            .unwrap();

    // Keys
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

    // 2. Sign payload (adds BIB)
    let raw = raw_of(&bundle_bytes);
    let mut signer = Signer::new(&raw, &bundle_bytes);
    signer
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(BibHmacSha2::direct(&sign_key)),
            "ipn:2.1".parse().unwrap(),
        )
        .expect("Failed to sign block");
    let signed_bytes = signer.rebuild().expect("Failed to rebuild signed bundle");

    validate_with_keys(&signed_bytes, &all_keys).expect("Failed to parse signed bundle");

    // 3. Encrypt payload with BCB-AES-GCM
    // Due to IV uniqueness requirements, this creates 2 SEPARATE BCBs:
    // one for the payload, one for the BIB
    let flags = ScopeFlags {
        include_security_header: false,
        ..ScopeFlags::default()
    };

    let raw = raw_of(&signed_bytes);
    let mut encryptor = Encryptor::new(&raw, &signed_bytes);
    encryptor
        .encrypt_block(
            1,
            encryptor::Context::AES_GCM(BcbAesGcm::wrapped(&enc_key).aad_scope_flags(flags)),
            "ipn:2.1".parse().unwrap(),
        )
        .expect("Failed to encrypt block");
    let encrypted_bytes = encryptor
        .rebuild()
        .expect("Failed to rebuild encrypted bundle");

    let (encrypted_bytes, parsed_enc, _bcb_ops, _bib_ops) =
        validate_with_keys(&encrypted_bytes, &all_keys).expect("Failed to parse encrypted bundle");

    // Verify we have 2 BCB blocks (separate BCBs for payload and BIB)
    let bcb_count = count_blocks_of_type(&parsed_enc, Type::BlockSecurity);
    assert_eq!(
        bcb_count, 2,
        "BCB-AES-GCM should create 2 separate BCBs (one for payload, one for BIB)"
    );

    // Verify we have 1 BIB block (encrypted by its own BCB)
    let bib_count = count_blocks_of_type(&parsed_enc, Type::BlockIntegrity);
    assert_eq!(bib_count, 1, "Should have 1 BIB block");

    let raw = raw_of(&encrypted_bytes);
    let mut editor = Editor::new(&raw, &encrypted_bytes).with_key_source(&all_keys);
    editor
        .remove_encryption(1)
        .expect("Failed to remove BCB from payload");
    let decrypted_bytes = editor
        .rebuild()
        .map(|c| Chunk::flatten(c, &encrypted_bytes))
        .expect("Failed to rebuild after removing payload BCB");

    let (decrypted_bytes, parsed_decrypted, _bcb_ops, _bib_ops) =
        validate_with_keys(&decrypted_bytes, &all_keys).expect("Failed to parse decrypted bundle");

    let bcb_count_after = count_blocks_of_type(&parsed_decrypted, Type::BlockSecurity);
    assert_eq!(bcb_count_after, 0, "the BIB's BCB goes with the payload's");

    let bib = parsed_decrypted
        .blocks
        .iter()
        .find_map(|(&n, b)| (b.block_type == Type::BlockIntegrity).then_some(n))
        .expect("the BIB remains");
    assert!(parsed_decrypted.blocks[&bib].bcb.is_none());
    assert_eq!(parsed_decrypted.blocks[&1].bib, BibCoverage::Some(bib));

    // 7. Verify payload is decrypted correctly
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

    // No security operation changes a target's CRC.
    assert_eq!(
        payload_block.crc_type,
        CrcType::CRC32_CASTAGNOLI,
        "the payload keeps its CRC through signing, encryption and decryption"
    );
}

#[test]
fn test_bib_removal_and_readd() {
    // 1. Create a bundle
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

    // 2. Sign payload (adds BIB)
    let raw = raw_of(&bundle_bytes);
    let mut signer = Signer::new(&raw, &bundle_bytes);
    signer
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(BibHmacSha2::direct(&sign_key)),
            "ipn:2.1".parse().unwrap(),
        )
        .expect("Failed to sign block");
    let signed_bytes = signer.rebuild().expect("Failed to rebuild signed bundle");

    let (signed_bytes, parsed_signed, bcb_ops, bib_ops) =
        validate_with_keys(&signed_bytes, &keys).expect("Failed to parse signed bundle");

    // 3. Verify signature succeeds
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

    // 4. Remove BIB using Editor::remove_integrity
    let raw = raw_of(&signed_bytes);
    let mut editor = Editor::new(&raw, &signed_bytes);
    editor.remove_integrity(1).expect("Failed to remove BIB");
    let unsigned_bytes = editor
        .rebuild()
        .map(|c| Chunk::flatten(c, &signed_bytes))
        .expect("Failed to rebuild after BIB removal");

    let (unsigned_bytes, parsed_unsigned, bcb_ops, bib_ops) =
        validate_with_keys(&unsigned_bytes, &keys).expect("Failed to parse unsigned bundle");

    // 5. Assert: No BIB blocks exist
    let bib_count_after = count_blocks_of_type(&parsed_unsigned, Type::BlockIntegrity);
    assert_eq!(bib_count_after, 0, "Should have 0 BIBs after removal");

    // 6. Verify signature fails (no BIB)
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

    // 7. Re-sign payload
    let raw = raw_of(&unsigned_bytes);
    let mut signer = Signer::new(&raw, &unsigned_bytes);
    signer
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(BibHmacSha2::direct(&sign_key)),
            "ipn:2.1".parse().unwrap(),
        )
        .expect("Failed to re-sign block");
    let resigned_bytes = signer
        .rebuild()
        .expect("Failed to rebuild re-signed bundle");

    let (resigned_bytes, parsed_resigned, bcb_ops, bib_ops) =
        validate_with_keys(&resigned_bytes, &keys).expect("Failed to parse re-signed bundle");

    // 8. Verify signature succeeds again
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
    // This test demonstrates that you cannot sign an encrypted block
    // because the signer needs access to plaintext data

    // 1. Create a bundle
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

    // 2. Encrypt payload (adds BCB)
    let flags = ScopeFlags {
        include_security_header: false,
        ..ScopeFlags::default()
    };

    let raw = raw_of(&bundle_bytes);
    let mut encryptor = Encryptor::new(&raw, &bundle_bytes);
    encryptor
        .encrypt_block(
            1,
            encryptor::Context::AES_GCM(BcbAesGcm::wrapped(&enc_key).aad_scope_flags(flags)),
            "ipn:2.1".parse().unwrap(),
        )
        .expect("Failed to encrypt block");
    let encrypted_bytes = encryptor
        .rebuild()
        .expect("Failed to rebuild encrypted bundle");

    validate_with_keys(&encrypted_bytes, &all_keys).expect("Failed to parse encrypted bundle");

    // 3. Attempt to sign encrypted payload - this should fail
    let raw = raw_of(&encrypted_bytes);
    let mut signer = Signer::new(&raw, &encrypted_bytes);
    let sign_result = signer.sign_block(
        1,
        signer::Context::HMAC_SHA2(BibHmacSha2::direct(&sign_key)),
        "ipn:2.1".parse().unwrap(),
    );

    // Should fail because block 1 is encrypted
    assert!(
        sign_result.is_err(),
        "Signing an encrypted block should fail"
    );
}

#[test]
fn test_signature_tamper_detection() {
    // The payload carries no CRC, as RFC 9173 §3.8.1 leaves a signed target,
    // so the tamper reaches the signature check rather than the CRC.
    let (_bundle, bundle_bytes) =
        Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
            .with_report_to("ipn:2.1".parse().unwrap())
            .with_lifetime(Duration::from_millis(1000))
            .add_extension_block(Type::Payload)
            .unwrap()
            .with_flags(Flags {
                delete_bundle_on_failure: true,
                ..Default::default()
            })
            .with_crc_type(CrcType::None)
            .build(b"original payload".as_slice().into())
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
    let mut signer = Signer::new(&raw, &bundle_bytes);
    signer
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(BibHmacSha2::direct(&sign_key)),
            "ipn:2.1".parse().unwrap(),
        )
        .expect("Failed to sign block");
    let signed_bytes = signer.rebuild().expect("Failed to rebuild signed bundle");

    let (signed_bytes, parsed_signed, bcb_ops, bib_ops) =
        validate_with_keys(&signed_bytes, &keys).expect("Failed to parse signed bundle");

    // Verify signature succeeds with untampered bundle
    verify_block(
        1,
        &parsed_signed.blocks,
        &signed_bytes,
        &bcb_ops,
        &bib_ops,
        &keys,
    )
    .expect("Signature verification should succeed on untampered bundle");

    // 2. Manually corrupt a byte in the payload DATA (not CBOR structure)
    let mut tampered_bytes = signed_bytes.to_vec();

    // Get the payload range and corrupt the last byte
    let payload_block = parsed_signed.blocks.get(&1).expect("Payload block missing");
    let payload_range = payload_block.payload_range();
    // Corrupt the last byte of the payload data
    tampered_bytes[payload_range.end as usize - 1] ^= 0xFF;

    // 3. Parsing should fail with IntegrityCheckFailed since verification happens during parsing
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
    // 1. Create bundle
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

    // 2. Encrypt payload only (no signing, just BCB)
    let flags = ScopeFlags {
        include_security_header: false,
        ..ScopeFlags::default()
    };

    let raw = raw_of(&bundle_bytes);
    let mut encryptor = Encryptor::new(&raw, &bundle_bytes);
    encryptor
        .encrypt_block(
            1,
            encryptor::Context::AES_GCM(BcbAesGcm::wrapped(&enc_key).aad_scope_flags(flags)),
            "ipn:2.1".parse().unwrap(),
        )
        .expect("Failed to encrypt block");
    let encrypted_bytes = encryptor
        .rebuild()
        .expect("Failed to rebuild encrypted bundle");

    let (encrypted_bytes, parsed_enc, _bcb_ops, _bib_ops) =
        validate_with_keys(&encrypted_bytes, &keys).expect("Failed to parse encrypted bundle");

    // Verify BCB exists
    let bcb_count = count_blocks_of_type(&parsed_enc, Type::BlockSecurity);
    assert_eq!(bcb_count, 1, "Should have 1 BCB after encryption");

    // 3. Remove BCB using Editor::remove_encryption
    let raw = raw_of(&encrypted_bytes);
    let mut editor = Editor::new(&raw, &encrypted_bytes).with_key_source(&keys);
    editor.remove_encryption(1).expect("Failed to remove BCB");
    let decrypted_bytes = editor
        .rebuild()
        .map(|c| Chunk::flatten(c, &encrypted_bytes))
        .expect("Failed to rebuild after BCB removal");

    let (decrypted_bytes, parsed_decrypted, _bcb_ops, _bib_ops) =
        validate_with_keys(&decrypted_bytes, &keys).expect("Failed to parse decrypted bundle");

    // 4. Assert: 0 BCBs, payload is decrypted
    let bcb_count_after = count_blocks_of_type(&parsed_decrypted, Type::BlockSecurity);
    assert_eq!(bcb_count_after, 0, "Should have 0 BCBs after removal");

    // 5. Payload content matches original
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
    // Test that remove_encryption returns NotEncrypted error when called on a block
    // that is not the target of a BCB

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

    // Create a simple bundle with no encryption
    let (bundle, bundle_bytes) =
        Builder::new("ipn:1.1".parse().unwrap(), "ipn:2.1".parse().unwrap())
            .with_payload(b"not encrypted".as_slice().into())
            .build(CreationTimestamp::now())
            .expect("Failed to build bundle");

    // Verify no BCBs exist (use the raw parse for inspection; the rich
    // `bundle` from Builder is consumed by Editor below).
    let raw = raw_of(&bundle_bytes);
    let bcb_count = count_blocks_of_type(&raw, Type::BlockSecurity);
    assert_eq!(bcb_count, 0, "Should have 0 BCBs (bundle is not encrypted)");
    let _ = bundle;

    let mut editor = Editor::new(&raw, &bundle_bytes).with_key_source(&keys);
    // Attempt to remove encryption from payload block (which is not encrypted)
    let result = editor.remove_encryption(1);

    // Should fail with NotEncrypted error
    let Err(e) = result else {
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
    // Test that remove_integrity returns NotSigned error when called on a block
    // that is not the target of a BIB

    // Create a simple bundle with no integrity protection (no BIB)
    let (bundle, bundle_bytes) =
        Builder::new("ipn:1.1".parse().unwrap(), "ipn:2.1".parse().unwrap())
            .with_payload(b"not signed".as_slice().into())
            .build(CreationTimestamp::now())
            .expect("Failed to build bundle");

    // Verify no BIBs exist (use the raw parse for inspection).
    let raw = raw_of(&bundle_bytes);
    let bib_count = count_blocks_of_type(&raw, Type::BlockIntegrity);
    assert_eq!(bib_count, 0, "Should have 0 BIBs (bundle is not signed)");
    let _ = bundle;

    let mut editor = Editor::new(&raw, &bundle_bytes);
    // Attempt to remove integrity from payload block (which is not signed)
    let result = editor.remove_integrity(1);

    // Should fail with NotSigned error
    let Err(e) = result else {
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
    // Test that attempting to directly encrypt a BIB block fails.
    // RFC 9172 Section 3.8: A BCB MUST NOT target a BIB unless it shares a security target.
    // BIBs should only be encrypted as a side-effect when encrypting a block they protect.

    // 1. Create a bundle
    let (_bundle, bundle_bytes) =
        Builder::new("ipn:1.1".parse().unwrap(), "ipn:2.1".parse().unwrap())
            .with_payload(b"test payload".as_slice().into())
            .build(CreationTimestamp::now())
            .expect("Failed to build bundle");

    // 2. Sign the payload (creates a BIB)
    let sign_key: key::Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "HS256",
        "key_ops": ["sign", "verify"],
        "k": rand_k(18)
    }))
    .unwrap();

    let raw = raw_of(&bundle_bytes);
    let mut signer = Signer::new(&raw, &bundle_bytes);
    signer
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(BibHmacSha2::direct(&sign_key)),
            "ipn:2.1".parse().unwrap(),
        )
        .expect("Failed to sign block");
    let signed_bytes = signer.rebuild().expect("Failed to rebuild signed bundle");

    let sign_keys = key::KeySet::new(vec![sign_key]);
    let (signed_bytes, parsed_signed, _bcb_ops, _bib_ops) =
        validate_with_keys(&signed_bytes, &sign_keys).expect("Failed to parse signed bundle");

    // 3. Find the BIB block number
    let bib_block_num = parsed_signed
        .blocks
        .get(&1)
        .and_then(|b| match b.bib {
            hardy_bpv7::block::BibCoverage::Some(n) => Some(n),
            _ => None,
        })
        .expect("BIB not found on payload block");

    // 4. Attempt to directly encrypt the BIB - this should fail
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
    let mut encryptor = Encryptor::new(&raw, &signed_bytes);
    let result = encryptor.encrypt_block(
        bib_block_num,
        encryptor::Context::AES_GCM(BcbAesGcm::wrapped(&enc_key)),
        "ipn:2.1".parse().unwrap(),
    );

    // Should fail with InvalidTarget error
    let Err(e) = result else {
        panic!("Expected encrypt_block to fail when directly targeting a BIB");
    };
    assert!(
        e.to_string().contains("Invalid block target"),
        "Expected InvalidTarget error, got: {}",
        e
    );
}

#[test]
fn test_sign_primary_block_with_crc() {
    // Test that signing the primary block (block 0) works even when
    // the primary block has a CRC. RFC 9171 Section 4.3.1 allows
    // both CRC and BIB on the primary block.

    // 1. Create a bundle (primary block will have a CRC by default)
    let (bundle, bundle_bytes) =
        Builder::new("ipn:1.1".parse().unwrap(), "ipn:2.1".parse().unwrap())
            .with_payload(b"test payload".as_slice().into())
            .build(CreationTimestamp::now())
            .expect("Failed to build bundle");

    // Verify primary block has a CRC
    let primary = bundle.blocks.get(&0).expect("Primary block missing");
    assert!(
        !matches!(primary.crc_type, hardy_bpv7::crc::CrcType::None),
        "Primary block should have a CRC"
    );

    // 2. Sign the primary block (block 0)
    let sign_key: key::Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "HS256",
        "key_ops": ["sign", "verify"],
        "k": rand_k(18)
    }))
    .unwrap();

    let raw = raw_of(&bundle_bytes);
    let mut signer = Signer::new(&raw, &bundle_bytes);
    signer
        .sign_block(
            0, // Sign the primary block
            signer::Context::HMAC_SHA2(BibHmacSha2::direct(&sign_key)),
            "ipn:2.1".parse().unwrap(),
        )
        .expect("Failed to sign primary block");

    let signed_bytes = signer
        .rebuild()
        .expect("Failed to rebuild bundle after signing primary block");

    // 3. Parse and verify the signed bundle
    let keys = key::KeySet::new(vec![sign_key]);
    let (signed_bytes, parsed, bcb_ops, bib_ops) =
        validate_with_keys(&signed_bytes, &keys).expect("Failed to parse signed bundle");

    // 4. Verify BIB exists and targets block 0
    let bib_count = count_blocks_of_type(&parsed, Type::BlockIntegrity);
    assert_eq!(
        bib_count, 1,
        "Should have 1 BIB after signing primary block"
    );

    // The primary block is immutable (RFC 9171 §4.3.1), so signing leaves its
    // CRC as it was built.
    let signed_primary = parsed.blocks.get(&0).expect("Primary block missing");
    assert_eq!(
        signed_primary.crc_type, primary.crc_type,
        "signing the primary keeps its CRC"
    );

    // 6. Verify the signature
    verify_block(0, &parsed.blocks, &signed_bytes, &bcb_ops, &bib_ops, &keys)
        .expect("Failed to verify signature on primary block");
}

#[test]
fn test_sign_primary_block_with_crc_no_scope_flags() {
    // Test signing primary block with ScopeFlags::NONE to ensure
    // CRC handling works regardless of AAD configuration.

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

    // Use ScopeFlags::NONE - no AAD included
    let raw = raw_of(&bundle_bytes);
    let mut signer = Signer::new(&raw, &bundle_bytes);
    signer
        .sign_block(
            0,
            signer::Context::HMAC_SHA2(
                BibHmacSha2::direct(&sign_key).integrity_scope_flags(ScopeFlags::NONE),
            ),
            "ipn:2.1".parse().unwrap(),
        )
        .expect("Failed to sign primary block with NONE flags");

    let signed_bytes = signer
        .rebuild()
        .expect("Failed to rebuild bundle after signing primary block with NONE flags");

    let keys = key::KeySet::new(vec![sign_key]);
    let (signed_bytes, parsed, bcb_ops, bib_ops) =
        validate_with_keys(&signed_bytes, &keys).expect("Failed to parse signed bundle");

    // Verify signature works with NONE flags
    verify_block(0, &parsed.blocks, &signed_bytes, &bcb_ops, &bib_ops, &keys)
        .expect("Failed to verify signature on primary block with NONE flags");
}

#[test]
fn test_sign_keeps_the_crc_on_the_target_block() {
    // Signing a block leaves its CRC as it stands, type and value: no
    // security operation changes a target's CRC.

    // 1. Create a bundle with CRC on payload block
    let (bundle, bundle_bytes) =
        Builder::new("ipn:1.1".parse().unwrap(), "ipn:2.1".parse().unwrap())
            .with_payload(b"test payload".as_slice().into())
            .build(CreationTimestamp::now())
            .expect("Failed to build bundle");

    // Verify payload block (block 1) has a CRC before signing
    let payload_block = bundle.blocks.get(&1).expect("Payload block missing");
    assert!(
        !matches!(payload_block.crc_type, hardy_bpv7::crc::CrcType::None),
        "Payload block should have a CRC before signing"
    );
    let extent = |block: &Block| {
        usize::try_from(block.extent.start).unwrap()..usize::try_from(block.extent.end).unwrap()
    };
    let before = &bundle_bytes[extent(payload_block)];

    // 2. Sign the payload block
    let sign_key: key::Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "HS256",
        "key_ops": ["sign", "verify"],
        "k": rand_k(18)
    }))
    .unwrap();

    let raw = raw_of(&bundle_bytes);
    let mut signer = Signer::new(&raw, &bundle_bytes);
    signer
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(BibHmacSha2::direct(&sign_key)),
            "ipn:2.1".parse().unwrap(),
        )
        .expect("Failed to sign payload block");

    let signed_bytes = signer
        .rebuild()
        .expect("Failed to rebuild bundle after signing");

    let keys = key::KeySet::new(vec![sign_key]);
    let (signed_bytes, parsed, bcb_ops, bib_ops) =
        validate_with_keys(&signed_bytes, &keys).expect("Failed to parse signed bundle");

    let signed_payload = parsed.blocks.get(&1).expect("Payload block missing");
    assert_eq!(
        signed_payload.crc_type, payload_block.crc_type,
        "signing keeps the payload's CRC type"
    );

    // 4. Verify the signature still works
    verify_block(1, &parsed.blocks, &signed_bytes, &bcb_ops, &bib_ops, &keys)
        .expect("Failed to verify signature on payload block");

    // A block with a CRC field is a CBOR array of 6 elements (0x86), not 5.
    let payload_cbor = &signed_bytes[extent(signed_payload)];
    assert_eq!(
        payload_cbor, before,
        "the payload block's bytes are unchanged"
    );
    assert_eq!(
        payload_cbor[0], 0x86,
        "Payload block CBOR should be an array of 6 elements (0x86), got 0x{:02x}",
        payload_cbor[0]
    );
}

// A target's CRC field is not in the IPPT (RFC 9173 §3.7), so a signed
// payload re-encoded under a CRC-32C verifies as one without.
#[test]
fn a_signed_target_that_carries_a_crc_verifies() {
    let (_, bytes) = Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
        .with_payload(b"a target with a CRC".as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap();
    let sign_key = hs256_key();
    let raw = raw_of(&bytes);
    let mut signer = signer::Signer::new(&raw, &bytes);
    signer
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(BibHmacSha2::direct(&sign_key)),
            "ipn:2.1".parse().unwrap(),
        )
        .expect("the payload signs");
    let (signed, signed_bytes) = signer.rebuild_bundle().expect("the signed bundle rebuilds");
    let keys = key::KeySet::new(vec![sign_key]);
    let (data, bundle, bcb_ops, bib_ops) =
        validate_with_keys(&with_block_crc32c(&signed, &signed_bytes, 1), &keys)
            .expect("the bundle verifies");
    assert_eq!(bundle.blocks[&1].crc_type, CrcType::CRC32_CASTAGNOLI);
    assert!(
        verify_block(1, &bundle.blocks, &data, &bcb_ops, &bib_ops, &keys)
            .expect("the payload's BIB verifies"),
        "the payload is BIB-covered"
    );
}

// A target's CRC field is in neither the ciphertext nor the AAD (RFC 9173
// §4.7.1, §4.7.2), so an encrypted payload re-encoded under a CRC-32C
// decrypts as one without.
#[test]
fn an_encrypted_target_that_carries_a_crc_decrypts() {
    const PAYLOAD: &[u8] = b"a target with a CRC";
    let (_, bytes) = Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
        .with_payload(PAYLOAD.into())
        .build(CreationTimestamp::now())
        .unwrap();
    let enc_key = a128kw_key();
    let raw = raw_of(&bytes);
    let mut encryptor = encryptor::Encryptor::new(&raw, &bytes);
    encryptor
        .encrypt_block(
            1,
            encryptor::Context::AES_GCM(BcbAesGcm::wrapped(&enc_key)),
            "ipn:2.1".parse().unwrap(),
        )
        .expect("the payload encrypts");
    let (encrypted, encrypted_bytes) = encryptor
        .rebuild_bundle()
        .expect("the encrypted bundle rebuilds");
    let keys = key::KeySet::new(vec![enc_key]);
    let (data, bundle, bcb_ops, _) =
        validate_with_keys(&with_block_crc32c(&encrypted, &encrypted_bytes, 1), &keys)
            .expect("the bundle validates");
    assert_eq!(bundle.blocks[&1].crc_type, CrcType::CRC32_CASTAGNOLI);
    assert_eq!(
        block_data(1, &bundle.blocks, &data, &bcb_ops, &keys)
            .expect("the payload decrypts")
            .as_ref(),
        PAYLOAD
    );
}

// The scope flags name exactly RFC 9173 §3.3.3's three bits (shared by
// §4.3.4's AAD scope), each decoding to the field the RFC names it: every
// other bit round-trips as unrecognised, and a named bit carried in
// `unrecognised` encodes as its bit and canonicalizes to its field.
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

// The primary-block scope bit carried in `unrecognised` on an otherwise
// empty scope: the scope these tests sign and encrypt under. It folds to a
// primary-only scope, which is not the default, so the operation emits it
// as its scope parameter.
fn primary_scope_alias() -> ScopeFlags {
    ScopeFlags {
        unrecognised: 1 << 0,
        ..ScopeFlags::NONE
    }
}

// The alias folded: the scope the emitted parameter must carry.
fn primary_scope() -> ScopeFlags {
    ScopeFlags {
        include_primary_block: true,
        ..ScopeFlags::NONE
    }
}

// Signing canonicalizes the scope: the parameter it emits carries the
// folded, primary-only scope, and the IPPT the source computed agrees with
// it, so the BIB verifies.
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
    let mut signer = Signer::new(&raw, &bundle_bytes);
    signer
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(
                BibHmacSha2::direct(&sign_key).integrity_scope_flags(primary_scope_alias()),
            ),
            "ipn:2.1".parse().unwrap(),
        )
        .expect("signing accepts the alias scope");
    let signed_bytes = signer.rebuild().expect("the signed bundle rebuilds");

    let (signed_bytes, parsed, bcb_ops, bib_ops) =
        validate_with_keys(&signed_bytes, &keys).expect("the signed bundle verifies at parse");
    // `bib` and `bcb` each name an `Operation`, so both stay module-qualified.
    let bib::Operation::HMAC_SHA2(op) = &bib_ops
        .values()
        .next()
        .expect("the bundle carries one BIB")
        .operations()[&1]
    else {
        panic!("the BIB is BIB-HMAC-SHA2");
    };
    assert_eq!(op.parameters.integrity_scope_flags, primary_scope());
    assert!(
        verify_block(1, &parsed.blocks, &signed_bytes, &bcb_ops, &bib_ops, &keys)
            .expect("the BIB verifies under the scope the parameter states"),
        "a BIB covers the payload"
    );
}

// Encryption canonicalizes the scope: the parameter it emits carries the
// folded, primary-only scope, and the AAD the source computed agrees with
// it, so the payload decrypts.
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
    let mut encryptor = Encryptor::new(&raw, &bundle_bytes);
    encryptor
        .encrypt_block(
            1,
            encryptor::Context::AES_GCM(
                BcbAesGcm::wrapped(&enc_key).aad_scope_flags(primary_scope_alias()),
            ),
            "ipn:2.1".parse().unwrap(),
        )
        .expect("encryption accepts the alias scope");
    let encrypted_bytes = encryptor.rebuild().expect("the encrypted bundle rebuilds");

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
    assert_eq!(op.parameters.aad_scope_flags, primary_scope());
    let decrypted = block_data(1, &parsed.blocks, &encrypted_bytes, &bcb_ops, &keys)
        .expect("the payload decrypts under the scope the parameter states");
    assert_eq!(decrypted.as_ref(), plaintext);
}

// Scope equality compares the encoding, so an aliased scope and its
// canonical form are one security context: signing two blocks under them
// yields one BIB carrying both targets, not two BIBs with identical
// parameters.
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
    let mut signer = Signer::new(&raw, &bundle_bytes);
    signer
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(
                BibHmacSha2::direct(&sign_key).integrity_scope_flags(primary_scope_alias()),
            ),
            "ipn:2.1".parse().unwrap(),
        )
        .expect("signing accepts the alias scope");
    signer
        .sign_block(
            ext,
            signer::Context::HMAC_SHA2(
                BibHmacSha2::direct(&sign_key).integrity_scope_flags(primary_scope()),
            ),
            "ipn:2.1".parse().unwrap(),
        )
        .expect("signing accepts the canonical scope");
    let signed_bytes = signer.rebuild().expect("the signed bundle rebuilds");

    let (_, _, _, bib_ops) =
        validate_with_keys(&signed_bytes, &keys).expect("the signed bundle verifies at parse");
    assert_eq!(bib_ops.len(), 1, "one BIB for the one scope");
    assert_eq!(bib_ops.values().next().unwrap().operations().len(), 2);
}

// A bare HS256 key with a generated value.
fn hs256_key() -> key::Key {
    serde_json::from_value(serde_json::json!({
        "kty": "oct",
        "alg": "HS256",
        "key_ops": ["sign", "verify"],
        "k": rand_k(32)
    }))
    .unwrap()
}

fn a128kw_key() -> key::Key {
    serde_json::from_value(serde_json::json!({
        "kty": "oct",
        "alg": "A128KW",
        "enc": "A128GCM",
        "key_ops": ["encrypt", "decrypt", "wrapKey", "unwrapKey"],
        "k": rand_k(16)
    }))
    .unwrap()
}

// One session, two sources: one signs the primary, which carries a CRC, the
// other the payload under the default scope, whose IPPT includes the primary.
// The primary keeps its CRC, so both verify whichever group is built first.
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

    // The group order varies, so 64 sessions make both orders almost certain.
    for _ in 0..64 {
        let mut signer = Signer::new(&raw, &bundle_bytes);
        signer
            .sign_block(
                0,
                signer::Context::HMAC_SHA2(BibHmacSha2::direct(&sign_key)),
                "ipn:2.1".parse().unwrap(),
            )
            .expect("sign the primary");
        signer
            .sign_block(
                1,
                signer::Context::HMAC_SHA2(BibHmacSha2::direct(&sign_key)),
                "ipn:3.1".parse().unwrap(),
            )
            .expect("sign the payload");
        let signed_bytes = signer.rebuild().expect("rebuild the signed bundle");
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

// Signing a primary that carries a CRC leaves the primary unchanged (RFC
// 9171 §4.3.1), so an operation already in the bundle whose scope includes
// the primary still verifies beside the new one, whatever that scope.
#[test]
fn signing_a_crc_primary_keeps_a_primary_scoped_operation_valid() {
    let (_, bundle_bytes) = Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
        .with_payload(b"later primary".as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap();
    let raw = raw_of(&bundle_bytes);
    let sign_key = hs256_key();
    let sign_payload = |scope: ScopeFlags| {
        let mut signer = Signer::new(&raw, &bundle_bytes);
        signer
            .sign_block(
                1,
                signer::Context::HMAC_SHA2(
                    BibHmacSha2::direct(&sign_key).integrity_scope_flags(scope),
                ),
                "ipn:3.1".parse().unwrap(),
            )
            .expect("sign the payload");
        let bytes = signer.rebuild().expect("rebuild the signed bundle");
        (raw_of(&bytes), bytes)
    };
    let sign_primary = |bundle: &Bundle, bytes: &[u8]| {
        let mut signer = Signer::new(bundle, bytes);
        signer
            .sign_block(
                0,
                signer::Context::HMAC_SHA2(BibHmacSha2::direct(&sign_key)),
                "ipn:2.1".parse().unwrap(),
            )
            .map(|()| signer.rebuild().expect("rebuild the signed bundle"))
    };

    let keys = key::KeySet::new(vec![sign_key.clone()]);
    for include_primary_block in [true, false] {
        let (first, signed_bytes) = sign_payload(ScopeFlags {
            include_primary_block,
            ..ScopeFlags::default()
        });
        let both = sign_primary(&first, &signed_bytes).expect("the primary is signed");
        let (both, parsed, bcb_ops, bib_ops) =
            validate_with_keys(&both, &keys).expect("the signed bundle validates");
        assert_eq!(parsed.primary.crc_type, raw.primary.crc_type);
        for target in [0, 1] {
            verify_block(target, &parsed.blocks, &both, &bcb_ops, &bib_ops, &keys).unwrap_or_else(
                |e| {
                    panic!(
                        "block {target} verifies (primary in scope: {include_primary_block}): {e}"
                    )
                },
            );
        }
    }
}

// A target already queued in a session is refused, rather than its first
// request silently replaced.
#[test]
fn signing_a_target_twice_in_one_session_is_refused() {
    let (_, bundle_bytes) = Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
        .with_payload(b"twice".as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap();
    let raw = raw_of(&bundle_bytes);
    let sign_key = hs256_key();
    let mut signer = Signer::new(&raw, &bundle_bytes);
    signer
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(BibHmacSha2::direct(&sign_key)),
            "ipn:2.1".parse().unwrap(),
        )
        .expect("sign the payload");
    let result = signer.sign_block(
        1,
        signer::Context::HMAC_SHA2(BibHmacSha2::direct(&sign_key)),
        "ipn:3.1".parse().unwrap(),
    );
    assert!(matches!(result, Err(signer::Error::AlreadySigned(1))));
}

// A BIB carries one parameter set, so under key wrap one CEK, wrapped once,
// keys every target (RFC 9173 §3.8.2): each target of a key-wrapped
// two-target BIB verifies. The scope leaves the security header out, so the
// targets can share the BIB.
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

    let mut signer = Signer::new(&raw, &bundle_bytes);
    signer
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(
                BibHmacSha2::wrapped(&kek).integrity_scope_flags(shareable_scope()),
            ),
            "ipn:2.1".parse().unwrap(),
        )
        .expect("sign the payload");
    signer
        .sign_block(
            ext,
            signer::Context::HMAC_SHA2(
                BibHmacSha2::wrapped(&kek).integrity_scope_flags(shareable_scope()),
            ),
            "ipn:2.1".parse().unwrap(),
        )
        .expect("sign the extension block");
    let signed_bytes = signer.rebuild().expect("rebuild the signed bundle");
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

// A scope under which targets can share one BIB: the default without the
// security header (RFC 9172 erratum 8723).
fn shareable_scope() -> ScopeFlags {
    ScopeFlags {
        include_security_header: false,
        ..ScopeFlags::default()
    }
}

// A bundle whose payload and extension block are signed by one source,
// under `first` and `second`: (bytes, extension block number).
fn sign_payload_and_extension(first: BibHmacSha2<'_>, second: BibHmacSha2<'_>) -> (Box<[u8]>, u64) {
    sign_payload_and_extension_from(first, second, "ipn:2.1")
}

// A bundle whose payload is signed by its source under `first` and whose
// extension block is signed by `second_source` under `second`: (bytes,
// extension block number).
fn sign_payload_and_extension_from(
    first: BibHmacSha2<'_>,
    second: BibHmacSha2<'_>,
    second_source: &str,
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
    let mut signer = Signer::new(&raw, &bundle_bytes);
    signer
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(first),
            "ipn:2.1".parse().unwrap(),
        )
        .expect("sign the payload");
    signer
        .sign_block(
            ext,
            signer::Context::HMAC_SHA2(second),
            second_source.parse().unwrap(),
        )
        .expect("sign the extension block");
    let signed_bytes = signer.rebuild().expect("rebuild the signed bundle");
    (signed_bytes, ext)
}

// Under a scope that includes the security header, BIB-HMAC-SHA2 cannot
// share a BIB (RFC 9172 erratum 8723): two targets from one source and key
// get a BIB each, and each verifies.
#[test]
fn a_security_header_scope_signs_each_target_alone() {
    let key = hs256_key();
    let (signed_bytes, ext) =
        sign_payload_and_extension(BibHmacSha2::direct(&key), BibHmacSha2::direct(&key));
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

// Operations under different keys are bound for different security
// acceptors, so they never share a BIB, even where the context allows it;
// each verifies under its own key.
#[test]
fn targets_under_different_keys_get_separate_bibs() {
    let (first, second) = (hs256_key(), hs256_key());
    let (signed_bytes, ext) = sign_payload_and_extension(
        BibHmacSha2::direct(&first).integrity_scope_flags(shareable_scope()),
        BibHmacSha2::direct(&second).integrity_scope_flags(shareable_scope()),
    );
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

// Targets share a BIB only from one security source, under one keying of
// one key, one SHA variant and one scope: a BIB carries one security source
// (RFC 9172 §3.6) and one parameter set (RFC 9173 §3.3).
#[test]
fn targets_share_a_bib_only_under_one_keying_and_variant() {
    let key = octet_key(None, None, &["sign", "wrapKey"], 32);
    let context = BibHmacSha2::direct(&key).integrity_scope_flags(shareable_scope());
    let bibs = [
        sign_payload_and_extension(context.clone(), context.clone()),
        sign_payload_and_extension_from(context.clone(), context.clone(), "ipn:3.1"),
        sign_payload_and_extension(
            context.clone(),
            context.clone().sha_variant(ShaVariant::HMAC_512_512),
        ),
        sign_payload_and_extension(
            context,
            BibHmacSha2::wrapped(&key).integrity_scope_flags(shareable_scope()),
        ),
    ]
    .map(|(signed, _)| count_blocks_of_type(&raw_of(&signed), Type::BlockIntegrity));
    assert_eq!(bibs, [1, 2, 2, 2]);
}

// Encrypting the Bundle Age block of the RFC 9173 A.3 bundle would encrypt
// the BIB over it with every block that BIB covers (RFC 9172 §3.9), the
// primary among them, which no BCB can target: refused, naming the BIB.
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
    let mut encryptor = Encryptor::new(&raw, &APPENDIX_A_3);
    let result = encryptor.encrypt_block(
        2,
        encryptor::Context::AES_GCM(BcbAesGcm::direct(&enc_key)),
        "ipn:2.1".parse().unwrap(),
    );
    assert!(matches!(
        result,
        Err(encryptor::Error::BibCoversPrimary(n)) if n == bib
    ));
}

// A bundle whose payload is encrypted, and first signed when `sign` is set
// (the BIB is then encrypted under a BCB of its own, RFC 9172 §3.9), with
// the keys that made it: the signing key first when there is one.
fn encrypted_payload(sign: bool) -> (Box<[u8]>, KeySet) {
    let (_, bundle_bytes) = Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
        .with_report_to("ipn:2.1".parse().unwrap())
        .with_lifetime(Duration::from_millis(1000))
        .with_payload(b"accepted at ingress".as_slice().into())
        .build(CreationTimestamp::now())
        .unwrap();
    let enc_key: Key = from_value(json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "A128KW",
        "enc": "A128GCM",
        "key_ops": ["encrypt", "decrypt", "wrapKey", "unwrapKey"],
        "k": rand_k(16)
    }))
    .unwrap();
    let mut keys = Vec::new();

    let mut bytes = bundle_bytes;
    if sign {
        let sign_key: Key = from_value(json!({
            "kid": "ipn:2.1",
            "kty": "oct",
            "alg": "HS256",
            "key_ops": ["sign", "verify"],
            "k": rand_k(18)
        }))
        .unwrap();
        let raw = raw_of(&bytes);
        let mut signer = Signer::new(&raw, &bytes);
        signer
            .sign_block(
                1,
                signer::Context::HMAC_SHA2(BibHmacSha2::direct(&sign_key)),
                "ipn:2.1".parse().unwrap(),
            )
            .unwrap();
        bytes = signer.rebuild().unwrap();
        keys.push(sign_key);
    }

    let raw = raw_of(&bytes);
    let mut encryptor = Encryptor::new(&raw, &bytes);
    encryptor
        .encrypt_block(
            1,
            encryptor::Context::AES_GCM(BcbAesGcm::wrapped(&enc_key).aad_scope_flags(ScopeFlags {
                include_security_header: false,
                ..ScopeFlags::default()
            })),
            "ipn:2.1".parse().unwrap(),
        )
        .unwrap();
    let bytes = encryptor.rebuild().unwrap();
    keys.push(enc_key);
    (bytes, KeySet::new(keys))
}

// The plaintext of each block in `numbers`, as an acceptor's earlier
// decrypt holds it.
fn plaintexts_of(
    numbers: &[u64],
    blocks: &HashMap<u64, Block>,
    data: &[u8],
    bcb_ops: &HashMap<u64, bcb::OperationSet>,
    keys: &KeySet,
) -> Decrypted {
    let plaintext = numbers
        .iter()
        .map(|&n| {
            let plaintext = block_data(n, blocks, data, bcb_ops, keys).expect("the block decrypts");
            (n, Zeroizing::new(Box::from(plaintext.as_ref())))
        })
        .collect();
    Decrypted {
        plaintext,
        ..Default::default()
    }
}

// Removing a block's encryption from plaintext an acceptor already holds
// writes the same bundle as decrypting it again.
#[test]
fn removing_encryption_from_supplied_plaintext_matches_decrypting() {
    let (bytes, keys) = encrypted_payload(false);
    let (bytes, parsed, bcb_ops, _) = validate_with_keys(&bytes, &keys).unwrap();
    let plaintexts = plaintexts_of(&[1], &parsed.blocks, &bytes, &bcb_ops, &keys);

    let mut editor = Editor::new(&parsed, &bytes).with_key_source(&keys);
    editor.remove_encryption(1).unwrap();
    let expected = editor.rebuild().map(|c| Chunk::flatten(c, &bytes)).unwrap();
    let mut editor = Editor::new(&parsed, &bytes).with_decrypted(&plaintexts);
    editor.remove_encryption(1).unwrap();
    // No keys: the supplied plaintext is all the removal reads.
    let actual = editor.rebuild().map(|c| Chunk::flatten(c, &bytes)).unwrap();
    assert_eq!(actual, expected);

    let after = raw_of(&actual);
    assert_eq!(count_blocks_of_type(&after, Type::BlockSecurity), 0);
    assert_eq!(
        after.blocks[&1].payload(&actual).unwrap(),
        b"accepted at ingress"
    );
}

// Accepting the BCB over a payload an encrypted BIB covers removes the BIB's
// BCB too, from held plaintext: the BIB is written in plaintext with its
// operation intact, and stripping the accepted operation removes it.
#[test]
fn accepting_an_encrypted_bib_and_its_target_from_plaintext_strips_both() {
    let (bytes, keys) = encrypted_payload(true);
    let (bytes, parsed, bcb_ops, _) = validate_with_keys(&bytes, &keys).unwrap();
    let bib = parsed
        .blocks
        .iter()
        .find_map(|(&n, b)| (b.block_type == Type::BlockIntegrity).then_some(n))
        .expect("the BIB is present");
    assert_eq!(parsed.blocks[&1].bib, BibCoverage::Maybe);
    assert_eq!(count_blocks_of_type(&parsed, Type::BlockSecurity), 2);
    let plaintexts = plaintexts_of(&[1, bib], &parsed.blocks, &bytes, &bcb_ops, &keys);

    let mut editor = Editor::new(&parsed, &bytes).with_decrypted(&plaintexts);
    editor.remove_encryption(1).unwrap();
    // No keys: the supplied plaintext is all the removal reads.
    editor.remove_integrity(1).unwrap();
    let bytes = editor.rebuild().map(|c| Chunk::flatten(c, &bytes)).unwrap();

    let after = raw_of(&bytes);
    assert_eq!(count_blocks_of_type(&after, Type::BlockSecurity), 0);
    assert_eq!(count_blocks_of_type(&after, Type::BlockIntegrity), 0);
    assert_eq!(
        after.blocks[&1].payload(&bytes).unwrap(),
        b"accepted at ingress"
    );
}
