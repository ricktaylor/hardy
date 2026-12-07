use bytes::Bytes;
use hardy_bpv7::{
    Error, builder,
    crc::{self, CrcType},
    creation_timestamp, parse,
    parse::{BundleParser, ParserProgress, PayloadTail},
};
use hex_literal::hex;
fn large_payload_bundle() -> Box<[u8]> {
    builder::Builder::new("ipn:1.0".parse().unwrap(), "ipn:2.0".parse().unwrap())
        .with_payload(vec![0xAB_u8; 50_000].as_slice().into())
        .build(creation_timestamp::CreationTimestamp::now())
        .unwrap()
        .1
}

// Callers that do not `finish` bind the parser to `_`.
fn drive_to_partial(
    full: &[u8],
    chunk: usize,
    parser_chunk: usize,
) -> (BundleParser, Bytes, PayloadTail, usize) {
    let mut parser = BundleParser::new(parser_chunk);
    let mut fed = 0;
    for c in full.chunks(chunk) {
        fed += c.len();
        match parser.push(Bytes::copy_from_slice(c)).unwrap() {
            ParserProgress::NeedMore(_) => {}
            ParserProgress::Partial { consumed, tail } => return (parser, consumed, tail, fed),
            ParserProgress::Ready(_) => {
                panic!("a bundle pushed in pieces must reach Partial, not Ready")
            }
        }
    }
    panic!("parser never reached Partial");
}

#[test]
fn large_payload_partial_then_finish() {
    let full = large_payload_bundle();

    // 20-byte chunks make the primary span several pushes; the parser chunk
    // is 256.
    let (parser, consumed, tail, fed) = drive_to_partial(&full, 20, 256);
    assert_eq!(consumed.len(), fed, "consumed is everything pushed so far");
    assert_eq!(
        consumed.as_ref(),
        &full[..fed],
        "consumed is a prefix of the bundle"
    );
    assert_eq!(
        tail.remaining(),
        full.len() as u64 - fed as u64,
        "remaining runs from consumed to the outer break"
    );

    let parsed = parser.finish(consumed).unwrap();
    assert_eq!(parsed.bundle.primary.id.source, "ipn:1.0".parse().unwrap());
    assert_eq!(
        parsed.bundle.primary.destination,
        "ipn:2.0".parse().unwrap()
    );
    assert!(
        parsed.bundle.blocks.contains_key(&0),
        "primary block present"
    );
    let payload = parsed.bundle.blocks.get(&1).expect("payload block present");
    assert_eq!(
        payload.extent.end,
        full.len() as u64 - 1,
        "payload extent claims the full, not-yet-resident block"
    );
}

#[test]
fn partial_tail_drains_and_verifies_crc() {
    let full = large_payload_bundle();
    let (_, _consumed, mut tail, fed) = drive_to_partial(&full, 20, 256);

    let mut complete = false;
    for c in full[fed..].chunks(37) {
        assert!(!complete, "tail reported complete before the last chunk");
        complete = tail.push(c).unwrap();
    }
    assert!(
        complete,
        "tail should complete once the outer break is consumed"
    );
    tail.finish().unwrap();
}

#[test]
fn partial_tail_detects_crc_corruption() {
    let full = large_payload_bundle();
    let (_, _consumed, mut tail, fed) = drive_to_partial(&full, 20, 256);

    // Byte 0 of the tail is inside the payload body.
    let mut corrupt = full[fed..].to_vec();
    corrupt[0] ^= 0xFF;

    let err = tail.push(&corrupt).unwrap_err();
    assert!(
        matches!(err, Error::InvalidCrc(crc::Error::IncorrectCrc)),
        "expected IncorrectCrc, got {err:?}"
    );
}

#[test]
fn partial_tail_detects_truncation() {
    let full = large_payload_bundle();
    let (_, _consumed, mut tail, fed) = drive_to_partial(&full, 20, 256);

    // The CRC tail and the outer break never arrive.
    let tail_bytes = &full[fed..];
    let complete = tail.push(&tail_bytes[..tail_bytes.len() - 4]).unwrap();
    assert!(!complete, "incomplete tail must not report complete");
    assert!(
        matches!(
            tail.finish(),
            Err(Error::InvalidCBOR(hardy_cbor::decode::Error::NeedMoreData(
                _
            )))
        ),
        "truncated tail should finish with NeedMoreData"
    );
}

#[test]
fn partial_tail_rejects_trailing_data() {
    let full = large_payload_bundle();
    let (_, _consumed, mut tail, fed) = drive_to_partial(&full, 20, 256);

    assert!(tail.push(&full[fed..]).unwrap(), "tail should complete");
    let err = tail.push(&[0xFF]).unwrap_err();
    assert!(
        matches!(err, Error::AdditionalData),
        "expected AdditionalData, got {err:?}"
    );
}

// A sender cannot tack a second bundle onto the terminating segment.
#[test]
fn partial_tail_rejects_trailing_in_completing_push() {
    let full = large_payload_bundle();
    let (_, _consumed, mut tail, fed) = drive_to_partial(&full, 20, 256);

    let mut tail_plus_smuggled = full[fed..].to_vec();
    tail_plus_smuggled.push(0xAB); // one extra byte past the outer break
    let err = tail.push(&tail_plus_smuggled).unwrap_err();
    assert!(
        matches!(err, Error::AdditionalData),
        "trailing bytes in the completing push must be rejected, got {err:?}"
    );
}

// The CRC, when present, is computed exactly as the parser does.
fn craft_bundle(crc_type: CrcType, indefinite: bool, body: &[u8]) -> Vec<u8> {
    // The primary's length varies with the timestamp encoding, so the payload
    // start is parsed.
    let minimal = builder::Builder::new("ipn:1.0".parse().unwrap(), "ipn:2.0".parse().unwrap())
        .with_payload(b"x".as_slice().into())
        .build(creation_timestamp::CreationTimestamp::now())
        .unwrap()
        .1;
    let prefix_len = parse::parse(Bytes::copy_from_slice(&minimal))
        .unwrap()
        .bundle
        .blocks
        .get(&1)
        .expect("payload block")
        .extent
        .start as usize;
    let mut out = minimal[..prefix_len].to_vec();

    let mut block = vec![if indefinite {
        0x9F
    } else if matches!(crc_type, CrcType::None) {
        0x85
    } else {
        0x86
    }];
    block.extend_from_slice(&[0x01, 0x01, 0x00, u64::from(crc_type) as u8]);
    let len = body.len();
    if len < 24 {
        block.push(0x40 | len as u8);
    } else if len < 0x100 {
        block.extend_from_slice(&[0x58, len as u8]);
    } else if len < 0x1_0000 {
        block.push(0x59);
        block.extend_from_slice(&(len as u16).to_be_bytes());
    } else if len < 0x1_0000_0000 {
        block.push(0x5A);
        block.extend_from_slice(&(len as u32).to_be_bytes());
    } else {
        block.push(0x5B);
        block.extend_from_slice(&(len as u64).to_be_bytes());
    }
    block.extend_from_slice(body);

    if !matches!(crc_type, CrcType::None) {
        let head = match crc_type {
            CrcType::CRC16_X25 => 0x42,
            CrcType::CRC32_CASTAGNOLI => 0x44,
            _ => unreachable!(),
        };
        // The digest covers the block so far, the head, the zeroed value and
        // any block break.
        let mut digest = crc::Digest::new(crc_type).unwrap();
        digest.push(&block);
        digest.push(&[head]);
        digest.push_zeros();
        if indefinite {
            digest.push(&[0xFF]);
        }
        let value = digest.finalize();
        block.push(head);
        block.extend_from_slice(&value);
    }
    if indefinite {
        block.push(0xFF); // block-level break
    }

    out.extend_from_slice(&block);
    out.push(0xFF); // outer break
    out
}

// Every split through the trailer and the body's end leaves the tail
// incomplete, then complete with its CRC verified.
fn assert_tail_settles_split_anywhere_in_its_trailer(full: &[u8]) {
    // The longest trailer is seven bytes (`44 c0 c1 c2 c3 FF FF`); the eighth
    // split falls in the body.
    for from_end in 1..=8 {
        let (_, _consumed, mut tail, fed) = drive_to_partial(full, 20, 256);
        let rest = &full[fed..];
        let split = rest.len() - from_end;
        assert!(
            !tail.push(&rest[..split]).unwrap(),
            "split {from_end} from the end: the first piece leaves it incomplete"
        );
        assert!(
            tail.push(&rest[split..]).unwrap(),
            "split {from_end} from the end: the second piece completes it"
        );
        tail.finish().unwrap();
    }
}

// The crafted bundle is itself valid.
#[test]
fn crc_none_indefinite_payload() {
    let full = craft_bundle(CrcType::None, true, &vec![0xAB_u8; 50_000]);
    assert!(
        parse::parse(Bytes::copy_from_slice(&full)).is_ok(),
        "craft is a valid bundle"
    );
    assert_tail_settles_split_anywhere_in_its_trailer(&full);
}

#[test]
fn crc32_indefinite_payload() {
    let full = craft_bundle(CrcType::CRC32_CASTAGNOLI, true, &vec![0xCD_u8; 50_000]);
    assert!(
        parse::parse(Bytes::copy_from_slice(&full)).is_ok(),
        "craft is a valid bundle"
    );
    assert_tail_settles_split_anywhere_in_its_trailer(&full);
}

#[test]
fn one_shot_rejects_truncated_large_payload() {
    let full = large_payload_bundle();
    let result = parse::parse(Bytes::copy_from_slice(&full[..500]));
    assert!(
        matches!(
            result,
            Err(Error::InvalidCBOR(hardy_cbor::decode::Error::NeedMoreData(
                _
            )))
        ),
        "expected NeedMoreData truncation"
    );
}
// The ClusterFuzzLite bpa target found this OOM; only a handful of bytes are
// fed.
#[test]
fn hostile_claimed_block_length_bounds_reserve() {
    let full = builder::Builder::new("ipn:1.0".parse().unwrap(), "ipn:2.0".parse().unwrap())
        .with_payload(b"x".as_slice().into())
        .build(creation_timestamp::CreationTimestamp::now())
        .unwrap()
        .1;
    let parsed = {
        let mut p = BundleParser::default();
        let ParserProgress::Ready(whole) = p.push(Bytes::copy_from_slice(&full)).unwrap() else {
            panic!("fixture bundle should parse Ready");
        };
        p.finish(whole).unwrap()
    };
    let prim_end = parsed.bundle.blocks[&0].extent.end as usize;

    // A crafted extension block: array(5)[7, 2, 0, 0, bstr(2^60)].
    let mut crafted = full[..prim_end].to_vec();
    crafted.extend_from_slice(&[0x85, 0x07, 0x02, 0x00, 0x00, 0x5B]);
    crafted.extend_from_slice(&(1u64 << 60).to_be_bytes());

    // Reaching this line means `reserve` did not abort.
    let mut parser = BundleParser::new(4096);
    match parser.push(Bytes::from(crafted)) {
        Ok(ParserProgress::NeedMore(_)) | Err(_) => {}
        Ok(_) => panic!("hostile length should not parse as a complete bundle"),
    }
}

// The streamed twin of the pre-payload bound: never `NeedMore`, however
// chunked.
#[test]
fn oversized_extension_block_rejected_streamed() {
    let full = builder::Builder::new("ipn:1.0".parse().unwrap(), "ipn:2.0".parse().unwrap())
        .with_payload(b"x".as_slice().into())
        .build(creation_timestamp::CreationTimestamp::now())
        .unwrap()
        .1;
    let parsed = {
        let mut p = BundleParser::default();
        let ParserProgress::Ready(whole) = p.push(Bytes::copy_from_slice(&full)).unwrap() else {
            panic!("fixture bundle should parse Ready");
        };
        p.finish(whole).unwrap()
    };
    let prim_end = parsed.bundle.blocks[&0].extent.end;

    // array(5)[7, 2, 0, none, bstr(len)] with a 4-byte length head: the body
    // starts 10 bytes in and the extent ends with it.
    let len: u64 = 256 * 1024 * 1024;
    let mut crafted = full[..usize::try_from(prim_end).unwrap()].to_vec();
    crafted.extend_from_slice(&[0x85, 0x07, 0x02, 0x00, 0x00, 0x5A]);
    crafted.extend_from_slice(&u32::try_from(len).unwrap().to_be_bytes());

    // Small chunks, so the block header itself crosses pushes.
    let mut parser = BundleParser::new(4096);
    let mut result = None;
    for chunk in crafted.chunks(7) {
        match parser.push(Bytes::copy_from_slice(chunk)) {
            Ok(ParserProgress::NeedMore(_)) => {}
            other => {
                result = Some(other);
                break;
            }
        }
    }
    assert!(
        matches!(
            result,
            Some(Err(Error::PrePayloadTooLarge(end))) if end == prim_end + 10 + len
        ),
        "streamed oversized extension block must fail with the typed bound error"
    );
}

// The streamed twin of the primary's bound.
#[test]
fn oversized_primary_eid_rejected_streamed() {
    let full = builder::Builder::new(
        "dtn://node/svc".parse().unwrap(),
        "ipn:2.0".parse().unwrap(),
    )
    .with_payload(b"x".as_slice().into())
    .build(creation_timestamp::CreationTimestamp::now())
    .unwrap()
    .1;
    let text = b"\x6a//node/svc";
    let at = full
        .windows(text.len())
        .position(|w| w == text)
        .expect("source EID text");
    let len: u64 = 256 * 1024 * 1024;
    let mut crafted = full[..at].to_vec();
    crafted.push(0x7A);
    crafted.extend_from_slice(&u32::try_from(len).unwrap().to_be_bytes());
    let body_start = u64::try_from(crafted.len()).unwrap();

    let mut parser = BundleParser::new(4096);
    let mut result = None;
    for chunk in crafted.chunks(7) {
        match parser.push(Bytes::copy_from_slice(chunk)) {
            Ok(ParserProgress::NeedMore(_)) => {}
            other => {
                result = Some(other);
                break;
            }
        }
    }
    assert!(
        matches!(
            result,
            Some(Err(Error::PrePayloadTooLarge(end))) if end == body_start + len
        ),
        "a streamed oversized primary must fail with the typed bound error"
    );
}

// Every chunk boundary lands inside some field, so a `NeedMoreData` misread
// as a structural reject fails here.
fn push_byte_by_byte(full: &[u8]) -> parse::Parsed {
    let mut parser = BundleParser::default();
    for (i, b) in full.iter().enumerate() {
        match parser
            .push(Bytes::copy_from_slice(&[*b]))
            .unwrap_or_else(|e| panic!("push of byte {i} must not hard-fail: {e:?}"))
        {
            ParserProgress::NeedMore(_) => {}
            ParserProgress::Partial { consumed, mut tail } => {
                assert_eq!(consumed.as_ref(), &full[..=i], "consumed is a prefix");
                let rest = &full[i + 1..];
                for (j, b) in rest.iter().enumerate() {
                    let complete = tail
                        .push(&[*b])
                        .unwrap_or_else(|e| panic!("tail byte {j} must not fail: {e:?}"));
                    assert_eq!(complete, j + 1 == rest.len(), "tail byte {j}");
                }
                tail.finish().expect("the tail completes at the last byte");
                return parser.finish(consumed).expect("the headers parse");
            }
            ParserProgress::Ready(_) => {
                panic!("a bundle whose payload has not arrived is not Ready")
            }
        }
    }
    panic!("the parser never reached the payload block");
}

#[test]
fn byte_by_byte_push_streams_the_payload() {
    let full = builder::Builder::new("ipn:1.0".parse().unwrap(), "ipn:2.0".parse().unwrap())
        .with_payload(b"tiny".as_slice().into())
        .build(creation_timestamp::CreationTimestamp::now())
        .unwrap()
        .1;

    let parsed = push_byte_by_byte(&full);
    assert_eq!(parsed.bundle.primary.id.source, "ipn:1.0".parse().unwrap());
}

// A push ending on the lone `0xD8` of a `D8 18` head must be `NeedMore`, not
// `NotCanonical`.
#[test]
fn byte_by_byte_push_of_tag24_block_data_streams_the_payload() {
    // Hardy's encoder never emits `#6.24`, so this is receive-side input by
    // construction.
    let full = hex!(
        "9f88070000820282010282028202018202820201820018281a000f4240"
        "8501010000d8184548454c4c4f"
        "ff"
    );

    let parsed = push_byte_by_byte(&full);
    let payload = parsed.bundle.blocks.get(&1).expect("payload block");
    assert_eq!(payload.payload(&full).expect("payload in bundle"), b"HELLO");
}

fn small_payload_bundle() -> Box<[u8]> {
    builder::Builder::new("ipn:1.0".parse().unwrap(), "ipn:2.0".parse().unwrap())
        .with_payload(vec![0xCD_u8; 1000].as_slice().into())
        .build(creation_timestamp::CreationTimestamp::now())
        .unwrap()
        .1
}

fn assert_short_bundle_is_partial(full: &[u8], short_by: usize) {
    let short = &full[..full.len() - short_by];
    let mut parser = BundleParser::default();
    let ParserProgress::Partial { consumed, tail } = parser
        .push(Bytes::copy_from_slice(short))
        .unwrap_or_else(|e| panic!("short by {short_by}: push must not fail: {e:?}"))
    else {
        panic!("short by {short_by}: a bundle short of its end must be Partial");
    };
    assert_eq!(consumed.as_ref(), short, "short by {short_by}: consumed");
    assert_eq!(
        tail.remaining(),
        short_by as u64,
        "short by {short_by}: remaining is the shortfall"
    );
    assert!(
        matches!(
            tail.finish(),
            Err(Error::InvalidCBOR(hardy_cbor::decode::Error::NeedMoreData(n))) if n == short_by
        ),
        "short by {short_by}: the tail cannot finish"
    );
    let parsed = parser
        .finish(consumed)
        .unwrap_or_else(|e| panic!("short by {short_by}: the headers parse: {e:?}"));
    assert_eq!(parsed.bundle.primary.id.source, "ipn:1.0".parse().unwrap());
}

// Short by less than a chunk (100), at the body's end (6), inside the CRC
// value (3), or by the outer break (1).
#[test]
fn a_short_bundle_is_partial() {
    let full = small_payload_bundle();
    for short_by in [100, 6, 3, 1] {
        assert_short_bundle_is_partial(&full, short_by);
    }
}

// The trailer shapes the Builder never emits.
#[test]
fn a_short_crafted_bundle_is_partial() {
    let empty = craft_bundle(CrcType::None, false, &[]);
    assert!(parse::parse(Bytes::copy_from_slice(&empty)).is_ok());
    assert_short_bundle_is_partial(&empty, 1);

    let indefinite = craft_bundle(CrcType::CRC32_CASTAGNOLI, true, &[0xEF; 1000]);
    assert!(parse::parse(Bytes::copy_from_slice(&indefinite)).is_ok());
    for short_by in [1, 2, 4] {
        assert_short_bundle_is_partial(&indefinite, short_by);
    }
}

#[test]
fn a_short_header_region_needs_more() {
    let full = small_payload_bundle();
    let payload_start = parse::parse(Bytes::copy_from_slice(&full))
        .unwrap()
        .bundle
        .blocks
        .get(&1)
        .expect("payload block")
        .extent
        .start as usize;
    // Only the payload block's array head arrived.
    let short = &full[..payload_start + 1];
    assert!(matches!(
        BundleParser::default().push(Bytes::copy_from_slice(short)),
        Ok(ParserProgress::NeedMore(_))
    ));
}

fn failed_tail(bytes: &[u8]) -> Error {
    let mut parser = BundleParser::default();
    let Ok(ParserProgress::Partial { consumed, tail }) = parser.push(Bytes::copy_from_slice(bytes))
    else {
        panic!("a payload trailer failure must be Partial");
    };
    parser.finish(consumed).expect("the headers parse");
    tail.finish().expect_err("the tail failed")
}

// The CRC-32 trailer is `44 c0 c1 c2 c3 FF`.
#[test]
fn a_trailer_failure_in_the_buffer_is_the_tails() {
    let full = small_payload_bundle();

    let mut bad_crc = full.to_vec();
    let last_crc_byte = bad_crc.len() - 2;
    bad_crc[last_crc_byte] ^= 0xFF;
    assert!(matches!(
        failed_tail(&bad_crc),
        Error::InvalidCrc(crc::Error::IncorrectCrc)
    ));

    let mut trailing = full.to_vec();
    trailing.push(0x00);
    assert!(matches!(failed_tail(&trailing), Error::AdditionalData));

    let mut bad_break = full.to_vec();
    let outer_break = bad_break.len() - 1;
    bad_break[outer_break] = 0x00;
    assert!(matches!(failed_tail(&bad_break), Error::NotCanonical));

    let Ok(ParserProgress::Partial { mut tail, .. }) =
        BundleParser::default().push(Bytes::copy_from_slice(&bad_crc))
    else {
        panic!("a payload trailer failure must be Partial");
    };
    assert!(matches!(
        tail.push(&[]),
        Err(Error::InvalidCrc(crc::Error::IncorrectCrc))
    ));
}

// The tail starts at the trailer, or one byte before it.
#[test]
fn byte_by_byte_push_streams_tiny_payloads() {
    for payload in [&b""[..], b"x"] {
        let full = builder::Builder::new("ipn:1.0".parse().unwrap(), "ipn:2.0".parse().unwrap())
            .with_payload(payload.into())
            .build(creation_timestamp::CreationTimestamp::now())
            .unwrap()
            .1;
        let parsed = push_byte_by_byte(&full);
        assert_eq!(parsed.bundle.blocks[&1].payload(&full), Some(payload));
    }
}

#[test]
fn a_block_after_the_payload_fails_the_tail() {
    let full = small_payload_bundle();
    // array(5)[7, 2, 0, none, empty bstr] before the outer break.
    let mut spliced = full[..full.len() - 1].to_vec();
    spliced.extend_from_slice(&[0x85, 0x07, 0x02, 0x00, 0x00, 0x40, 0xFF]);

    assert!(matches!(failed_tail(&spliced), Error::NotCanonical));

    let (_, _consumed, mut tail, fed) = drive_to_partial(&spliced, 20, 256);
    assert!(matches!(
        tail.push(&spliced[fed..]),
        Err(Error::NotCanonical)
    ));
}
