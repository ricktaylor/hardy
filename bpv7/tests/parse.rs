use core::{iter::repeat_n, num::NonZeroU8};

use bytes::Bytes;
use hardy_bpv7::{Error, block, builder, bundle, crc, creation_timestamp, hop_info, parse};
// Aliased: collides with the bpv7 `Error` imported above.
use hardy_cbor::decode::Error as CborError;
use hex_literal::hex;

mod common;
use self::common::{insert_after_primary, make_block};

fn build_minimal_bundle() -> Box<[u8]> {
    builder::Builder::new("ipn:1.0".parse().unwrap(), "ipn:2.0".parse().unwrap())
        .with_payload("Hello".as_bytes().into())
        .build(creation_timestamp::CreationTimestamp::now())
        .unwrap()
        .1
}

// RFC 9171 §4.3.2: block data is a single definite-length byte string,
// overriding §4.1's carve-out.
#[test]
fn indefinite_length_block_data_is_rejected() {
    // Primary with ipn EIDs and no CRC, a payload block, the outer break.
    let definite = hex!(
        "9f88070000820282010282028202018202820201820018281a000f4240"
        "85010100004548454c4c4f" // data = definite-length bstr "HELLO"
        "ff"
    );
    // Identical except the payload data is an indefinite-length string of
    // two chunks.
    let indefinite = hex!(
        "9f88070000820282010282028202018202820201820018281a000f4240"
        "85010100005f4348454c424c4fff" // data = 0x5f, "HEL", "LO", break
        "ff"
    );

    parse::parse(Bytes::copy_from_slice(&definite)).expect("the definite-length twin must parse");

    let Err(err) = parse::parse(Bytes::copy_from_slice(&indefinite)) else {
        panic!("indefinite-length block data must be rejected");
    };
    let Error::InvalidField { source, .. } = &err else {
        panic!("expected InvalidField, got {err:?}");
    };
    assert!(
        matches!(source.as_ref(), Error::NotCanonical),
        "expected NotCanonical, got {source:?}"
    );
}

// Requirement: LLR 1.1.15
#[test]
fn invalid_flags() {
    // A null-source bundle with `report_on_failure` on an extension block
    // (RFC 9171 §4.2.3).
    const BUNDLE: &[u8] = &hex!(
        "9f89071844018202820301820100820100821b000000b5998c982b011a000493e042c9f6850602182700458202820200850704010042183485010101004454455354ff"
    );
    assert!(matches!(
        parse::parse(Bytes::from_static(BUNDLE)),
        Err(Error::InvalidFlags)
    ));
}

// RFC 9171 §4.2.3-4/-5 at the parser; the block is spliced, as the builder
// never emits the combination, and the same splice without the flag parses.
#[test]
fn parser_rejects_report_on_failure_where_the_bundle_forbids_it() {
    for (label, source, flags, rejected) in [
        (
            "null source",
            "dtn:none",
            bundle::Flags {
                do_not_fragment: true,
                ..Default::default()
            },
            true,
        ),
        (
            "admin record",
            "ipn:1.0",
            bundle::Flags {
                is_admin_record: true,
                ..Default::default()
            },
            true,
        ),
        ("ordinary", "ipn:1.0", bundle::Flags::default(), false),
    ] {
        let (_, data) = builder::Builder::new(source.parse().unwrap(), "ipn:2.0".parse().unwrap())
            .with_flags(flags)
            .with_payload(b"Hello".as_slice().into())
            .build(creation_timestamp::CreationTimestamp::now())
            .unwrap();

        let plain = insert_after_primary(&data, &[&make_block(200, 2, 0, b"ext-data")]);
        parse::parse(Bytes::from(plain))
            .unwrap_or_else(|e| panic!("{label}: the splice without the flag must parse: {e:?}"));

        let reporting = insert_after_primary(&data, &[&make_block(200, 2, 1 << 1, b"ext-data")]);
        match (rejected, parse::parse(Bytes::from(reporting))) {
            (true, Err(Error::InvalidFlags)) => {}
            (false, Ok(parsed)) => {
                let block = parsed
                    .bundle
                    .blocks
                    .values()
                    .find(|b| b.block_type == block::Type::Unrecognised(200))
                    .unwrap_or_else(|| panic!("{label}: the spliced block is present"));
                assert!(
                    block.flags.report_on_failure,
                    "{label}: the flag arrives set"
                );
            }
            (_, result) => panic!(
                "{label}: expected {}, got {:?}",
                if rejected { "InvalidFlags" } else { "a parse" },
                result.map(drop)
            ),
        }
    }
}

// Requirement: LLR 1.1.34
#[test]
fn hop_count_extraction() {
    let hop = hop_info::HopInfo {
        limit: NonZeroU8::new(30).unwrap(),
        count: 0,
    };
    let (_, data) = builder::Builder::new("ipn:1.0".parse().unwrap(), "ipn:2.0".parse().unwrap())
        .with_hop_count(&hop)
        .with_payload("Hello".as_bytes().into())
        .build(creation_timestamp::CreationTimestamp::now())
        .unwrap();

    let parsed = parse::parse(Bytes::copy_from_slice(&data)).unwrap();
    let hc_block = parsed
        .bundle
        .blocks
        .values()
        .find(|b| matches!(b.block_type, block::Type::HopCount))
        .expect("HopCount block present");
    let body = hc_block
        .payload(&parsed.data)
        .expect("HopCount body in bundle");
    let hop_count = hardy_cbor::decode::parse::<hop_info::HopInfo>(body).unwrap();
    assert_eq!(hop_count.limit.get(), 30);
    assert_eq!(hop_count.count, 0);
}

// Requirement: LLR 1.1.19
#[test]
fn extension_block_parsing() {
    let hop = hop_info::HopInfo {
        limit: NonZeroU8::new(10).unwrap(),
        count: 3,
    };
    let (_, data) = builder::Builder::new("ipn:1.0".parse().unwrap(), "ipn:2.0".parse().unwrap())
        .with_hop_count(&hop)
        .with_payload("Test".as_bytes().into())
        .build(creation_timestamp::CreationTimestamp::now())
        .unwrap();

    let parsed = parse::parse(Bytes::copy_from_slice(&data)).unwrap();

    assert!(
        parsed
            .bundle
            .blocks
            .values()
            .any(|b| matches!(b.block_type, block::Type::HopCount))
    );

    assert!(parsed.bundle.blocks.contains_key(&1));
}

// Requirement: LLR 1.1.12
#[test]
fn truncated_bundle() {
    let data = build_minimal_bundle();

    for len in [0, 1, 2, 5, data.len() / 2, data.len() - 1] {
        assert!(
            matches!(
                parse::parse(Bytes::copy_from_slice(&data[..len])),
                Err(Error::InvalidCBOR(CborError::NeedMoreData(_)))
            ),
            "parse: truncated at {len} bytes should report a CBOR shortfall"
        );
    }
}

// On a short buffer the payload block is left to an unfinished tail; `parse`
// must still reject.
#[test]
fn truncated_large_payload() {
    let (_, full_data) =
        builder::Builder::new("ipn:1.0".parse().unwrap(), "ipn:2.0".parse().unwrap())
            .with_payload(vec![0xAB_u8; 50_000].as_slice().into())
            .build(creation_timestamp::CreationTimestamp::now())
            .unwrap();

    assert!(
        parse::parse(Bytes::copy_from_slice(&full_data)).is_ok(),
        "complete large-payload bundle should parse"
    );

    // 200 bytes: the primary block and the payload header, well before the
    // body ends.
    let truncated = &full_data[..200];
    assert!(
        matches!(
            parse::parse(Bytes::copy_from_slice(truncated)),
            Err(Error::InvalidCBOR(CborError::NeedMoreData(_)))
        ),
        "truncated large-payload bundle must not parse as complete"
    );
}

// An extent ending exactly at `u64::MAX` leaves no room for the outer break,
// so the declaration is too big.
#[test]
fn crafted_max_extent_payload() {
    let (_, good) = builder::Builder::new("ipn:1.0".parse().unwrap(), "ipn:2.0".parse().unwrap())
        .with_payload("Hi".as_bytes().into())
        .build(creation_timestamp::CreationTimestamp::now())
        .unwrap();

    // The primary's size varies with the timestamp encoding, so the payload
    // start is parsed; the grafted CRC-32 header declares
    // `len = u64::MAX - block_start - 19`, as the extent ends at
    // `start + 14 + len + 5`.
    let block_start = parse::parse(Bytes::copy_from_slice(&good))
        .unwrap()
        .bundle
        .blocks
        .get(&1)
        .expect("payload block")
        .extent
        .start;
    let len = u64::MAX - block_start - 19;

    let mut evil = good[..usize::try_from(block_start).unwrap()].to_vec();
    evil.extend_from_slice(&[0x86, 0x01, 0x01, 0x04, 0x02, 0x5b]);
    evil.extend_from_slice(&len.to_be_bytes());

    assert!(
        matches!(
            parse::parse(Bytes::copy_from_slice(&evil)),
            Err(Error::InvalidCBOR(CborError::TooBig))
        ),
        "crafted max-extent payload must be rejected, not overflow"
    );
}

// A typed `PrePayloadTooLarge` from the declaration alone, not a
// `NeedMoreData` to spool a quarter gigabyte.
#[test]
fn oversized_extension_block_rejected_from_declaration() {
    let (_, good) = builder::Builder::new("ipn:1.0".parse().unwrap(), "ipn:2.0".parse().unwrap())
        .with_payload(b"x".as_slice().into())
        .build(creation_timestamp::CreationTimestamp::now())
        .unwrap();

    // The grafted block: array(5)[7, 2, 0, none, bstr(len)] with a 4-byte
    // length head, so the body starts 10 bytes in and the extent ends with
    // the body.
    let prim_end = parse::parse(Bytes::copy_from_slice(&good))
        .unwrap()
        .bundle
        .blocks
        .get(&0)
        .expect("primary block")
        .extent
        .end;
    let len: u64 = 256 * 1024 * 1024;

    let mut evil = good[..usize::try_from(prim_end).unwrap()].to_vec();
    evil.extend_from_slice(&[0x85, 0x07, 0x02, 0x00, 0x00, 0x5A]);
    evil.extend_from_slice(&u32::try_from(len).unwrap().to_be_bytes());

    assert!(
        matches!(
            parse::parse(Bytes::copy_from_slice(&evil)),
            Err(Error::PrePayloadTooLarge(end)) if end == prim_end + 10 + len
        ),
        "oversized extension block must fail with the typed bound error"
    );
}

#[test]
fn pre_payload_bound_edge() {
    let (_, good) = builder::Builder::new("ipn:1.0".parse().unwrap(), "ipn:2.0".parse().unwrap())
        .with_payload(b"x".as_slice().into())
        .build(creation_timestamp::CreationTimestamp::now())
        .unwrap();
    let prim_end = parse::parse(Bytes::copy_from_slice(&good))
        .unwrap()
        .bundle
        .blocks
        .get(&0)
        .expect("primary block")
        .extent
        .end;
    let bound: u64 = 256 * 1024 * 1024;

    // The same graft as above.
    let graft = |len: u64| {
        let mut evil = good[..usize::try_from(prim_end).unwrap()].to_vec();
        evil.extend_from_slice(&[0x85, 0x07, 0x02, 0x00, 0x00, 0x5A]);
        evil.extend_from_slice(&u32::try_from(len).unwrap().to_be_bytes());
        parse::parse(Bytes::from(evil))
    };
    let at_bound = bound - prim_end - 10;
    assert!(
        matches!(
            graft(at_bound),
            Err(Error::InvalidCBOR(CborError::NeedMoreData(_)))
        ),
        "an extent ending at the bound only waits for its body"
    );
    assert!(
        matches!(
            graft(at_bound + 1),
            Err(Error::PrePayloadTooLarge(end)) if end == bound + 1
        ),
        "one byte past the bound is refused"
    );
}

// The primary is bounded like the blocks after it.
#[test]
fn oversized_primary_eid_rejected_from_declaration() {
    let (_, good) = builder::Builder::new(
        "dtn://node/svc".parse().unwrap(),
        "ipn:2.0".parse().unwrap(),
    )
    .with_payload(b"x".as_slice().into())
    .build(creation_timestamp::CreationTimestamp::now())
    .unwrap();

    // The source EID's text head (`//node/svc`, 10 bytes) becomes a 256 MiB
    // declaration with nothing past it.
    let text = b"\x6a//node/svc";
    let at = good
        .windows(text.len())
        .position(|w| w == text)
        .expect("source EID text");
    let len: u64 = 256 * 1024 * 1024;
    let mut evil = good[..at].to_vec();
    evil.push(0x7A);
    evil.extend_from_slice(&u32::try_from(len).unwrap().to_be_bytes());
    let body_start = u64::try_from(evil.len()).unwrap();

    assert!(
        matches!(
            parse::parse(Bytes::from(evil)),
            Err(Error::PrePayloadTooLarge(end)) if end == body_start + len
        ),
        "an oversized primary must fail with the typed bound error"
    );
}

// Requirement: Trailing Data
#[test]
fn trailing_data() {
    let data = build_minimal_bundle();
    let mut with_trailing = data.to_vec();
    with_trailing.push(0xFF);

    assert!(
        matches!(
            parse::parse(Bytes::copy_from_slice(&with_trailing)),
            Err(Error::AdditionalData)
        ),
        "parse with trailing data should return Err(AdditionalData)"
    );
}

// Requirement: LLR 1.1.14
//
// RFC 9171 §4.1: the only legal outer head is 0x9F; Appendix B's #6.55799
// wrapper is informational.
#[test]
fn non_canonical_rewriting_rejects_outer_tag() {
    let data = build_minimal_bundle();
    assert_eq!(
        data[0], 0x9F,
        "Bundle should start with indefinite array marker"
    );

    let mut tagged = Vec::with_capacity(data.len() + 3);
    tagged.extend_from_slice(&[0xD9, 0xD9, 0xF7]); // Tag 55799
    tagged.extend_from_slice(&data);

    assert!(matches!(
        parse::parse(Bytes::copy_from_slice(&tagged)),
        Err(Error::NotABundle(0xD9))
    ));
}

// RFC 9171 §4.1: the gate classifies from the head byte alone, with no
// allocation.
#[test]
fn first_byte_gate_classifies_non_bundles() {
    let mut data = build_minimal_bundle().into_vec();

    // A definite-length outer array is the §4.1 canonical violation.
    data[0] = 0x82;
    assert!(matches!(
        parse::parse(Bytes::copy_from_slice(&data)),
        Err(Error::NotCanonical)
    ));

    // 0x06 is the version byte opening an RFC 5050 (BPv6) primary block.
    data[0] = 0x06;
    assert!(matches!(
        parse::parse(Bytes::copy_from_slice(&data)),
        Err(Error::PossibleBpv6)
    ));

    // A map head cannot start a bundle.
    data[0] = 0xA1;
    assert!(matches!(
        parse::parse(Bytes::copy_from_slice(&data)),
        Err(Error::NotABundle(0xA1))
    ));
}

// RFC 9171 §4.1 permits no tag on a block array, so the gate refuses a tag
// run from its first byte; this pins the classification that keeps the
// reject path bounded.
#[test]
fn block_gate_rejects_tag_head_as_not_canonical() {
    let data = build_minimal_bundle();
    let block_start = parse::parse(Bytes::copy_from_slice(&data))
        .unwrap()
        .bundle
        .blocks
        .get(&1)
        .expect("payload block")
        .extent
        .start as usize;

    // A single tag and a long run classify identically.
    for run in [1, 65_536] {
        let mut evil = data[..block_start].to_vec();
        evil.extend(repeat_n(0xC0, run));
        evil.extend_from_slice(&data[block_start..]);

        let Err(Error::InvalidField {
            field: "block",
            source,
        }) = parse::parse(Bytes::from(evil))
        else {
            panic!("a tag run of {run} at a block position must fail the block gate");
        };
        assert!(
            matches!(source.as_ref(), Error::NotCanonical),
            "expected NotCanonical, got {source:?}"
        );
    }
}

// Every scalar field helper refuses a tag run the same way, labelled with
// the field.
#[test]
fn tagged_block_field_is_rejected_as_not_canonical() {
    let data = build_minimal_bundle();
    let block_start = parse::parse(Bytes::copy_from_slice(&data))
        .unwrap()
        .bundle
        .blocks
        .get(&1)
        .expect("payload block")
        .extent
        .start as usize;

    // The payload block opens 0x86 0x01 0x01; the block number is tagged.
    assert_eq!(&data[block_start..block_start + 3], &[0x86, 0x01, 0x01]);
    let mut evil = data.to_vec();
    evil.insert(block_start + 2, 0xC0);

    // Field errors inside a block header carry two labels: the field, then
    // the block.
    let Err(Error::InvalidField {
        field: "block",
        source,
    }) = parse::parse(Bytes::from(evil))
    else {
        panic!("a tagged block number must fail its field parse");
    };
    let Error::InvalidField {
        field: "block number",
        source: inner,
    } = source.as_ref()
    else {
        panic!("expected the inner error to name the block number, got {source:?}");
    };
    assert!(
        matches!(inner.as_ref(), Error::NotCanonical),
        "expected NotCanonical, got {inner:?}"
    );
}

// RFC 9171 Appendix B: `#6.24` on block data is the one legal tag, and
// `D8 18` its only shortest head.
#[test]
fn tag24_block_data_is_accepted() {
    // The same primary as `indefinite_length_block_data_is_rejected`, no CRC
    // anywhere, so the payload block is crafted without recomputing one.
    let tagged = hex!(
        "9f88070000820282010282028202018202820201820018281a000f4240"
        "8501010000d8184548454c4c4f" // data = #6.24(bstr "HELLO")
        "ff"
    );

    let parsed = parse::parse(Bytes::copy_from_slice(&tagged))
        .expect("a #6.24-tagged block body must parse");
    let payload = parsed.bundle.blocks.get(&1).expect("payload block");
    assert_eq!(
        payload.payload(&parsed.data).expect("payload in bundle"),
        b"HELLO",
        "the data extent must cover the byte-string contents, not the tag"
    );
}

// Appendix B permits `#6.24` and nothing else: any other tag head, a
// non-shortest tag 24 and a second tag are §4.1 violations.
#[test]
fn non_tag24_block_data_head_is_rejected() {
    for (bad_head, why) in [
        (hex!("c0").as_slice(), "#6.0"),
        (hex!("d817").as_slice(), "#6.23 in non-shortest form"),
        (hex!("d90018").as_slice(), "#6.24 in non-shortest form"),
        (hex!("d818c0").as_slice(), "#6.24 followed by a second tag"),
    ] {
        let mut evil = hex!(
            "9f88070000820282010282028202018202820201820018281a000f4240"
            "8501010000" // payload block up to the data field
        )
        .to_vec();
        evil.extend_from_slice(bad_head);
        evil.extend_from_slice(&hex!("4548454c4c4f")); // bstr "HELLO"
        evil.push(0xFF);

        let Err(Error::InvalidField {
            field: "block",
            source,
        }) = parse::parse(Bytes::from(evil))
        else {
            panic!("{why} on block data must fail the block-data gate");
        };
        assert!(
            matches!(source.as_ref(), Error::NotCanonical),
            "{why}: expected NotCanonical, got {source:?}"
        );
    }
}

// A buffer ending on the lone `0xD8` of a possible `D8 18` head is a
// truncation: the deciding byte has not arrived.
#[test]
fn truncated_tag24_block_data_head_needs_more() {
    let truncated = hex!(
        "9f88070000820282010282028202018202820201820018281a000f4240"
        "8501010000d8" // payload block cut after the first tag-head byte
    );
    assert!(
        matches!(
            parse::parse(Bytes::copy_from_slice(&truncated)),
            Err(Error::InvalidCBOR(CborError::NeedMoreData(_)))
        ),
        "a lone trailing 0xD8 must report a CBOR shortfall, not NotCanonical"
    );
}

// Requirement: LLR 1.1.22
#[test]
fn crc16_bundle() {
    let (_, data) = builder::Builder::new("ipn:1.0".parse().unwrap(), "ipn:2.0".parse().unwrap())
        .with_crc_type(crc::CrcType::CRC16_X25)
        .with_payload("CRC16 test".as_bytes().into())
        .build(creation_timestamp::CreationTimestamp::now())
        .unwrap();

    let parsed = parse::parse(Bytes::copy_from_slice(&data)).unwrap();
    assert!(
        matches!(parsed.bundle.primary.crc_type, crc::CrcType::CRC16_X25),
        "CRC type should be CRC-16"
    );
}

// Requirement: LLR 1.1.1
#[test]
fn ccsds_compliance() {
    // CCSDS 734.20-O-1 requires BPv7 per RFC 9171.
    let data = build_minimal_bundle();

    assert_eq!(data[0], 0x9F, "Bundle must use indefinite-length array");

    assert_eq!(
        data[data.len() - 1],
        0xFF,
        "Bundle must end with break code"
    );

    let parsed = parse::parse(Bytes::copy_from_slice(&data)).unwrap();
    assert!(
        parsed.bundle.blocks.contains_key(&1),
        "Payload block (block 1) must be present"
    );
    assert!(
        !matches!(parsed.bundle.primary.crc_type, crc::CrcType::None),
        "Primary block must have a CRC"
    );
}

// RFC 9171 §4.1: the payload block is last and one break closes the bundle.
#[test]
fn encoded_len_is_the_wire_length() {
    let (bundle, data) =
        builder::Builder::new("ipn:1.0".parse().unwrap(), "ipn:2.0".parse().unwrap())
            .with_payload("Hello".as_bytes().into())
            .build(creation_timestamp::CreationTimestamp::now())
            .unwrap();
    assert_eq!(bundle.encoded_len(), data.len() as u64);

    let parsed = parse::parse(Bytes::from(data)).expect("round-trip parse");
    assert_eq!(parsed.bundle.encoded_len(), parsed.data.len() as u64);
}

// RFC 9171 §4.1 block rules on wire input; the status-report reason is the
// BPA's concern.
mod block_rules {
    use bytes::Bytes;
    use hardy_bpv7::{Error, block, parse};
    use hardy_cbor::encode::emit;

    use super::build_minimal_bundle;
    use super::common::{end_of_primary, insert_after_primary, make_block};

    // RFC 9171 §4.1: at most one payload block, and it is last; the second
    // one is a block-number-1 block that is not last.
    #[test]
    fn duplicate_payload_block_rejected() {
        let data = build_minimal_bundle();
        let dup_payload = make_block(1, 1, 0, b"XX");
        let modified = insert_after_primary(&data, &[&dup_payload]);
        let Err(err) = parse::parse(Bytes::from(modified)) else {
            panic!("a second payload must be rejected");
        };
        assert!(
            matches!(err, Error::NotCanonical),
            "second payload block, got: {err:?}"
        );
    }

    // RFC 9171 §4.4.1–§4.4.3: at most one of each.
    #[test]
    fn duplicate_bundle_age_block_rejected() {
        let data = build_minimal_bundle();
        let age = emit(&0u64).0;
        let age_block_2 = make_block(7, 2, 0, &age);
        let age_block_3 = make_block(7, 3, 0, &age);
        let modified = insert_after_primary(&data, &[&age_block_2, &age_block_3]);
        let Err(err) = parse::parse(Bytes::from(modified)) else {
            panic!("two BundleAge blocks must be rejected");
        };
        assert!(
            matches!(err, Error::DuplicateBlocks(block::Type::BundleAge)),
            "two BundleAge blocks, got: {err:?}"
        );
    }

    // RFC 9171 §4.1: block numbers must be unique within a bundle.
    #[test]
    fn duplicate_block_number_rejected() {
        let data = build_minimal_bundle();
        let block_a = make_block(999, 2, 0, &[0xDE, 0xAD]);
        let block_b = make_block(998, 2, 0, &[0xBE, 0xEF]);
        let modified = insert_after_primary(&data, &[&block_a, &block_b]);
        let Err(err) = parse::parse(Bytes::from(modified)) else {
            panic!("a reused block number must be rejected");
        };
        assert!(
            matches!(err, Error::DuplicateBlockNumber(2)),
            "reused block number, got: {err:?}"
        );
    }

    // RFC 9171 §4.1: the payload block must be the last block of the bundle.
    #[test]
    fn payload_not_final_rejected() {
        let data = build_minimal_bundle();
        let trailing_block = make_block(999, 2, 0, &[0xDE, 0xAD]);
        assert_eq!(data[data.len() - 1], 0xFF, "bundle should end with a break");
        let mut modified = data[..data.len() - 1].to_vec();
        modified.extend_from_slice(&trailing_block);
        modified.push(0xFF);
        let Err(err) = parse::parse(Bytes::from(modified)) else {
            panic!("a block after the payload must be rejected");
        };
        assert!(
            matches!(err, Error::NotCanonical),
            "block after payload, got: {err:?}"
        );
    }

    // RFC 9171 §4.1: every bundle must have a payload block.
    #[test]
    fn missing_payload_rejected() {
        let data = build_minimal_bundle();
        let mut modified = data[..end_of_primary(&data)].to_vec();
        modified.push(0xFF);
        let Err(err) = parse::parse(Bytes::from(modified)) else {
            panic!("a bundle with no payload must be rejected");
        };
        assert!(
            matches!(err, Error::MissingPayload),
            "bundle without payload, got: {err:?}"
        );
    }
}

// RFC 9171 §4.2.1 and §4.2.2.
mod crc_rules {
    use bytes::Bytes;
    use hardy_bpv7::{Error, crc, parse};
    // Aliased: `decode::Error` collides with the bpv7 `Error`, and
    // `encode::Bytes` with `bytes::Bytes`, both imported above.
    use hardy_cbor::{
        decode::Error as CborError,
        encode::{Bytes as CborBytes, emit_array},
    };

    use super::build_minimal_bundle;
    use super::common::insert_after_primary;

    // The CRC value's presence is framed by the block array's arity, so a
    // mismatch is a CBOR arity error wrapped as the block field.
    #[test]
    fn missing_crc_value_rejected() {
        let data = build_minimal_bundle();
        // CRC-16 declared, no sixth element.
        let block = emit_array(Some(5), |a| {
            a.emit(&999u64);
            a.emit(&2u64);
            a.emit(&0u64);
            a.emit(&1u64);
            a.emit(&CborBytes(&[0xDE, 0xAD]));
        });
        let modified = insert_after_primary(&data, &[&block]);
        let Err(Error::InvalidField {
            field: "block",
            source,
        }) = parse::parse(Bytes::from(modified))
        else {
            panic!("a block declaring a CRC but carrying none must be rejected");
        };
        assert!(
            matches!(
                source.as_ref(),
                Error::InvalidCBOR(CborError::AdditionalItems)
            ),
            "missing CRC value, got: {source:?}"
        );
    }

    #[test]
    fn unexpected_crc_value_rejected() {
        let data = build_minimal_bundle();
        // crc_type=none but carries a spurious sixth CRC element.
        let block = emit_array(Some(6), |a| {
            a.emit(&999u64);
            a.emit(&2u64);
            a.emit(&0u64);
            a.emit(&0u64);
            a.emit(&CborBytes(&[0xDE, 0xAD]));
            a.emit(&CborBytes(&[0x00, 0x00]));
        });
        let modified = insert_after_primary(&data, &[&block]);
        let Err(Error::InvalidField {
            field: "block",
            source,
        }) = parse::parse(Bytes::from(modified))
        else {
            panic!("a CRC value with crc_type=none must be rejected");
        };
        assert!(
            matches!(
                source.as_ref(),
                Error::InvalidCBOR(CborError::AdditionalItems)
            ),
            "unexpected CRC value, got: {source:?}"
        );
    }

    // RFC 9171 §4.2.1: only CRC types 0-2 are defined.
    #[test]
    fn unrecognised_crc_type_rejected() {
        let data = build_minimal_bundle();
        let block = emit_array(Some(6), |a| {
            a.emit(&999u64);
            a.emit(&2u64);
            a.emit(&0u64);
            a.emit(&3u64); // CRC type: unrecognised
            a.emit(&CborBytes(&[0xDE, 0xAD]));
            a.emit(&CborBytes(&[0x00, 0x00, 0x00, 0x00]));
        });
        let modified = insert_after_primary(&data, &[&block]);
        let Err(err) = parse::parse(Bytes::from(modified)) else {
            panic!("an unrecognised CRC type must be rejected");
        };
        assert!(
            matches!(err, Error::InvalidCrc(crc::Error::InvalidType(3))),
            "unrecognised CRC type, got: {err:?}"
        );
    }
}

// RFC 9172 §3.8.
mod bpsec_rules {
    use bytes::Bytes;
    use hardy_bpv7::{Error, bpsec, parse};

    use super::build_minimal_bundle;
    use super::common::{insert_after_primary, make_block, make_unknown_context_asb};

    // RFC 9172 §3.8: a BCB targeting the payload must set must_replicate.
    #[test]
    fn bcb_targeting_payload_without_must_replicate_rejected() {
        let data = build_minimal_bundle();
        let bcb = make_block(12, 2, 0, &make_unknown_context_asb(1)); // must_replicate clear
        let modified = insert_after_primary(&data, &[&bcb]);
        let Err(err) = parse::parse(Bytes::from(modified)) else {
            panic!("a BCB targeting the payload without must_replicate must be rejected");
        };
        assert!(
            matches!(err, Error::InvalidBPSec(bpsec::Error::BCBMustReplicate)),
            "BCB without must_replicate, got: {err:?}"
        );
    }

    // RFC 9172 §3.8: a BCB must not target the primary block.
    #[test]
    fn bcb_targeting_primary_block_rejected() {
        let data = build_minimal_bundle();
        let bcb = make_block(12, 2, 0x01, &make_unknown_context_asb(0));
        let modified = insert_after_primary(&data, &[&bcb]);
        let Err(err) = parse::parse(Bytes::from(modified)) else {
            panic!("a BCB targeting the primary block must be rejected");
        };
        assert!(
            matches!(err, Error::InvalidBPSec(bpsec::Error::InvalidBCBTarget)),
            "BCB targeting primary, got: {err:?}"
        );
    }
}
