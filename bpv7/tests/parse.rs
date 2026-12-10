//! Integration tests for the structural parser — `hardy_bpv7::parse`'s
//! public-API acceptance and rejection decisions on wire bytes. Keyed
//! BPSec pipeline composition lives in `tests/checks.rs`; the streaming
//! push-parser in `tests/streaming.rs`.

use core::{iter::repeat_n, num::NonZeroU8};

use bytes::Bytes;
use hardy_bpv7::{
    Error,
    block::{self, ExtensionBlock, Type},
    builder::{self, Builder},
    bundle, crc,
    creation_timestamp::{self, CreationTimestamp},
    eid::{self, Eid, IpnNodeId},
    hop_info::{self, HopInfo},
    parse::{self, PerHopFields, parse},
};
// Aliased: collides with the bpv7 `Error` imported above.
use hardy_cbor::{decode::Error as CborError, encode::emit};
use hex_literal::hex;

mod common;
use self::common::{insert_after_primary, make_block, make_unknown_context_asb};

// Build a minimal valid bundle and return its serialised bytes.
fn build_minimal_bundle() -> Box<[u8]> {
    builder::Builder::new("ipn:1.0".parse().unwrap(), "ipn:2.0".parse().unwrap())
        .with_payload("Hello".as_bytes().into())
        .build(creation_timestamp::CreationTimestamp::now())
        .unwrap()
        .1
}

// RFC 9171 §4.3.2 is categorical for block-type-specific data: "a single
// definite-length CBOR byte string, i.e., a CBOR byte string that is not of
// indefinite length" — a specific override of §4.1's general
// "indefinite-length items are not prohibited" carve-out. The parser rejects
// an indefinite-length data field by design and deliberately does not
// exercise §4.1's "MAY accept ... and transform it into conformant BP
// structure" robustness clause.
#[test]
fn indefinite_length_block_data_is_rejected() {
    // Primary (ipn EIDs, no CRC) + payload block [1, 1, flags 0, crc 0, data]
    // + outer break.
    let definite = hex!(
        "9f88070000820282010282028202018202820201820018281a000f4240"
        // Bundle Age block 2, as no creation time is set (RFC 9171 §4.4.2).
        "85070200004100"
        "85010100004548454c4c4f" // data = definite-length bstr "HELLO"
        "ff"
    );
    // Byte-identical except the payload data is an indefinite-length byte
    // string of two chunks, "HEL" + "LO".
    let indefinite = hex!(
        "9f88070000820282010282028202018202820201820018281a000f4240"
        // Bundle Age block 2, as no creation time is set (RFC 9171 §4.4.2).
        "85070200004100"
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
    // From Stephan Havermans testing. The bundle's primary block has a
    // null source EID and one of its extension blocks has
    // `report_on_failure` set — forbidden by RFC 9171 §4.2.3.
    //
    // `parse` catches this during structural parsing and bails before a
    // `Bundle` is constructed, so the error propagates as a bare
    // `Err(Error::InvalidFlags)`.
    const BUNDLE: &[u8] = &hex!(
        "9f89071844018202820301820100820100821b000000b5998c982b011a000493e042c9f6850602182700458202820200850704010042183485010101004454455354ff"
    );
    assert!(matches!(
        parse::parse(Bytes::from_static(BUNDLE)),
        Err(Error::InvalidFlags)
    ));
}

// RFC 9171 §4.2.3-4/-5 at the parser: a block requesting a report on
// failure is rejected in a null-source bundle and in an administrative
// record, and accepted in an ordinary bundle. The block is spliced into the
// wire bytes, since the builder never emits the forbidden combination; the
// same splice without the flag parses, so a rejection is the flag's alone.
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

// NOTE: LLR 1.1.33 (Bundle Age required when Creation Time is zero) is enforced
// by the BPA rfc9171-filter, not the parser. The parser accepts such bundles for
// compatibility with RFC 9173 test vectors.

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
    // Decode the HopCount block body directly via its bpv7 CBOR type.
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
    // Build a bundle with hop count — verifies HopCount extension is parsed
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

    // HopCount block present (interpretation into a typed field is a
    // hardy-bpa concern — here we just confirm the block parsed).
    assert!(
        parsed
            .bundle
            .blocks
            .values()
            .any(|b| matches!(b.block_type, block::Type::HopCount))
    );

    // Payload block exists
    assert!(parsed.bundle.blocks.contains_key(&1));
}

// Requirement: LLR 1.1.12
#[test]
fn truncated_bundle() {
    let data = build_minimal_bundle();

    // Truncation detection lives at the CBOR layer — test it directly via
    // `parse` rather than the canonicalize/Parsed orchestrators (whose
    // truncation behaviour is just whatever the parser returns). Every
    // truncation point surfaces as a CBOR shortfall.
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

// A truncated payload must not parse as complete. On a short buffer
// parse_blocks leaves the payload block to an unfinished tail and returns Ok;
// parse() must detect and reject it.
#[test]
fn truncated_large_payload() {
    // The payload's tail is unfinished whenever the buffer is truncated.
    let (_, full_data) =
        builder::Builder::new("ipn:1.0".parse().unwrap(), "ipn:2.0".parse().unwrap())
            .with_payload(vec![0xAB_u8; 50_000].as_slice().into())
            .build(creation_timestamp::CreationTimestamp::now())
            .unwrap();

    // Confirm the complete bundle parses successfully.
    assert!(
        parse::parse(Bytes::copy_from_slice(&full_data)).is_ok(),
        "complete large-payload bundle should parse"
    );

    // Truncate to just the primary block + payload block header (well before
    // the payload body ends). parse() must report the shortfall, not Ok.
    let truncated = &full_data[..200];
    assert!(
        matches!(
            parse::parse(Bytes::copy_from_slice(truncated)),
            Err(Error::InvalidCBOR(CborError::NeedMoreData(_)))
        ),
        "truncated large-payload bundle must not parse as complete"
    );
}

// A payload byte-string whose declared length pushes the payload block's
// `extent.end` to exactly `u64::MAX`, leaving no room for the outer break:
// the bundle's length is unrepresentable, so the declaration is refused as
// too big rather than parsed into a bundle whose `encoded_len` overflows.
#[test]
fn crafted_max_extent_payload() {
    let (_, good) = builder::Builder::new("ipn:1.0".parse().unwrap(), "ipn:2.0".parse().unwrap())
        .with_payload("Hi".as_bytes().into())
        .build(creation_timestamp::CreationTimestamp::now())
        .unwrap();

    // Locate the payload block start by parsing — the primary block's size
    // varies with the creation-timestamp encoding, so it can't be hardcoded.
    // Then graft a fresh CRC-32 payload block header (`86 01 01 04 02 5b` + an
    // 8-byte length) declaring a byte string whose length pushes the block's
    // extent.end to exactly u64::MAX:
    //   extent.end = block_start + header(14) + len + crc_trailer(5)
    // so len = u64::MAX - block_start - 19.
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

// An extension block whose declared body pushes its extent past the 256 MiB
// pre-payload bound must be rejected from the declaration alone — a typed
// `PrePayloadTooLarge`, not a `NeedMoreData` invitation to spool a
// quarter-gigabyte the parser must reject anyway. Only a handful of real
// bytes are ever fed.
#[test]
fn oversized_extension_block_rejected_from_declaration() {
    let (_, good) = builder::Builder::new("ipn:1.0".parse().unwrap(), "ipn:2.0".parse().unwrap())
        .with_payload(b"x".as_slice().into())
        .build(creation_timestamp::CreationTimestamp::now())
        .unwrap();

    // Keep the outer array head + primary block, then graft an extension
    // block — array(5)[type=7, num=2, flags=0, crc=none, data=bstr(len)] with
    // the canonical 4-byte length head (256 MiB fits u32): 5 array/field
    // bytes + a 5-byte byte-string head, so the body starts 10 bytes after
    // the block and the extent ends right where the body does (no CRC
    // trailer).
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

// The bound's edge: an extension block whose extent ends exactly at 256 MiB
// is within it (the parse only waits for the missing body), and one byte
// more is refused from the declaration.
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

    // The same graft as above: the body starts 10 bytes after the block and
    // the extent ends where the body does.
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

// The primary block is bounded like the blocks after it: a source EID whose
// text declares 256 MiB is refused from the declaration alone, not met with
// a `NeedMoreData` invitation to buffer it.
#[test]
fn oversized_primary_eid_rejected_from_declaration() {
    let (_, good) = builder::Builder::new(
        "dtn://node/svc".parse().unwrap(),
        "ipn:2.0".parse().unwrap(),
    )
    .with_payload(b"x".as_slice().into())
    .build(creation_timestamp::CreationTimestamp::now())
    .unwrap();

    // Replace the source EID's text head (`//node/svc`, 10 bytes) with a
    // 256 MiB declaration and send nothing past it.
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

    // Trailing data is detected by `parse::finish` (payload extent doesn't
    // reach the end of `data`). The check lives at the structural-parse
    // layer; every higher orchestrator just propagates the resulting
    // `Err(AdditionalData)`.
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
// RFC 9171 §4.1 (normative) requires the bundle to be a CBOR
// indefinite-length array — the only legal outer-array head byte is 0x9F.
// Appendix B's CDDL `bpv7_start = bundle / #6.55799(bundle)` permits a
// self-describing tag wrapper but is explicitly informational and
// subordinate to the textual spec; the parser therefore rejects the tag
// form outright rather than treating it as a non-canonical encoding.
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

    // The tag-wrapped form is rejected by the parse layer's first-byte
    // check (the first byte isn't 0x9F), and the error reports the byte.
    assert!(matches!(
        parse::parse(Bytes::copy_from_slice(&tagged)),
        Err(Error::NotABundle(0xD9))
    ));
}

// RFC 9171 §4.1: the only legal outer-array head byte is 0x9F. The
// first-byte check classifies everything else from that single byte, with
// error variants that carry no owned data — adversarial garbage is rejected
// without a heap allocation. Only the head byte is stamped below; the check
// never reads further.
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

    // A CBOR map head cannot start a bundle at all; the error reports the
    // offending byte.
    data[0] = 0xA1;
    assert!(matches!(
        parse::parse(Bytes::copy_from_slice(&data)),
        Err(Error::NotABundle(0xA1))
    ));
}

// RFC 9171 §4.1 permits no CBOR tags on a block array, so a tag head at a
// block position can never become valid input. The block check refuses a
// tag run from its first byte without reading it — adversarial garbage at
// the BPA's core ingress must not buy per-tag work or a per-tag
// allocation on the reject path (the one constant field-label box
// aside) — and classifies it as the §4.1 violation it is.
// (The bounded-work property itself is not observable from here; this
// pins the classification that provides it.)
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

    // A single tag and a long run classify identically: the check never
    // reads past the first byte of the run.
    for run in [1, 65_536] {
        let mut evil = data[..block_start].to_vec();
        evil.extend(repeat_n(0xC0, run));
        evil.extend_from_slice(&data[block_start..]);

        let Err(Error::InvalidField {
            field: "block",
            source,
        }) = parse::parse(Bytes::from(evil))
        else {
            panic!("a tag run of {run} at a block position must fail the block check");
        };
        assert!(
            matches!(source.as_ref(), Error::NotCanonical),
            "expected NotCanonical, got {source:?}"
        );
    }
}

// The same enforcement covers every scalar field: the canonical field
// helpers refuse a tag run from its first byte, classified as
// `NotCanonical` and labelled with the field it preceded.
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

    // The payload block opens [type, number, ...]: 0x86 (6 items, with
    // CRC) 0x01 0x01. Tag the block number.
    assert_eq!(&data[block_start..block_start + 3], &[0x86, 0x01, 0x01]);
    let mut evil = data.to_vec();
    evil.insert(block_start + 2, 0xC0);

    // Field errors inside a block header carry two labels: the failing
    // field, wrapped again as the failing block.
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

// RFC 9171 Appendix B permits an optional `#6.24` tag (CBOR-embedded
// content) on block-type-specific data — the one grammar position where a
// tag is legal at all. `D8 18` is the only shortest-form head for tag 24,
// so a legally tagged block body must parse, with the data extent
// covering the byte-string contents alone.
#[test]
fn tag24_block_data_is_accepted() {
    // The same primary block as `indefinite_length_block_data_is_rejected`
    // (ipn EIDs, no CRC anywhere, so the payload block can be crafted
    // without recomputing a CRC), with the payload data tagged `#6.24`.
    let tagged = hex!(
        "9f88070000820282010282028202018202820201820018281a000f4240"
        // Bundle Age block 2, as no creation time is set (RFC 9171 §4.4.2).
        "85070200004100"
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

// Appendix B permits `#6.24` and nothing else on block data: any other
// tag head — including tag 24 in a non-shortest form — and any second
// consecutive tag is a §4.1 canonical violation, classified from at most
// three bytes without reading a tag run.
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
            panic!("{why} on block data must fail the block-data check");
        };
        assert!(
            matches!(source.as_ref(), Error::NotCanonical),
            "{why}: expected NotCanonical, got {source:?}"
        );
    }
}

// A buffer ending exactly on the lone `0xD8` of a possible `D8 18`
// (#6.24) block-data head is a truncation, not a canonicality verdict:
// the byte that decides between the two has not arrived yet, so the
// classification must be `NeedMoreData` for a streamed caller to resume.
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

    // Parse and verify CRC type via parse (primary block field).
    let parsed = parse::parse(Bytes::copy_from_slice(&data)).unwrap();
    assert!(
        matches!(parsed.bundle.primary.crc_type, crc::CrcType::CRC16_X25),
        "CRC type should be CRC-16"
    );
}

// Requirement: LLR 1.1.1
#[test]
fn ccsds_compliance() {
    // CCSDS 734.20-O-1 requires BPv7 per RFC 9171:
    // - Indefinite-length outer array
    // - Version 7 in primary block
    // - Valid CRC on primary block
    // - Payload block present
    let data = build_minimal_bundle();

    // Indefinite-length array marker
    assert_eq!(data[0], 0x9F, "Bundle must use indefinite-length array");

    // Break code at end
    assert_eq!(
        data[data.len() - 1],
        0xFF,
        "Bundle must end with break code"
    );

    // Parse and verify structural compliance via primitives.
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

// Requirement: RFC 9171 §4.1 — the payload block is the last block and one
// break byte closes the bundle, so the encoded length is a pure function
// of the block index, for built and parsed bundles alike.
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

// Wire-input structural block rules (RFC 9171 §4.1): duplicate, misnumbered,
// misplaced, and missing blocks. On this API an invalid bundle surfaces as
// `Err(Error::…)` from `parse::parse`; emitting the corresponding
// status-report reason code is the BPA's concern, not the parser's.
mod block_rules {
    use bytes::Bytes;
    use hardy_bpv7::{Error, block, parse};
    use hardy_cbor::encode::emit;

    use super::build_minimal_bundle;
    use super::common::{end_of_primary, insert_after_primary, make_block};

    // RFC 9171 §4.1: at most one payload block, and it must be last. A
    // second payload (block number 1) necessarily leaves a block-number-1
    // block that is not last, which the canonical-form check rejects first.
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

    // RFC 9171 §4.4.1, §4.4.2, and §4.4.3: PreviousNode, BundleAge, and
    // HopCount blocks must not occur more than once.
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

// CRC framing (RFC 9171 §4.2.1 and §4.2.2) through parse::parse.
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

    // A block whose element count contradicts its declared CRC type is a
    // malformed block. On this parser the CRC value's presence is framed by
    // the block array's arity, so a mismatch surfaces at the CBOR layer as
    // an arity mismatch, wrapped as the block field error.
    #[test]
    fn missing_crc_value_rejected() {
        let data = build_minimal_bundle();
        // Declares CRC-16 (crc_type=1) but carries no sixth CRC element.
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

#[test]
fn the_parse_decodes_the_per_hop_blocks() {
    let previous_node: Eid = "ipn:3.0".parse().unwrap();
    let hop_count = HopInfo {
        limit: NonZeroU8::new(30).unwrap(),
        count: 2,
    };
    let (_, data) = Builder::new("ipn:1.0".parse().unwrap(), "ipn:2.0".parse().unwrap())
        .add_extension_block(Type::PreviousNode)
        .unwrap()
        .build(emit(&previous_node).0.into())
        .add_extension_block(Type::BundleAge)
        .unwrap()
        .build(emit(&1_500u64).0.into())
        .with_hop_count(&hop_count)
        .with_payload("Hello".as_bytes().into())
        .build(CreationTimestamp::now())
        .unwrap();

    let parsed = parse(Bytes::from(data)).unwrap();
    assert_eq!(
        parsed.per_hop,
        PerHopFields {
            previous_node: ExtensionBlock::Decoded(previous_node),
            bundle_age: ExtensionBlock::Decoded(1_500.into()),
            hop_count: ExtensionBlock::Decoded(hop_count),
        }
    );
}

// RFC 9171 §5.6 Step 3: a Previous Node, Bundle Age or Hop Count block whose
// data does not decode as §4.4 defines it makes the bundle malformed.
#[test]
fn a_malformed_per_hop_block_is_rejected() {
    let source = |block: Vec<u8>| {
        let data = insert_after_primary(&build_minimal_bundle(), &[&block]);
        match parse(Bytes::from(data)) {
            Err(Error::MalformedBlock {
                block_number: 2,
                block_type,
                source,
            }) => (block_type, *source),
            Err(other) => panic!("a malformed per-hop block is a malformed block 2, got {other:?}"),
            Ok(_) => panic!("a malformed per-hop block must be rejected"),
        }
    };
    // Previous Node data that is not an EID.
    assert!(matches!(
        source(make_block(6, 2, 0, &[0x01])),
        (Type::PreviousNode, Error::InvalidEid(_))
    ));
    // Previous Node data that is not a node ID (§4.4.1): the null endpoint,
    // a dtn endpoint that is not a singleton (§4.2.5.1.1), and a LocalNode
    // EID, which RFC 9758 §5.4 bars from a bundle that leaves its node. The
    // data decodes, so the error is the rule's alone.
    for previous_node in ["dtn:none", "dtn://node/~group", "ipn:!.0"] {
        let previous_node: Eid = previous_node.parse().unwrap();
        let block = make_block(6, 2, 0, &emit(&previous_node).0);
        let data = insert_after_primary(&build_minimal_bundle(), &[&block]);
        assert!(
            matches!(
                parse(Bytes::from(data)),
                Err(Error::InvalidPreviousNodeId(refused)) if refused == previous_node
            ),
            "{previous_node}"
        );
    }
    // Bundle Age data that is not an unsigned integer.
    assert!(matches!(
        source(make_block(7, 2, 0, &[0x61, 0x78])),
        (Type::BundleAge, Error::InvalidCBOR(_))
    ));
    // A hop limit of 0, outside RFC 9171 §4.4.3's 1..=255.
    assert!(matches!(
        source(make_block(10, 2, 0, &[0x82, 0x00, 0x00])),
        (Type::HopCount, Error::InvalidHopLimit(0))
    ));
    // A byte after the data item, of each type.
    let previous_node: Eid = "ipn:3.0".parse().unwrap();
    assert!(matches!(
        source(make_block(
            6,
            2,
            0,
            &[emit(&previous_node).0, vec![0x00]].concat()
        )),
        (
            Type::PreviousNode,
            Error::InvalidEid(eid::Error::InvalidCBOR(CborError::AdditionalItems))
        )
    ));
    assert!(matches!(
        source(make_block(7, 2, 0, &[0x01, 0x00])),
        (
            Type::BundleAge,
            Error::InvalidCBOR(CborError::AdditionalItems)
        )
    ));
    assert!(matches!(
        source(make_block(10, 2, 0, &[0x82, 0x02, 0x01, 0x00])),
        (
            Type::HopCount,
            Error::InvalidCBOR(CborError::AdditionalItems)
        )
    ));
}

// RFC 9171 §4.2.5.2: the EID of any singleton endpoint may serve as a node
// ID, so a Previous Node may name a service. An EID of an unrecognised scheme
// passes, its singleton rule being unknown.
#[test]
fn a_previous_node_naming_a_service_is_accepted() {
    let legacy_ipn = Eid::LegacyIpn {
        fqnn: IpnNodeId {
            allocator_id: 1,
            node_number: 2,
        },
        service_number: 5,
    };
    for previous_node in [
        "ipn:2.5".parse().unwrap(),
        legacy_ipn,
        "dtn://node/service".parse().unwrap(),
        "dtn://node/a~b".parse().unwrap(),
        "unknown(3):h'43010203'".parse().unwrap(),
    ] {
        let block = make_block(6, 2, 0, &emit(&previous_node).0);
        let data = insert_after_primary(&build_minimal_bundle(), &[&block]);
        assert_eq!(
            parse(Bytes::from(data)).unwrap().per_hop.previous_node,
            ExtensionBlock::Decoded(previous_node)
        );
    }
}

// RFC 9171 §4.4.2: a bundle whose creation time is zero MUST carry a Bundle
// Age block. The parse checks its presence, so a BCB-covered one counts.
#[test]
fn a_bundle_without_a_creation_time_needs_a_bundle_age() {
    let primary = hex!("9f88070000820282010282028202018202820201820018281a000f4240");
    let payload = hex!("85010100004548454c4c4f"); // definite-length bstr "HELLO"
    let bundle_with = |blocks: &[&[u8]]| {
        let mut data = primary.to_vec();
        blocks
            .iter()
            .for_each(|block| data.extend_from_slice(block));
        data.extend_from_slice(&payload);
        data.push(0xff);
        parse(Bytes::from(data))
    };
    let bundle_age = make_block(7, 3, 0, &emit(&300u64).0);

    assert!(matches!(bundle_with(&[]), Err(Error::MissingBundleAge)));
    bundle_with(&[&bundle_age]).expect("a Bundle Age block satisfies §4.4.2");
    let bcb = make_block(12, 2, 0, &make_unknown_context_asb(3));
    let parsed = bundle_with(&[&bcb, &bundle_age]).expect("an unreadable one does too");
    assert_eq!(
        parsed.per_hop.bundle_age,
        ExtensionBlock::Encrypted { bcb: 2 }
    );
}

// A per-hop block a BCB covers holds ciphertext, which the parse does not
// decode: it names the BCB, whose acceptor decodes the plaintext. Under a BCB,
// the Hop Count body `a_malformed_per_hop_block_is_rejected` rejects parses.
#[test]
fn a_bcb_covered_per_hop_block_is_not_decoded() {
    let bcb = make_block(12, 2, 0, &make_unknown_context_asb(3));
    for (block_type, per_hop) in [
        (
            6,
            PerHopFields {
                previous_node: ExtensionBlock::Encrypted { bcb: 2 },
                ..PerHopFields::default()
            },
        ),
        (
            7,
            PerHopFields {
                bundle_age: ExtensionBlock::Encrypted { bcb: 2 },
                ..PerHopFields::default()
            },
        ),
        (
            10,
            PerHopFields {
                hop_count: ExtensionBlock::Encrypted { bcb: 2 },
                ..PerHopFields::default()
            },
        ),
    ] {
        let block = make_block(block_type, 3, 0, &[0x82, 0x00, 0x00]);
        let data = insert_after_primary(&build_minimal_bundle(), &[&bcb, &block]);
        let parsed = parse(Bytes::from(data)).expect("the ciphertext is not decoded");
        assert_eq!(parsed.bundle.blocks[&3].bcb, Some(2));
        assert_eq!(parsed.per_hop, per_hop);
    }
}

// Beside a BIB the parse cannot decrypt, a BCB-covered Hop Count may be under
// it, but a Previous Node or Bundle Age block never is: only the forwarder
// that inserted one can source an operation on it, and RFC 9172 §3.9 forbids
// it a BIB and then a BCB on one target.
#[test]
fn an_encrypted_bib_never_covers_a_previous_node_or_bundle_age() {
    let mut blocks = vec![
        make_block(12, 2, 0, &make_unknown_context_asb(3)),
        make_block(11, 3, 0, &[0x00]),
    ];
    for (block_type, block_number) in [(6, 5), (7, 7), (10, 9)] {
        let bcb = make_unknown_context_asb(block_number);
        blocks.push(make_block(12, block_number - 1, 0, &bcb));
        blocks.push(make_block(block_type, block_number, 0, &[0x00]));
    }
    let blocks: Vec<&[u8]> = blocks.iter().map(Vec::as_slice).collect();
    let data = insert_after_primary(&build_minimal_bundle(), &blocks);
    let parsed = parse(Bytes::from(data)).expect("the ciphertext is not decoded");
    assert_eq!(parsed.bundle.blocks[&5].bib, block::BibCoverage::None);
    assert_eq!(parsed.bundle.blocks[&7].bib, block::BibCoverage::None);
    assert_eq!(parsed.bundle.blocks[&9].bib, block::BibCoverage::Maybe);
}

// BPSec target rules (RFC 9172 §3.8) through parse::parse.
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
