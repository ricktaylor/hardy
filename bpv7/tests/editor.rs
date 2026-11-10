//! Integration tests for `hardy_bpv7::editor::Editor` and
//! `hardy_bpv7::extension_editor::ExtensionEditor` — building, mutating,
//! and rebuilding bundles through the public API.

use core::{num::NonZeroU8, time::Duration};
use std::collections::{HashMap, HashSet};

use bytes::Bytes;
use hardy_bpv7::{
    Bundle, block,
    bpsec::{
        self, Decrypted, SecurityService, checks::Checked, edit::BPSecEditor, encryptor, key,
        rfc9173::ScopeFlags, signer,
    },
    builder, bundle, crc, creation_timestamp,
    editor::{Chunk, Editor, Error, StreamRebuild},
    eid,
    extension_editor::{self, ExtensionEditor},
    hop_info, parse,
    reader::{self, Reader as _},
};
// Aliased: the parser's error, beside the editor's `Error` imported above.
use hardy_bpv7::Error as Bpv7Error;
// Aliased: the CBOR codec's error, beside the two above.
use hardy_cbor::{
    decode::{Error as CborError, parse_exact},
    encode::emit,
};

mod common;
use self::common::{insert_after_primary, make_block, make_unknown_context_asb, rand_k};

// Build a bundle, parse it, return (bundle, data) ready for editing.
fn make_bundle() -> (Bundle, Box<[u8]>) {
    let (_, data) = builder::Builder::new("ipn:1.0".parse().unwrap(), "ipn:2.0".parse().unwrap())
        .with_report_to("ipn:3.0".parse().unwrap())
        .with_payload("Hello".as_bytes().into())
        .build(creation_timestamp::CreationTimestamp::now())
        .unwrap();
    let bundle = reparse(&data);
    (bundle, data)
}

// Build a bundle with a hop count block, then re-parse to get a fully-parsed
// Bundle with real wire extents.
fn make_bundle_with_hop_count() -> (Bundle, Box<[u8]>) {
    let (_, data) = builder::Builder::new("ipn:1.0".parse().unwrap(), "ipn:2.0".parse().unwrap())
        .with_hop_count(&hop_info::HopInfo {
            limit: NonZeroU8::new(30).unwrap(),
            count: 0,
        })
        .with_payload("Hello".as_bytes().into())
        .build(creation_timestamp::CreationTimestamp::now())
        .unwrap();
    let bundle = reparse(&data);
    (bundle, data)
}

// Build a bundle without a creation time, to which the builder adds a
// Bundle Age block, and return it with that block's number.
fn make_clockless_bundle() -> (Bundle, Box<[u8]>, u64) {
    let (_, data) = builder::Builder::new("ipn:1.0".parse().unwrap(), "ipn:2.0".parse().unwrap())
        .with_payload("Hello".as_bytes().into())
        .build(creation_timestamp::CreationTimestamp::new_sequential())
        .unwrap();
    let bundle = reparse(&data);
    let age_block = *bundle
        .blocks
        .iter()
        .find(|(_, b)| b.block_type == block::Type::BundleAge)
        .expect("the builder adds a Bundle Age block")
        .0;
    (bundle, data, age_block)
}

// Edit a bundle, rebuild, re-parse, and return the parsed Bundle.
fn reparse(data: &[u8]) -> Bundle {
    parse::parse(Bytes::copy_from_slice(data))
        .unwrap_or_else(|e| panic!("the rebuilt bundle must re-parse: {e:?}"))
        .bundle
}

#[test]
fn no_op_rebuild() {
    let (bundle, data) = make_bundle();
    let new_data = Editor::new(&bundle, &data)
        .rebuild()
        .map(|c| Chunk::flatten(c, &data))
        .unwrap();
    let reparsed = reparse(&new_data);
    assert_eq!(reparsed.primary.id.source, bundle.primary.id.source);
    assert_eq!(reparsed.primary.destination, bundle.primary.destination);
}

#[test]
fn change_destination() {
    let (bundle, data) = make_bundle();
    let new_dest: eid::Eid = "ipn:99.0".parse().unwrap();
    let mut editor = Editor::new(&bundle, &data);
    editor.set_destination(new_dest.clone()).unwrap();
    let new_data = editor.rebuild().map(|c| Chunk::flatten(c, &data)).unwrap();
    let reparsed = reparse(&new_data);
    assert_eq!(reparsed.primary.destination, new_dest);
    assert_eq!(reparsed.primary.id.source, bundle.primary.id.source);
}

#[test]
fn change_source() {
    let (bundle, data) = make_bundle();
    let new_src: eid::Eid = "ipn:50.0".parse().unwrap();
    let mut editor = Editor::new(&bundle, &data);
    editor.set_source(new_src.clone()).unwrap();
    let new_data = editor.rebuild().map(|c| Chunk::flatten(c, &data)).unwrap();
    let reparsed = reparse(&new_data);
    assert_eq!(reparsed.primary.id.source, new_src);
}

#[test]
fn change_report_to() {
    let (bundle, data) = make_bundle();
    let new_rt: eid::Eid = "ipn:77.0".parse().unwrap();
    let mut editor = Editor::new(&bundle, &data);
    editor.set_report_to(new_rt.clone()).unwrap();
    let new_data = editor.rebuild().map(|c| Chunk::flatten(c, &data)).unwrap();
    let reparsed = reparse(&new_data);
    assert_eq!(reparsed.primary.report_to, new_rt);
}

#[test]
fn change_lifetime() {
    let (bundle, data) = make_bundle();
    let new_lifetime = Duration::from_secs(7200);
    let mut editor = Editor::new(&bundle, &data);
    editor.set_lifetime(new_lifetime).unwrap();
    let new_data = editor.rebuild().map(|c| Chunk::flatten(c, &data)).unwrap();
    let reparsed = reparse(&new_data);
    assert_eq!(reparsed.primary.lifetime, new_lifetime);
}

#[test]
fn change_crc_type() {
    let (bundle, data) = make_bundle();
    let mut editor = Editor::new(&bundle, &data);
    editor.set_bundle_crc_type(crc::CrcType::CRC16_X25).unwrap();
    let new_data = editor.rebuild().map(|c| Chunk::flatten(c, &data)).unwrap();
    let reparsed = reparse(&new_data);
    assert!(matches!(reparsed.primary.crc_type, crc::CrcType::CRC16_X25));
}

#[test]
fn add_extension_block() {
    let (bundle, data) = make_bundle();
    let mut editor = Editor::new(&bundle, &data);
    editor
        .push_block(block::Type::Unrecognised(200))
        .unwrap()
        .with_data((&[0xCA, 0xFE][..]).into())
        .rebuild();
    let new_data = editor.rebuild().map(|c| Chunk::flatten(c, &data)).unwrap();
    let reparsed = reparse(&new_data);
    assert!(reparsed.blocks.contains_key(&2));
}

#[test]
fn remove_extension_block() {
    let (bundle, data) = make_bundle_with_hop_count();
    let hop_block = bundle
        .blocks
        .iter()
        .find(|(_, b)| matches!(b.block_type, block::Type::HopCount))
        .map(|(n, _)| *n)
        .expect("Should have hop count block");

    let mut editor = Editor::new(&bundle, &data);
    editor.remove_block(hop_block).unwrap();
    let new_data = editor.rebuild().map(|c| Chunk::flatten(c, &data)).unwrap();
    let reparsed = reparse(&new_data);
    // Verify the HopCount block was removed (extension-field
    // interpretation is a hardy-bpa concern now — check block types).
    assert!(
        !reparsed
            .blocks
            .values()
            .any(|b| matches!(b.block_type, block::Type::HopCount))
    );
}

#[test]
fn cannot_remove_payload() {
    let (bundle, data) = make_bundle();
    let mut editor = Editor::new(&bundle, &data);
    let result = editor.remove_block(1);
    assert!(matches!(result, Err(Error::PayloadBlock)));
}

#[test]
fn cannot_remove_primary() {
    let (bundle, data) = make_bundle();
    let mut editor = Editor::new(&bundle, &data);
    let result = editor.remove_block(0);
    assert!(matches!(result, Err(Error::PrimaryBlock)));
}

#[test]
fn cannot_add_duplicate_hop_count() {
    let (bundle, data) = make_bundle_with_hop_count();
    let mut editor = Editor::new(&bundle, &data);
    let result = editor.push_block(block::Type::HopCount);
    assert!(matches!(result, Err(Error::IllegalDuplicate(_))));
}

#[test]
fn multiple_primary_changes() {
    let (bundle, data) = make_bundle();
    let new_dest: eid::Eid = "ipn:99.0".parse().unwrap();
    let new_lifetime = Duration::from_secs(600);
    let mut editor = Editor::new(&bundle, &data);
    editor.set_destination(new_dest.clone()).unwrap();
    editor.set_lifetime(new_lifetime).unwrap();
    let new_data = editor.rebuild().map(|c| Chunk::flatten(c, &data)).unwrap();
    let reparsed = reparse(&new_data);
    assert_eq!(reparsed.primary.destination, new_dest);
    assert_eq!(reparsed.primary.lifetime, new_lifetime);
    assert_eq!(reparsed.primary.id.source, bundle.primary.id.source);
}

#[test]
fn insert_new_block_type() {
    let (bundle, data) = make_bundle();
    let mut editor = Editor::new(&bundle, &data);
    editor
        .insert_block(block::Type::Unrecognised(200))
        .unwrap()
        .with_data((&[0x01, 0x02][..]).into())
        .rebuild();
    let new_data = editor.rebuild().map(|c| Chunk::flatten(c, &data)).unwrap();
    let reparsed = reparse(&new_data);
    assert!(reparsed.blocks.contains_key(&2));
}

/// Asserts that the Bundle returned by `rebuild_bundle()` matches a fresh
/// parse of the same data — same block set, same extents, same primary
/// block fields.
fn assert_rebuild_matches_parse(bundle: &Bundle, data: &[u8]) {
    let reparsed = reparse(data);

    // Primary block fields
    assert_eq!(bundle.primary.id.source, reparsed.primary.id.source);
    assert_eq!(bundle.primary.id.timestamp, reparsed.primary.id.timestamp);
    assert_eq!(
        bundle.primary.id.fragment_info,
        reparsed.primary.id.fragment_info
    );
    assert_eq!(bundle.primary.destination, reparsed.primary.destination);
    assert_eq!(bundle.primary.report_to, reparsed.primary.report_to);
    assert_eq!(bundle.primary.lifetime, reparsed.primary.lifetime);
    assert!(
        matches!(
            (&bundle.primary.crc_type, &reparsed.primary.crc_type),
            (crc::CrcType::None, crc::CrcType::None)
                | (crc::CrcType::CRC16_X25, crc::CrcType::CRC16_X25)
                | (
                    crc::CrcType::CRC32_CASTAGNOLI,
                    crc::CrcType::CRC32_CASTAGNOLI
                )
        ),
        "CRC type mismatch"
    );
    // Equality compares the encoding, so canonical form is checked apart:
    // the rebuilt view holds what the bytes hold, not an alias of it.
    assert!(
        bundle.primary.flags.is_canonical(),
        "primary flags not canonical"
    );
    assert_eq!(bundle.primary.flags, reparsed.primary.flags);

    // Same set of block numbers
    assert_eq!(
        bundle.blocks.keys().collect::<HashSet<_>>(),
        reparsed.blocks.keys().collect::<HashSet<_>>(),
        "Block sets differ"
    );

    // Block fields match and ranges index validly into the data
    for (block_number, block) in &bundle.blocks {
        let reparsed_block = reparsed.blocks.get(block_number).unwrap();
        assert!(
            block.block_type.is_canonical() && block.flags.is_canonical(),
            "Block {block_number} type or flags not canonical"
        );
        assert_eq!(
            block.block_type, reparsed_block.block_type,
            "Block {block_number} type mismatch"
        );
        assert_eq!(
            block.flags, reparsed_block.flags,
            "Block {block_number} flags mismatch"
        );
        assert!(
            matches!(
                (&block.crc_type, &reparsed_block.crc_type),
                (crc::CrcType::None, crc::CrcType::None)
                    | (crc::CrcType::CRC16_X25, crc::CrcType::CRC16_X25)
                    | (
                        crc::CrcType::CRC32_CASTAGNOLI,
                        crc::CrcType::CRC32_CASTAGNOLI
                    )
            ),
            "Block {block_number} CRC type mismatch"
        );
        assert_eq!(
            block.bib, reparsed_block.bib,
            "Block {block_number} BIB coverage mismatch"
        );
        assert_eq!(
            block.bcb, reparsed_block.bcb,
            "Block {block_number} BCB mismatch"
        );
        assert_eq!(
            block.extent, reparsed_block.extent,
            "Block {block_number} extent mismatch"
        );
        assert_eq!(
            block.data, reparsed_block.data,
            "Block {block_number} data range mismatch"
        );
        assert!(
            block.extent.end <= data.len() as u64,
            "Block {block_number} extent exceeds data length"
        );
        assert!(
            block.data.end <= data.len() as u64,
            "Block {block_number} data range exceeds data length"
        );
    }
}

#[test]
fn rebuild_bundle_no_op() {
    let (bundle, data) = make_bundle();
    let (new_bundle, new_data) = Editor::new(&bundle, &data)
        .rebuild_bundle()
        .map(|(b, c)| (b, Chunk::flatten(c, &data)))
        .unwrap();
    assert_rebuild_matches_parse(&new_bundle, &new_data);
}

#[test]
fn rebuild_bundle_change_destination() {
    let (bundle, data) = make_bundle();
    let new_dest: eid::Eid = "ipn:99.0".parse().unwrap();
    let mut editor = Editor::new(&bundle, &data);
    editor.set_destination(new_dest.clone()).unwrap();
    let (new_bundle, new_data) = editor
        .rebuild_bundle()
        .map(|(b, c)| (b, Chunk::flatten(c, &data)))
        .unwrap();
    assert_eq!(new_bundle.primary.destination, new_dest);
    assert_eq!(new_bundle.primary.id.source, bundle.primary.id.source);
    assert_rebuild_matches_parse(&new_bundle, &new_data);
}

// The owner editor canonicalizes the flags it is handed, so the `Bundle`
// `rebuild_bundle()` returns holds what the bytes hold: the admin-record
// bit carried in `unrecognised` makes an administrative record while a
// genuinely unrecognised bit passes through, and `report_on_failure`'s bit
// makes an inserted block report.
#[test]
fn rebuild_bundle_canonicalizes_flag_aliases() {
    let (bundle, data) = make_bundle();
    let aliased = bundle::Flags {
        unrecognised: (1 << 1) | (1 << 24),
        ..Default::default()
    };
    let mut editor = Editor::new(&bundle, &data);
    editor.set_bundle_flags(aliased).unwrap();
    let (new_bundle, new_data) = editor
        .rebuild_bundle()
        .map(|(b, c)| (b, Chunk::flatten(c, &data)))
        .unwrap();
    assert!(new_bundle.primary.flags.is_admin_record);
    assert_eq!(new_bundle.primary.flags.unrecognised, 1 << 24);
    assert_rebuild_matches_parse(&new_bundle, &new_data);

    let mut editor = Editor::new(&bundle, &data);
    let block = editor.insert_block(block::Type::Unrecognised(200)).unwrap();
    let inserted = block.block_number();
    block
        .with_flags(block::Flags {
            unrecognised: 1 << 1,
            ..Default::default()
        })
        .with_data((&[0x01, 0x02][..]).into())
        .rebuild();
    let (new_bundle, new_data) = editor
        .rebuild_bundle()
        .map(|(b, c)| (b, Chunk::flatten(c, &data)))
        .unwrap();
    assert!(new_bundle.blocks[&inserted].flags.report_on_failure);
    assert!(new_bundle.blocks[&inserted].flags.is_canonical());
    assert_eq!(
        new_bundle.blocks[&inserted].flags,
        reparse(&new_data).blocks[&inserted].flags
    );
}

#[test]
fn rebuild_bundle_multiple_primary_changes() {
    let (bundle, data) = make_bundle();
    let new_dest: eid::Eid = "ipn:99.0".parse().unwrap();
    let new_lifetime = Duration::from_secs(600);
    let mut editor = Editor::new(&bundle, &data);
    editor.set_destination(new_dest.clone()).unwrap();
    editor.set_lifetime(new_lifetime).unwrap();
    let (new_bundle, new_data) = editor
        .rebuild_bundle()
        .map(|(b, c)| (b, Chunk::flatten(c, &data)))
        .unwrap();
    assert_eq!(new_bundle.primary.destination, new_dest);
    assert_eq!(new_bundle.primary.lifetime, new_lifetime);
    assert_rebuild_matches_parse(&new_bundle, &new_data);
}

#[test]
fn rebuild_bundle_add_block() {
    let (bundle, data) = make_bundle();
    let mut editor = Editor::new(&bundle, &data);
    editor
        .push_block(block::Type::Unrecognised(200))
        .unwrap()
        .with_data((&[0xCA, 0xFE][..]).into())
        .rebuild();
    let (new_bundle, new_data) = editor
        .rebuild_bundle()
        .map(|(b, c)| (b, Chunk::flatten(c, &data)))
        .unwrap();
    assert!(new_bundle.blocks.contains_key(&2));
    assert_rebuild_matches_parse(&new_bundle, &new_data);
}

#[test]
fn rebuild_bundle_remove_block() {
    let (bundle, data) = make_bundle_with_hop_count();
    let hop_block = bundle
        .blocks
        .iter()
        .find(|(_, b)| matches!(b.block_type, block::Type::HopCount))
        .map(|(n, _)| *n)
        .expect("Should have hop count block");

    let mut editor = Editor::new(&bundle, &data);
    editor.remove_block(hop_block).unwrap();
    let (new_bundle, new_data) = editor
        .rebuild_bundle()
        .map(|(b, c)| (b, Chunk::flatten(c, &data)))
        .unwrap();
    assert!(!new_bundle.blocks.contains_key(&hop_block));
    assert_rebuild_matches_parse(&new_bundle, &new_data);
}

#[test]
fn flatten_inplace_no_op() {
    let (bundle, data) = make_bundle();
    let flattened = Editor::new(&bundle, &data)
        .rebuild()
        .map(|c| Chunk::flatten(c, &data))
        .unwrap();
    let chunks = Editor::new(&bundle, &data).rebuild().unwrap();
    let mut inplace = data.to_vec();
    Chunk::flatten_inplace(chunks, &mut inplace);
    assert_eq!(&*flattened, &*inplace);
}

#[test]
fn flatten_inplace_change_destination() {
    let (bundle, data) = make_bundle();
    let new_dest: eid::Eid = "ipn:99.0".parse().unwrap();

    let mut editor = Editor::new(&bundle, &data);
    editor.set_destination(new_dest.clone()).unwrap();
    let flattened = editor.rebuild().map(|c| Chunk::flatten(c, &data)).unwrap();

    let mut editor = Editor::new(&bundle, &data);
    editor.set_destination(new_dest).unwrap();
    let chunks = editor.rebuild().unwrap();
    let mut inplace = data.to_vec();
    Chunk::flatten_inplace(chunks, &mut inplace);
    assert_eq!(&*flattened, &*inplace);
}

#[test]
fn flatten_inplace_add_block() {
    let (bundle, data) = make_bundle();

    let mut editor = Editor::new(&bundle, &data);
    editor
        .push_block(block::Type::Unrecognised(200))
        .unwrap()
        .with_data((&[0xCA, 0xFE][..]).into())
        .rebuild();
    let flattened = editor.rebuild().map(|c| Chunk::flatten(c, &data)).unwrap();

    let mut editor = Editor::new(&bundle, &data);
    editor
        .push_block(block::Type::Unrecognised(200))
        .unwrap()
        .with_data((&[0xCA, 0xFE][..]).into())
        .rebuild();
    let chunks = editor.rebuild().unwrap();
    let mut inplace = data.to_vec();
    Chunk::flatten_inplace(chunks, &mut inplace);
    assert_eq!(&*flattened, &*inplace);
}

#[test]
fn flatten_inplace_remove_block() {
    let (bundle, data) = make_bundle_with_hop_count();
    let hop_block = bundle
        .blocks
        .iter()
        .find(|(_, b)| matches!(b.block_type, block::Type::HopCount))
        .map(|(n, _)| *n)
        .expect("Should have hop count block");

    let mut editor = Editor::new(&bundle, &data);
    editor.remove_block(hop_block).unwrap();
    let flattened = editor.rebuild().map(|c| Chunk::flatten(c, &data)).unwrap();

    let mut editor = Editor::new(&bundle, &data);
    editor.remove_block(hop_block).unwrap();
    let chunks = editor.rebuild().unwrap();
    let mut inplace = data.to_vec();
    Chunk::flatten_inplace(chunks, &mut inplace);
    assert_eq!(&*flattened, &*inplace);
}

// `flatten` is `flatten_head` with the break: a streamed rebuild's header
// region, which the caller continues, is the flattened bundle up to its
// end.
#[test]
fn flatten_is_flatten_head_with_the_break() {
    let (bundle, data) = make_bundle_with_hop_count();
    let hop_block = bundle
        .blocks
        .iter()
        .find(|(_, b)| matches!(b.block_type, block::Type::HopCount))
        .map(|(n, _)| *n)
        .expect("Should have hop count block");
    let rebuild = || {
        let mut editor = Editor::new(&bundle, &data);
        editor.remove_block(hop_block).unwrap();
        editor.rebuild().unwrap()
    };

    let mut head = Chunk::flatten_head(rebuild(), &data);
    assert_eq!(head.first(), Some(&0x9F));
    head.push(0xFF);
    assert_eq!(Chunk::flatten(rebuild(), &data).as_ref(), head.as_slice());
}

#[test]
fn flatten_inplace_mixed_shift() {
    let long: eid::Eid = "dtn://a-long-destination-endpoint.example.org/svc"
        .parse()
        .unwrap();
    let (_, data) = builder::Builder::new("ipn:1.0".parse().unwrap(), long)
        .with_hop_count(&hop_info::HopInfo {
            limit: NonZeroU8::new(30).unwrap(),
            count: 1,
        })
        .with_payload("payload-bytes-here".as_bytes().into())
        .build(creation_timestamp::CreationTimestamp::now())
        .unwrap();
    let bundle = reparse(&data);
    let short: eid::Eid = "ipn:2.0".parse().unwrap();

    let mut editor = Editor::new(&bundle, &data);
    editor.set_destination(short.clone()).unwrap();
    editor
        .push_block(block::Type::PreviousNode)
        .unwrap()
        .with_data(vec![0xAA; 64].into())
        .rebuild();
    let flattened = editor.rebuild().map(|c| Chunk::flatten(c, &data)).unwrap();

    let mut editor = Editor::new(&bundle, &data);
    editor.set_destination(short).unwrap();
    editor
        .push_block(block::Type::PreviousNode)
        .unwrap()
        .with_data(vec![0xAA; 64].into())
        .rebuild();
    let chunks = editor.rebuild().unwrap();
    let mut inplace = data.to_vec();
    Chunk::flatten_inplace(chunks, &mut inplace);
    assert_eq!(&*flattened, &*inplace);
}

// R-3: Editor::remove_block must reject a security block (BIB/BCB). Removing a
// BCB directly would leave its targets holding ciphertext with no covering BCB
// (ciphertext surfaced as plaintext on reparse); removing a BIB would silently
// strip integrity. Security blocks are managed only via Signer/Encryptor
// (remove_integrity/remove_encryption), as push/insert/update_block also enforce.
#[test]
fn remove_block_rejects_security_block() {
    let (_, bundle_bytes) =
        builder::Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
            .with_payload(b"remove-bib test".as_slice().into())
            .build(creation_timestamp::CreationTimestamp::now())
            .unwrap();
    let bundle = reparse(&bundle_bytes);

    let kek: key::Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "HS256+A128KW",
        "key_ops": ["sign", "verify", "wrapKey", "unwrapKey"],
        "k": rand_k(16)
    }))
    .unwrap();

    let mut signer = signer::Signer::new(&bundle, &bundle_bytes);
    signer
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(ScopeFlags::default()),
            "ipn:2.1".parse().unwrap(),
            &kek,
        )
        .expect("Failed to sign");
    let signed_bytes = signer.rebuild().expect("Failed to rebuild");

    let signed = reparse(&signed_bytes);
    let bib_num = signed
        .blocks
        .iter()
        .find(|(_, b)| matches!(b.block_type, block::Type::BlockIntegrity))
        .map(|(n, _)| *n)
        .expect("Signed bundle should contain a BIB block");

    let mut editor = Editor::new(&signed, &signed_bytes);
    let result = editor.remove_block(bib_num);
    assert!(
        matches!(result, Err(Error::SecurityBlock)),
        "remove_block must reject a BIB block with Error::SecurityBlock"
    );
}

// A primary edit is refused while a BIB covers the primary block, including
// after another target was stripped from that BIB: the strip rewrites the
// BIB, but the primary stays under it, and the edit would break the result.
#[test]
fn primary_edit_refused_while_a_bib_covers_it() {
    let (bundle, data, hop_count, _, _) = make_signed_hop_count(true, shared(false));
    let new_dest: eid::Eid = "ipn:9.0".parse().unwrap();

    let mut editor = Editor::new(&bundle, &data);
    assert!(matches!(
        editor.set_destination(new_dest.clone()),
        Err(Error::PrimaryBlockHasBib)
    ));

    let mut stripped = Editor::new(&bundle, &data);
    stripped
        .update_block(hop_count)
        .unwrap()
        .with_data(
            emit(&hop_info::HopInfo {
                limit: NonZeroU8::new(30).unwrap(),
                count: 1,
            })
            .0
            .into(),
        )
        .rebuild();
    assert!(matches!(
        stripped.set_destination(new_dest),
        Err(Error::PrimaryBlockHasBib)
    ));
}

// `remove_integrity(0)` releases the primary block for editing. The BIB
// keeps the Hop Count's operation, whose scope leaves the primary block
// out, so it still verifies after the edit.
#[test]
fn remove_integrity_releases_the_primary() {
    let (bundle, data, hop_count, bib, key) = make_signed_hop_count(true, shared(false));
    let new_dest: eid::Eid = "ipn:9.0".parse().unwrap();

    let mut editor = Editor::new(&bundle, &data);
    editor.remove_integrity(0).unwrap();
    editor.set_destination(new_dest.clone()).unwrap();
    let edited = editor
        .rebuild()
        .map(|c| Chunk::flatten(c, &data))
        .expect("rebuild the edited bundle");
    let parse::Parsed {
        data: edited,
        bundle: edited_bundle,
        ..
    } = parse::parse(Bytes::copy_from_slice(&edited)).expect("parse the edited bundle");
    assert_eq!(edited_bundle.primary.destination, new_dest);
    assert_eq!(edited_bundle.blocks[&0].bib, block::BibCoverage::None);
    assert_eq!(
        edited_bundle.blocks[&hop_count].bib,
        block::BibCoverage::Some(bib)
    );
    common::verify_all_bibs(&edited, &key::KeySet::new(vec![key]))
        .expect("the Hop Count's operation verifies");
}

// Removing the BIB through `BPSecEditor::remove_blocks` releases the
// primary block too, with no key: the BIB is not encrypted. The primary
// keeps the CRC it was built with, which signing left in place.
#[test]
fn removing_the_bib_releases_the_primary() {
    let (bundle, data, _, bib, _) = make_signed_hop_count(true, shared(false));
    let new_dest: eid::Eid = "ipn:9.0".parse().unwrap();
    let crc_type = bundle.primary.crc_type;
    assert_ne!(
        crc_type,
        crc::CrcType::None,
        "precondition: signing the primary keeps its CRC"
    );

    let mut editor = Editor::new(&bundle, &data);
    let removed = editor
        .remove_blocks(&HashSet::from([bib]))
        .expect("remove the BIB");
    assert_eq!(removed, HashSet::from([bib]));
    editor.set_destination(new_dest.clone()).unwrap();
    let edited = editor
        .rebuild()
        .map(|c| Chunk::flatten(c, &data))
        .expect("rebuild the edited bundle");
    let edited = reparse(&edited);
    assert_eq!(edited.primary.destination, new_dest);
    assert_eq!(edited.primary.crc_type, crc_type);
}

// A primary edit is refused while an operation on another target has the
// primary block in its scope, as RFC 9173's default scope does, though no
// BIB targets the primary; a scope without it lets the edit through.
#[test]
fn primary_edit_refused_under_a_bib_scope_that_includes_it() {
    let new_dest: eid::Eid = "ipn:9.0".parse().unwrap();

    let (bundle, data, _, bib, _) = make_signed_hop_count(false, ScopeFlags::default());
    let mut editor = Editor::new(&bundle, &data);
    assert!(matches!(
        editor.set_destination(new_dest.clone()),
        Err(Error::PrimaryInSecurityScope(n)) if n == bib
    ));

    let (bundle, data, _, _, _) = make_signed_hop_count(false, primary_excluded());
    let mut editor = Editor::new(&bundle, &data);
    editor.set_destination(new_dest.clone()).unwrap();
    let edited = editor
        .rebuild()
        .map(|c| Chunk::flatten(c, &data))
        .expect("rebuild the edited bundle");
    assert_eq!(reparse(&edited).primary.destination, new_dest);
}

// A BCB's AAD scope counts the same way.
#[test]
fn primary_edit_refused_under_a_bcb_scope_that_includes_it() {
    let new_dest: eid::Eid = "ipn:9.0".parse().unwrap();
    let (bundle, data) = make_bundle();

    let (encrypted, bytes) = encrypt_scoped(&bundle, &data, 1, &aes_key(), ScopeFlags::default());
    let bcb = *encrypted
        .blocks
        .iter()
        .find(|(_, b)| b.block_type == block::Type::BlockSecurity)
        .expect("the bundle carries a BCB")
        .0;
    let mut editor = Editor::new(&encrypted, &bytes);
    assert!(matches!(
        editor.set_destination(new_dest.clone()),
        Err(Error::PrimaryInSecurityScope(n)) if n == bcb
    ));

    let (encrypted, bytes) = encrypt_scoped(&bundle, &data, 1, &aes_key(), primary_excluded());
    let mut editor = Editor::new(&encrypted, &bytes);
    editor.set_destination(new_dest).unwrap();
}

// An unrecognised security context cannot say what its scope covers, so its
// operation counts as including the primary.
#[test]
fn an_unrecognised_context_refuses_primary_edits() {
    let (_, data) = make_bundle();
    let bib = make_block(11, 2, 0, &make_unknown_context_asb(1));
    let spliced = insert_after_primary(&data, &[&bib]);
    let bundle = reparse(&spliced);
    let mut editor = Editor::new(&bundle, &spliced);
    assert!(matches!(
        editor.set_destination("ipn:9.0".parse().unwrap()),
        Err(Error::PrimaryInSecurityScope(2))
    ));

    // A BCB in an unrecognised context counts the same way (a payload BCB
    // must replicate).
    let bcb = make_block(12, 2, 0x01, &make_unknown_context_asb(1));
    let spliced = insert_after_primary(&data, &[&bcb]);
    let bundle = reparse(&spliced);
    let mut editor = Editor::new(&bundle, &spliced);
    assert!(matches!(
        editor.set_destination("ipn:9.0".parse().unwrap()),
        Err(Error::PrimaryInSecurityScope(2))
    ));
}

// Two security blocks scope the primary: the refusal names the lowest.
#[test]
fn primary_edit_refusal_names_the_lowest_scoping_block() {
    let (bundle, data) = make_bundle_with_hop_count();
    let hop = *bundle
        .blocks
        .iter()
        .find(|(_, b)| b.block_type == block::Type::HopCount)
        .expect("the bundle carries a Hop Count block")
        .0;
    let (payload_key, hop_key) = (hs256_key(), hs256_key());
    let context = signer::Context::HMAC_SHA2(ScopeFlags::default());
    let mut signer = signer::Signer::new(&bundle, &data);
    signer
        .sign_block(1, context.clone(), "ipn:2.1".parse().unwrap(), &payload_key)
        .expect("sign the payload");
    signer
        .sign_block(hop, context, "ipn:3.1".parse().unwrap(), &hop_key)
        .expect("sign the hop count");
    let signed_bytes = signer.rebuild().expect("rebuild signed");
    let signed = reparse(&signed_bytes);
    let bibs: Vec<u64> = signed
        .blocks
        .iter()
        .filter(|(_, b)| b.block_type == block::Type::BlockIntegrity)
        .map(|(n, _)| *n)
        .collect();
    assert_eq!(bibs.len(), 2, "precondition: one BIB per source");
    let lowest = *bibs.iter().min().unwrap();

    let mut editor = Editor::new(&signed, &signed_bytes);
    assert!(matches!(
        editor.set_destination("ipn:9.0".parse().unwrap()),
        Err(Error::PrimaryInSecurityScope(n)) if n == lowest
    ));
}

// "Remaining" is judged after the session's removals: once the BIB whose
// scope includes the primary is removed, the same editor edits the primary.
#[test]
fn primary_edit_allowed_once_the_scoping_bib_is_removed() {
    let (bundle, data) = make_bundle();
    let sign_key = hs256_key();
    let mut signer = signer::Signer::new(&bundle, &data);
    signer
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(ScopeFlags::default()),
            "ipn:2.1".parse().unwrap(),
            &sign_key,
        )
        .expect("sign the payload");
    let signed_bytes = signer.rebuild().expect("rebuild signed");
    let signed = reparse(&signed_bytes);
    let bib = *signed
        .blocks
        .iter()
        .find(|(_, b)| b.block_type == block::Type::BlockIntegrity)
        .expect("the payload's BIB is present")
        .0;
    let new_dest: eid::Eid = "ipn:9.0".parse().unwrap();

    let mut editor = Editor::new(&signed, &signed_bytes);
    let removed = editor
        .remove_blocks(&HashSet::from([bib]))
        .expect("remove the BIB");
    assert_eq!(removed, HashSet::from([bib]));
    editor.set_destination(new_dest.clone()).unwrap();
    let edited = editor
        .rebuild()
        .map(|c| Chunk::flatten(c, &signed_bytes))
        .expect("rebuild the edited bundle");
    let edited = reparse(&edited);
    assert_eq!(edited.primary.destination, new_dest);
    assert!(!edited.blocks.contains_key(&bib), "the BIB is gone");
}

// A strip that fails leaves the editor holding the block: here the keyed
// verification decrypted the BIB over the hop count, and the strip has no key
// to read the BIB's ciphertext.
#[test]
fn a_failed_strip_leaves_the_block_in_place() {
    let (signed, signed_bytes, hop, bib, _) = make_signed_hop_count(false, ScopeFlags::default());
    let enc_key = aes_key();
    let (_, encrypted_bytes) = encrypt(&signed, &signed_bytes, hop, &enc_key);
    let mut parsed =
        parse::parse(Bytes::copy_from_slice(&encrypted_bytes)).expect("parse encrypted");
    let facts = common::verify_as_receiver(
        &mut parsed,
        &key::KeySet::new(vec![enc_key]),
        &HashSet::new(),
    )
    .expect("the keyed verification decrypts and checks the BIB");
    let parse::Parsed { data, bundle, .. } = parsed;
    assert!(
        facts
            .targets_of(SecurityService::Confidentiality, Checked::Failed)
            .next()
            .is_none(),
        "the BIB must decrypt"
    );
    assert_eq!(
        bundle.blocks[&hop].bib,
        block::BibCoverage::Some(bib),
        "precondition: the keyed verification stamps the hop count's coverage"
    );

    let mut editor = Editor::new(&bundle, &data);
    let Err(error) = editor.remove_blocks(&HashSet::from([hop])) else {
        panic!("the strip cannot read the BIB's ciphertext");
    };
    assert!(
        matches!(
            error,
            Error::Builder(builder::Error::InternalError(Bpv7Error::InvalidField {
                field: "BIB Abstract Syntax Block",
                ..
            }))
        ),
        "{error:?}"
    );
    let kept = editor
        .rebuild()
        .map(|c| Chunk::flatten(c, &data))
        .expect("the returned editor still rebuilds");
    assert!(
        reparse(&kept).blocks.contains_key(&hop),
        "the block is kept"
    );
}

// An encrypted BIB's scope cannot be read, so it counts as including the
// primary block whatever it says.
#[test]
fn an_encrypted_bib_refuses_primary_edits() {
    let new_dest: eid::Eid = "ipn:9.0".parse().unwrap();
    let (signed, signed_bytes, hop, bib, _) = make_signed_hop_count(false, primary_excluded());
    let mut editor = Editor::new(&signed, &signed_bytes);
    editor.set_destination(new_dest.clone()).unwrap();

    // Encrypting the Hop Count encrypts the BIB over it (RFC 9172 §3.9),
    // under an AAD scope that leaves the primary out.
    let (encrypted, bytes) =
        encrypt_scoped(&signed, &signed_bytes, hop, &aes_key(), primary_excluded());
    assert!(
        encrypted.blocks[&bib].bcb.is_some(),
        "precondition: the BIB is encrypted"
    );
    let mut editor = Editor::new(&encrypted, &bytes);
    assert!(matches!(
        editor.set_destination(new_dest),
        Err(Error::PrimaryInSecurityScope(n)) if n == bib
    ));
}

// `remove_integrity(0)` leaves the primary block as it stands, so the Hop
// Count's operation under the same BIB, whose scope includes the primary,
// still verifies once the primary's operation is gone.
#[test]
fn remove_integrity_on_the_primary_keeps_another_scope_valid() {
    let (bundle, data, hop_count, bib, key) = make_signed_hop_count(true, shared(true));
    let mut editor = Editor::new(&bundle, &data);
    editor.remove_integrity(0).unwrap();
    let (edited_bundle, chunks) = editor.rebuild_bundle().expect("rebuild the edited bundle");
    let edited = Chunk::flatten(chunks, &data);
    assert_eq!(edited_bundle.primary.crc_type, bundle.primary.crc_type);
    assert_eq!(edited_bundle.blocks[&0].bib, block::BibCoverage::None);
    assert_eq!(
        edited_bundle.blocks[&hop_count].bib,
        block::BibCoverage::Some(bib)
    );
    let parse::Parsed { data: edited, .. } =
        parse::parse(Bytes::copy_from_slice(&edited)).expect("parse the edited bundle");
    common::verify_all_bibs(&edited, &key::KeySet::new(vec![key]))
        .expect("the Hop Count's operation verifies over the unchanged primary");
}

// A primary created without a CRC, as RFC 9171 §4.3.1 allows while a BIB
// targets it, stays without one once that BIB goes, by `remove_integrity(0)`
// or `remove_blocks`: no edit changes the primary block.
#[test]
fn a_crcless_primary_stays_crcless_once_its_bib_goes() {
    let (_, data) = builder::Builder::new("ipn:1.0".parse().unwrap(), "ipn:2.0".parse().unwrap())
        .with_crc_type(crc::CrcType::None)
        .with_payload("Hello".as_bytes().into())
        .build(creation_timestamp::CreationTimestamp::now())
        .unwrap();
    let bundle = reparse(&data);
    let key: key::Key = serde_json::from_value(serde_json::json!({
        "kty": "oct",
        "alg": "HS256",
        "key_ops": ["sign", "verify"],
        "k": rand_k(32)
    }))
    .unwrap();
    let mut signer = signer::Signer::new(&bundle, &data);
    signer
        .sign_block(
            0,
            signer::Context::HMAC_SHA2(ScopeFlags::default()),
            "ipn:2.1".parse().unwrap(),
            &key,
        )
        .expect("sign the primary");
    let signed_bytes = signer.rebuild().expect("rebuild signed");
    let signed = reparse(&signed_bytes);
    assert_eq!(signed.primary.crc_type, crc::CrcType::None);
    let block::BibCoverage::Some(bib) = signed.blocks[&0].bib else {
        panic!("the primary is signed");
    };

    let mut by_integrity = Editor::new(&signed, &signed_bytes);
    by_integrity.remove_integrity(0).unwrap();
    let mut by_blocks = Editor::new(&signed, &signed_bytes);
    let removed = by_blocks
        .remove_blocks(&HashSet::from([bib]))
        .expect("remove_blocks");
    assert_eq!(removed, HashSet::from([bib]));
    for (how, editor) in [
        ("remove_integrity", by_integrity),
        ("remove_blocks", by_blocks),
    ] {
        let edited = editor
            .rebuild()
            .map(|c| Chunk::flatten(c, &signed_bytes))
            .expect("rebuild the edited bundle");
        let edited = reparse(&edited);
        assert_eq!(edited.blocks[&0].bib, block::BibCoverage::None, "{how}");
        assert_eq!(edited.primary.crc_type, crc::CrcType::None, "{how}");
    }
}

// `remove_blocks` removes the BIB over the primary block though another
// operation's scope includes the primary: the primary is left as it
// stands, so that operation still verifies.
#[test]
fn remove_blocks_removes_the_primary_bib_under_another_scope() {
    let (bundle, data) = make_bundle();
    let key = hs256_key();
    let mut signer = signer::Signer::new(&bundle, &data);
    signer
        .sign_block(
            0,
            signer::Context::HMAC_SHA2(primary_excluded()),
            "ipn:2.1".parse().unwrap(),
            &key,
        )
        .expect("sign the primary");
    signer
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(ScopeFlags::default()),
            "ipn:3.1".parse().unwrap(),
            &key,
        )
        .expect("sign the payload");
    // One source signs the primary, another the payload under the default
    // scope: two BIBs.
    let signed_bytes = signer.rebuild().expect("rebuild signed");
    let signed = reparse(&signed_bytes);
    let block::BibCoverage::Some(primary_bib) = signed.blocks[&0].bib else {
        panic!("the primary is signed");
    };
    let block::BibCoverage::Some(payload_bib) = signed.blocks[&1].bib else {
        panic!("the payload is signed");
    };
    assert_ne!(primary_bib, payload_bib, "precondition: two BIBs");

    let mut editor = Editor::new(&signed, &signed_bytes);
    let removed = editor
        .remove_blocks(&HashSet::from([primary_bib]))
        .expect("remove_blocks");
    assert_eq!(removed, HashSet::from([primary_bib]));
    let edited = editor
        .rebuild()
        .map(|c| Chunk::flatten(c, &signed_bytes))
        .expect("rebuild the edited bundle");
    let parse::Parsed {
        data: edited,
        bundle: edited_bundle,
        ..
    } = parse::parse(Bytes::copy_from_slice(&edited)).expect("parse the edited bundle");
    assert_eq!(edited_bundle.primary.crc_type, signed.primary.crc_type);
    assert_eq!(edited_bundle.blocks[&0].bib, block::BibCoverage::None);
    assert_eq!(
        edited_bundle.blocks[&1].bib,
        block::BibCoverage::Some(payload_bib)
    );
    common::verify_all_bibs(&edited, &key::KeySet::new(vec![key]))
        .expect("the payload's operation verifies over the unchanged primary");
}

// The primary block has integrity protection with a CRC, or under a BIB that
// targets it or may: a parsed bundle and an editor over it judge alike, the
// editor by the primary as its edits leave it.
#[test]
fn primary_integrity_is_a_crc_or_a_bib() {
    let (_, data) = builder::Builder::new("ipn:1.0".parse().unwrap(), "ipn:2.0".parse().unwrap())
        .with_crc_type(crc::CrcType::None)
        .with_payload("Hello".as_bytes().into())
        .build(creation_timestamp::CreationTimestamp::now())
        .unwrap();
    let mut bundle = reparse(&data);
    assert!(!bundle.primary_has_integrity());
    {
        let mut editor = Editor::new(&bundle, &data);
        assert!(!editor.primary_has_integrity());
        editor
            .set_bundle_crc_type(crc::CrcType::CRC32_CASTAGNOLI)
            .expect("no BIB covers the primary");
        assert!(editor.primary_has_integrity(), "a staged CRC protects it");
    }

    // An encrypted BIB that may target the primary counts as protection.
    bundle.blocks.get_mut(&0).unwrap().bib = block::BibCoverage::Maybe;
    assert!(bundle.primary_has_integrity());
    assert!(Editor::new(&bundle, &data).primary_has_integrity());
}

// The fragment flag follows the fragment info through both setters, so the
// current bundle's primary agrees with what the rebuild emits; the staged
// primary's header indexes no bytes.
#[test]
fn the_fragment_flag_follows_the_fragment_info() {
    let (bundle, data) = make_bundle();
    let mut editor = Editor::new(&bundle, &data);
    editor.set_fragment_info(Some(bundle::FragmentInfo {
        offset: 0,
        total_adu_length: 5,
    }));
    let current = editor.current_bundle();
    assert!(current.primary.flags.is_fragment);
    assert_eq!(current.blocks[&0].extent, 0..0);
    assert_eq!(current.blocks[&0].data, 0..0);

    editor
        .set_bundle_flags(bundle::Flags::default())
        .expect("no BIB covers the primary");
    assert!(
        editor.current_bundle().primary.flags.is_fragment,
        "the flags setter keeps the fragment flag with the fragment info"
    );

    editor.set_fragment_info(None);
    assert!(!editor.current_bundle().primary.flags.is_fragment);
}

// Fragment info is exempt: no BIB or BCB is added to a fragment (RFC 9172
// §5.2), so every operation covers the unfragmented primary. Fragmenting a
// bundle a default-scope BIB protects and clearing the fragment info again
// restores the primary the signature verifies over.
#[test]
fn fragment_info_edits_are_exempt() {
    let (bundle, data, _, _, key) = make_signed_hop_count(false, ScopeFlags::default());
    let mut editor = Editor::new(&bundle, &data);
    editor.set_fragment_info(Some(bundle::FragmentInfo {
        offset: 0,
        total_adu_length: 5,
    }));
    let fragment = editor
        .rebuild()
        .map(|c| Chunk::flatten(c, &data))
        .expect("rebuild the fragment");
    let fragment_bundle = reparse(&fragment);
    assert_eq!(
        fragment_bundle.primary.id.fragment_info,
        Some(bundle::FragmentInfo {
            offset: 0,
            total_adu_length: 5,
        })
    );

    let mut editor = Editor::new(&fragment_bundle, &fragment);
    editor.set_fragment_info(None);
    let whole = editor
        .rebuild()
        .map(|c| Chunk::flatten(c, &fragment))
        .expect("rebuild the reassembled bundle");
    let parse::Parsed {
        data: whole,
        bundle: whole_bundle,
        ..
    } = parse::parse(Bytes::copy_from_slice(&whole)).expect("parse the reassembled bundle");
    assert_eq!(whole_bundle.primary.id.fragment_info, None);
    common::verify_all_bibs(&whole, &key::KeySet::new(vec![key]))
        .expect("the Hop Count's operation verifies over the restored primary");
}

// RFC 9171 §4.2.3-4/-5 against the final primary: the owner editor refuses
// a forbidden `report_on_failure` when it rebuilds, whichever order the
// flag and the forbidding primary were set in, and whether an edit set the
// flag or a kept block carried it under the primary the edits replaced.
#[test]
fn owner_editor_refuses_the_forbidden_flag_at_rebuild() {
    fn with_reporting_block(mut editor: Editor<'_>) -> Editor<'_> {
        editor
            .push_block(block::Type::Unrecognised(200))
            .unwrap()
            .with_flags(block::Flags {
                report_on_failure: true,
                ..Default::default()
            })
            .with_data(b"ext-data".as_slice().into())
            .rebuild();
        editor
    }
    fn refused(result: Result<(Bundle, Vec<Chunk>), Error>, block_number: u64) {
        assert!(
            matches!(result, Err(Error::ReportOnFailureForbidden(n)) if n == block_number),
            "refused, naming block {block_number}"
        );
    }
    // The pushed block takes the first free number: 2 on a bundle of a
    // primary and a payload.
    let pushed = 2;
    let admin = bundle::Flags {
        is_admin_record: true,
        ..Default::default()
    };

    // The flag set on a bundle that already forbids it.
    let (bundle, data) = make_bundle_from(
        "dtn:none",
        bundle::Flags {
            do_not_fragment: true,
            ..Default::default()
        },
    );
    refused(
        with_reporting_block(Editor::new(&bundle, &data)).rebuild_bundle(),
        pushed,
    );

    // The flag set first, then the primary made to forbid it.
    let (bundle, data) = make_bundle();
    let mut editor = with_reporting_block(Editor::new(&bundle, &data));
    editor.set_bundle_flags(admin.clone()).unwrap();
    refused(editor.rebuild_bundle(), pushed);
    let mut editor = with_reporting_block(Editor::new(&bundle, &data));
    editor.set_source(eid::Eid::Null).unwrap();
    refused(editor.rebuild_bundle(), pushed);

    // A kept block: the Hop Count reports on an ordinary bundle, then the
    // bundle becomes an administrative record. Both rebuild paths refuse.
    let (bundle, data) = make_bundle_with_hop_count();
    let hop_count = *bundle
        .blocks
        .iter()
        .find(|(_, b)| b.block_type == block::Type::HopCount)
        .expect("the bundle carries a Hop Count block")
        .0;
    let mut editor2 = Editor::new(&bundle, &data);
    editor2.set_bundle_flags(admin.clone()).unwrap();
    refused(editor2.rebuild_bundle(), hop_count);
    let mut editor2 = Editor::new(&bundle, &data);
    editor2.set_bundle_flags(admin.clone()).unwrap();
    assert!(matches!(
        editor2.rebuild(),
        Err(Error::ReportOnFailureForbidden(n)) if n == hop_count
    ));

    // Three flagged blocks, the kept Hop Count and two pushed above it: the
    // refusal names the lowest, whatever the iteration order. Each fresh
    // editor iterates its blocks in its own hash order, so the loop covers
    // many orders on both rebuild paths.
    assert_eq!(hop_count, 2, "precondition: the Hop Count holds block 2");
    for _ in 0..16 {
        let mut editor = with_reporting_block(with_reporting_block(Editor::new(&bundle, &data)));
        editor.set_bundle_flags(admin.clone()).unwrap();
        refused(editor.rebuild_bundle(), hop_count);
        let mut editor = with_reporting_block(with_reporting_block(Editor::new(&bundle, &data)));
        editor.set_bundle_flags(admin.clone()).unwrap();
        assert!(matches!(
            editor.rebuild(),
            Err(Error::ReportOnFailureForbidden(n)) if n == hop_count
        ));
    }

    // Control: an ordinary bundle keeps the flag.
    let (bundle, data) = make_bundle();
    let (rebuilt, chunks) = with_reporting_block(Editor::new(&bundle, &data))
        .rebuild_bundle()
        .expect("an ordinary bundle permits the flag");
    assert_rebuild_matches_parse(&rebuilt, &Chunk::flatten(chunks, &data));
}

// RFC 9171 §4.4.2, checked when the bundle is rebuilt: an edit that leaves
// a bundle without a creation time and without a Bundle Age block is
// refused, whether it removed the block or the creation time.
#[test]
fn owner_editor_refuses_a_missing_bundle_age_at_rebuild() {
    let clockless = creation_timestamp::CreationTimestamp::new_sequential();

    // The Bundle Age block removed: both rebuild paths refuse.
    let (bundle, data, age_block) = make_clockless_bundle();
    let mut editor = Editor::new(&bundle, &data);
    editor.remove_block(age_block).unwrap();
    assert!(matches!(
        editor.rebuild_bundle(),
        Err(Error::MissingBundleAge)
    ));
    let mut editor = Editor::new(&bundle, &data);
    editor.remove_block(age_block).unwrap();
    assert!(matches!(editor.rebuild(), Err(Error::MissingBundleAge)));

    // The creation time removed from a bundle without a Bundle Age block.
    let (clocked, clocked_data) = make_bundle();
    let mut editor = Editor::new(&clocked, &clocked_data);
    editor.set_timestamp(clockless.clone()).unwrap();
    assert!(matches!(
        editor.rebuild_bundle(),
        Err(Error::MissingBundleAge)
    ));

    // A kept, a replaced, and an inserted Bundle Age block each satisfy the
    // rule.
    let mut editor = Editor::new(&bundle, &data);
    editor.set_destination("ipn:3.0".parse().unwrap()).unwrap();
    let (rebuilt, chunks) = editor
        .rebuild_bundle()
        .expect("a kept Bundle Age block satisfies the rule");
    assert_rebuild_matches_parse(&rebuilt, &Chunk::flatten(chunks, &data));
    let mut editor = Editor::new(&bundle, &data);
    editor
        .update_block(age_block)
        .unwrap()
        .with_data(emit(&5u64).0.into())
        .rebuild();
    let (rebuilt, chunks) = editor
        .rebuild_bundle()
        .expect("a replaced Bundle Age block satisfies the rule");
    assert_rebuild_matches_parse(&rebuilt, &Chunk::flatten(chunks, &data));
    let mut editor = Editor::new(&clocked, &clocked_data);
    editor.set_timestamp(clockless).unwrap();
    editor
        .insert_block(block::Type::BundleAge)
        .unwrap()
        .with_data(emit(&0u64).0.into())
        .rebuild();
    let (rebuilt, chunks) = editor
        .rebuild_bundle()
        .expect("an inserted Bundle Age block satisfies the rule");
    assert_rebuild_matches_parse(&rebuilt, &Chunk::flatten(chunks, &clocked_data));
}

// `Type::canonicalize` folds an `Unrecognised` alias of a known code back
// to the named variant it encodes as, and leaves everything else alone.
// Matched structurally: equality already counts an alias as its variant.
#[test]
fn canonicalize_folds_reserved_aliases() {
    assert!(matches!(
        block::Type::Unrecognised(0).canonicalize(),
        block::Type::Primary
    ));
    assert!(matches!(
        block::Type::Unrecognised(11).canonicalize(),
        block::Type::BlockIntegrity
    ));
    assert!(matches!(
        block::Type::Unrecognised(12).canonicalize(),
        block::Type::BlockSecurity
    ));
    assert!(matches!(
        block::Type::Unrecognised(192).canonicalize(),
        block::Type::Unrecognised(192)
    ));
    assert!(matches!(
        block::Type::Payload.canonicalize(),
        block::Type::Payload
    ));
    assert!(!block::Type::Unrecognised(11).is_canonical());
    assert!(block::Type::Unrecognised(192).is_canonical());
    assert!(block::Type::BlockIntegrity.is_canonical());
}

// Reserved wire codes must be refused whatever `Type` variant carries them:
// `Unrecognised(v)` encodes as the raw code `v`, so a hand-built
// `Unrecognised(11)` would otherwise emit a block the next node parses as a
// real BIB.
#[test]
fn push_block_rejects_reserved_wire_codes() {
    let (bundle, data) = make_bundle();

    let mut editor = Editor::new(&bundle, &data);
    let result = editor.push_block(block::Type::Unrecognised(0));
    assert!(matches!(result, Err(Error::PrimaryBlock)));

    let mut editor = Editor::new(&bundle, &data);
    let result = editor.push_block(block::Type::Unrecognised(11));
    assert!(matches!(result, Err(Error::SecurityBlock)));

    let mut editor = Editor::new(&bundle, &data);
    let result = editor.push_block(block::Type::Unrecognised(12));
    assert!(matches!(result, Err(Error::SecurityBlock)));
}

// The singleton rules see the canonicalized type too: `Unrecognised(1)` is
// a second payload block, whatever the variant says (and the refusal names
// the canonical type).
#[test]
fn push_block_rejects_singleton_duplicates_by_wire_code() {
    let (bundle, data) = make_bundle();
    let mut editor = Editor::new(&bundle, &data);
    let result = editor.push_block(block::Type::Unrecognised(1));
    assert!(matches!(
        result,
        Err(Error::IllegalDuplicate(block::Type::Payload))
    ));

    let (bundle, data) = make_bundle_with_hop_count();
    let mut editor = Editor::new(&bundle, &data);
    let result = editor.push_block(block::Type::Unrecognised(10));
    assert!(matches!(
        result,
        Err(Error::IllegalDuplicate(block::Type::HopCount))
    ));
}

// `insert_block` is the third caller-supplied-type door: reserved aliases
// must be refused there too, and the replace-by-type match must compare
// canonical types (an alias must replace the block it aliases, never
// allocate a duplicate the receiving parser rejects).
#[test]
fn insert_block_rejects_reserved_wire_codes() {
    let (bundle, data) = make_bundle();

    let mut editor = Editor::new(&bundle, &data);
    let result = editor.insert_block(block::Type::Unrecognised(0));
    assert!(matches!(result, Err(Error::PrimaryBlock)));

    let mut editor = Editor::new(&bundle, &data);
    let result = editor.insert_block(block::Type::Unrecognised(11));
    assert!(matches!(result, Err(Error::SecurityBlock)));

    let mut editor = Editor::new(&bundle, &data);
    let result = editor.insert_block(block::Type::Unrecognised(12));
    assert!(matches!(result, Err(Error::SecurityBlock)));
}

// `update_block` refuses the primary block and the security blocks by type,
// whatever their coverage.
#[test]
fn update_block_refuses_the_primary_and_security_blocks() {
    let (signed, signed_bytes, hop, bib, _) = make_signed_hop_count(false, primary_excluded());
    let mut editor = Editor::new(&signed, &signed_bytes);
    let result = editor.update_block(0);
    assert!(matches!(result, Err(Error::PrimaryBlock)));
    let mut editor = Editor::new(&signed, &signed_bytes);
    let result = editor.update_block(bib);
    assert!(matches!(result, Err(Error::SecurityBlock)));

    let (encrypted, encrypted_bytes) = encrypt(&signed, &signed_bytes, hop, &aes_key());
    let bcb = *encrypted
        .blocks
        .iter()
        .find(|(_, b)| b.block_type == block::Type::BlockSecurity)
        .expect("the bundle carries a BCB")
        .0;
    let mut editor = Editor::new(&encrypted, &encrypted_bytes);
    let result = editor.update_block(bcb);
    assert!(matches!(result, Err(Error::SecurityBlock)));
}

// `restore_block` writes a block's data under the security operations over
// it: the rebuilt bundle keeps the block in the BIB's targets with its
// coverage stamped, and the operation still verifies over the restored data.
#[test]
fn restore_block_keeps_the_coverage() {
    let (signed, signed_bytes, ext, bib, kek) = make_signed_extension();
    let mut editor = Editor::new(&signed, &signed_bytes);
    editor
        .restore_block(ext)
        .unwrap()
        .with_data(b"ext-data".as_slice().into())
        .rebuild();
    let restored = editor
        .rebuild()
        .map(|c| Chunk::flatten(c, &signed_bytes))
        .expect("rebuild the restored bundle");
    let parsed = parse::parse(Bytes::from(restored)).expect("the restored bundle parses");
    assert_eq!(
        parsed.bundle.blocks[&ext].bib,
        block::BibCoverage::Some(bib)
    );
    assert!(parsed.bibs[&bib].operations().contains_key(&ext));
    let facts = common::verify_as_receiver(
        &mut parse::parse(parsed.data.clone()).unwrap(),
        &key::KeySet::new(vec![kek]),
        &HashSet::new(),
    )
    .expect("the check reports");
    assert!(
        facts.any(Checked::Verified) && !facts.any(Checked::Failed),
        "the operation verifies over the restored data: {:?}",
        facts.outcomes
    );
}

// `restore_block` refuses the primary block and the security blocks by
// type, as `update_block` does.
#[test]
fn restore_block_refuses_the_primary_and_security_blocks() {
    let (signed, signed_bytes, _, bib, _) = make_signed_extension();
    let mut editor = Editor::new(&signed, &signed_bytes);
    let result = editor.restore_block(0);
    assert!(matches!(result, Err(Error::PrimaryBlock)));
    let mut editor = Editor::new(&signed, &signed_bytes);
    let result = editor.restore_block(bib);
    assert!(matches!(result, Err(Error::SecurityBlock)));
    let mut editor = Editor::new(&signed, &signed_bytes);
    let result = editor.restore_block(99);
    assert!(matches!(result, Err(Error::NoSuchBlock(99))));
}

#[test]
fn insert_block_replaces_via_alias_not_duplicates() {
    let (bundle, data) = make_bundle_with_hop_count();

    let mut editor = Editor::new(&bundle, &data);
    editor
        .insert_block(block::Type::Unrecognised(10))
        .unwrap()
        .with_data(b"\x82\x18\x1e\x01".as_slice().into())
        .rebuild();
    let new_data = editor.rebuild().map(|c| Chunk::flatten(c, &data)).unwrap();

    let reparsed = reparse(&new_data);
    let hop_blocks = reparsed
        .blocks
        .values()
        .filter(|b| matches!(b.block_type, block::Type::HopCount))
        .count();
    assert_eq!(
        hop_blocks, 1,
        "an alias insert must replace the aliased singleton, not duplicate it"
    );
}

// The primary-block refusal at the Builder door compares canonically too:
// `Unrecognised(0)` encodes as type code 0 and must not bypass the variant
// it aliases. (The builder deliberately permits security blocks and
// duplicates — it is the test-crafting door — so only code 0 is refused.)
#[test]
fn add_extension_block_rejects_wire_code_zero() {
    let r = builder::Builder::new("ipn:1.0".parse().unwrap(), "ipn:2.0".parse().unwrap())
        .add_extension_block(block::Type::Unrecognised(0));
    assert!(matches!(r, Err(builder::Error::PrimaryBlock)));
}

// === ExtensionEditor: the scoped extension-block handle =================

// A bundle with one Unrecognised(200) extension block, re-parsed to wire
// extents: (bundle, data, extension block number).
fn make_bundle_with_extension() -> (Bundle, Box<[u8]>, u64) {
    let (bundle, data) = make_bundle();
    let mut editor = Editor::new(&bundle, &data);
    editor
        .push_block(block::Type::Unrecognised(200))
        .unwrap()
        .with_data(b"ext-data".as_slice().into())
        .rebuild();
    let new_data = editor.rebuild().map(|c| Chunk::flatten(c, &data)).unwrap();
    let bundle = reparse(&new_data);
    let ext = bundle
        .blocks
        .iter()
        .find(|(_, b)| matches!(b.block_type, block::Type::Unrecognised(200)))
        .map(|(n, _)| *n)
        .expect("the extension block is present");
    (bundle, new_data, ext)
}

// The extension block signed with a BIB: (bundle, data, extension block
// number, BIB block number, the signing key).
fn make_signed_extension() -> (Bundle, Box<[u8]>, u64, u64, key::Key) {
    let (bundle, data, ext) = make_bundle_with_extension();
    let kek: key::Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "HS256+A128KW",
        "key_ops": ["sign", "verify", "wrapKey", "unwrapKey"],
        "k": rand_k(16)
    }))
    .unwrap();
    let mut signer = signer::Signer::new(&bundle, &data);
    signer
        .sign_block(
            ext,
            signer::Context::HMAC_SHA2(ScopeFlags::default()),
            "ipn:2.1".parse().unwrap(),
            &kek,
        )
        .expect("sign the extension block");
    let signed_bytes = signer.rebuild().expect("rebuild signed");
    let signed = reparse(&signed_bytes);
    let bib = signed
        .blocks
        .iter()
        .find(|(_, b)| matches!(b.block_type, block::Type::BlockIntegrity))
        .map(|(n, _)| *n)
        .expect("the BIB is present");
    (signed, signed_bytes, ext, bib, kek)
}

#[test]
fn extension_editor_refuses_reserved_insert_types() {
    let (bundle, data) = make_bundle();
    let mut owner = Editor::new(&bundle, &data);
    let mut editor = ExtensionEditor::new(&mut owner);
    // Each reserved type, named and as the `Unrecognised` alias of its wire
    // code: the alias is refused as the reserved type it encodes.
    for (requested, reserved) in [
        (block::Type::Primary, block::Type::Primary),
        (block::Type::Payload, block::Type::Payload),
        (block::Type::BlockIntegrity, block::Type::BlockIntegrity),
        (block::Type::BlockSecurity, block::Type::BlockSecurity),
        (block::Type::Unrecognised(0), block::Type::Primary),
        (block::Type::Unrecognised(1), block::Type::Payload),
        (block::Type::Unrecognised(11), block::Type::BlockIntegrity),
        (block::Type::Unrecognised(12), block::Type::BlockSecurity),
    ] {
        assert!(
            matches!(
                editor.insert(
                    requested,
                    block::Flags::default(),
                    crc::CrcType::None,
                    b"x".as_slice().into(),
                ),
                Err(extension_editor::Error::ReservedType(t)) if t == reserved
            ),
            "{requested:?} must be refused as ReservedType({reserved:?})"
        );
    }
    assert!(!editor.is_modified(), "refusals must not count as edits");
}

#[test]
fn extension_editor_maps_singleton_duplicates_through() {
    let (bundle, data) = make_bundle_with_hop_count();
    let mut owner = Editor::new(&bundle, &data);
    let mut editor = ExtensionEditor::new(&mut owner);
    assert!(matches!(
        editor.insert(
            block::Type::HopCount,
            block::Flags::default(),
            crc::CrcType::None,
            hop_count_body(),
        ),
        Err(extension_editor::Error::Editor(Error::IllegalDuplicate(
            block::Type::HopCount
        )))
    ));
    // A refusal from the inner editor is not an edit either.
    assert!(!editor.is_modified());
}

#[test]
fn extension_editor_reserves_primary_and_payload_targets() {
    let (bundle, data) = make_bundle();
    let mut owner = Editor::new(&bundle, &data);
    let mut editor = ExtensionEditor::new(&mut owner);
    for reserved in [0, 1] {
        assert!(matches!(
            editor.replace(reserved, b"x".as_slice().into()),
            Err(extension_editor::Error::ReservedBlock(n)) if n == reserved
        ));
        assert!(matches!(
            editor.remove(reserved),
            Err(extension_editor::Error::ReservedBlock(n)) if n == reserved
        ));
    }

    let mut editor2 = Editor::new(&bundle, &data);
    // The type refuses, not the mechanism: the full Editor replaces the
    // payload under its owner semantics.
    assert!(editor2.update_block(1).is_ok());
}

// RFC 9171 §4.4.2: a bundle without a creation time keeps its Bundle Age
// block, so its removal is refused with the parser's own error; a clocked
// bundle's Bundle Age may go.
#[test]
fn extension_editor_keeps_a_required_bundle_age() {
    let (bundle, data, age_block) =
        bundle_with_age(creation_timestamp::CreationTimestamp::new_sequential());
    let mut owner = Editor::new(&bundle, &data);
    let mut editor = ExtensionEditor::new(&mut owner);
    assert!(matches!(
        editor.remove(age_block),
        Err(extension_editor::Error::Invalid(
            Bpv7Error::MissingBundleAge
        ))
    ));
    assert!(!editor.is_modified(), "a refusal is not an edit");

    let (bundle, data, age_block) = bundle_with_age(creation_timestamp::CreationTimestamp::now());
    let mut owner = Editor::new(&bundle, &data);
    ExtensionEditor::new(&mut owner)
        .remove(age_block)
        .expect("a clocked bundle's Bundle Age may be removed");
}

// Build a bundle with a Bundle Age block of its own and return it with that
// block's number.
fn bundle_with_age(timestamp: creation_timestamp::CreationTimestamp) -> (Bundle, Box<[u8]>, u64) {
    let (_, data) = builder::Builder::new("ipn:1.0".parse().unwrap(), "ipn:2.0".parse().unwrap())
        .add_extension_block(block::Type::BundleAge)
        .unwrap()
        .build(emit(&300u64).0.into())
        .with_payload("Hello".as_bytes().into())
        .build(timestamp)
        .unwrap();
    let bundle = reparse(&data);
    let age_block = *bundle
        .blocks
        .iter()
        .find(|(_, b)| b.block_type == block::Type::BundleAge)
        .expect("the Bundle Age is present")
        .0;
    (bundle, data, age_block)
}

#[test]
fn extension_editor_reports_missing_targets() {
    let (bundle, data) = make_bundle();
    let mut owner = Editor::new(&bundle, &data);
    let mut editor = ExtensionEditor::new(&mut owner);
    assert!(matches!(
        editor.replace(99, b"x".as_slice().into()),
        Err(extension_editor::Error::NoSuchBlock(99))
    ));
}

#[test]
fn extension_editor_refuses_security_blocks_and_covered_targets() {
    let (signed, signed_bytes, ext, bib, _) = make_signed_extension();
    let mut owner = Editor::new(&signed, &signed_bytes);
    let mut editor = ExtensionEditor::new(&mut owner);

    // The BIB itself is out of scope...
    assert!(matches!(
        editor.replace(bib, b"x".as_slice().into()),
        Err(extension_editor::Error::ReservedType(
            block::Type::BlockIntegrity
        ))
    ));
    // ...and so is its covered target, in both directions.
    assert!(matches!(
        editor.replace(ext, b"x".as_slice().into()),
        Err(extension_editor::Error::Covered(n)) if n == ext
    ));
    assert!(matches!(
        editor.remove(ext),
        Err(extension_editor::Error::Covered(n)) if n == ext
    ));

    let mut editor2 = Editor::new(&signed, &signed_bytes);
    // The type refuses, not the mechanism: the full Editor edits the
    // covered target by stripping it from the BIB — an owner decision.
    assert!(editor2.update_block(ext).is_ok());
}

#[test]
fn extension_editor_refuses_bcb_covered_targets() {
    // BCB coverage alone (no BIB anywhere) also refuses.
    let (bundle, data, ext) = make_bundle_with_extension();
    let enc_key: key::Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "A128KW",
        "enc": "A128GCM",
        "key_ops": ["encrypt", "decrypt", "wrapKey", "unwrapKey"],
        "k": rand_k(16)
    }))
    .unwrap();
    let flags = ScopeFlags {
        include_security_header: false,
        ..ScopeFlags::default()
    };
    let mut encryptor = encryptor::Encryptor::new(&bundle, &data);
    encryptor
        .encrypt_block(
            ext,
            encryptor::Context::AES_GCM(flags),
            "ipn:2.1".parse().unwrap(),
            &enc_key,
        )
        .expect("encrypt the extension block");
    let encrypted_bytes = encryptor.rebuild().expect("rebuild encrypted");
    let encrypted = reparse(&encrypted_bytes);
    let ext_block = encrypted.blocks.get(&ext).unwrap();
    assert!(
        matches!(ext_block.bib, block::BibCoverage::None) && ext_block.bcb.is_some(),
        "BCB-covered with no BIB in sight"
    );

    let mut owner = Editor::new(&encrypted, &encrypted_bytes);
    let mut editor = ExtensionEditor::new(&mut owner);
    assert!(matches!(
        editor.replace(ext, b"x".as_slice().into()),
        Err(extension_editor::Error::Covered(n)) if n == ext
    ));
    assert!(matches!(
        editor.remove(ext),
        Err(extension_editor::Error::Covered(n)) if n == ext
    ));
}

#[test]
fn extension_editor_refuses_hidden_targets_not_bystanders() {
    // Encrypting a signed block also encrypts its covering BIB (and, per
    // the RFC 9172 cascade, the BIB's other targets). The parser then
    // cannot read the encrypted BIB's target list, so it sweeps the
    // BCB-covered blocks — the only ones a conformant encrypted BIB can
    // target — to BibCoverage::Maybe, and those refuse. A bystander no BCB
    // covers cannot be a hidden target: it stays uncovered and editable.
    let (bundle, data, ext) = make_bundle_with_extension();

    let mut editor = Editor::new(&bundle, &data);
    editor
        .push_block(block::Type::Unrecognised(201))
        .unwrap()
        .with_data(b"bystander".as_slice().into())
        .rebuild();
    // The bystander is a second extension block nobody signs or encrypts.
    let bystander_data = editor.rebuild().map(|c| Chunk::flatten(c, &data)).unwrap();
    let bundle = reparse(&bystander_data);
    let bystander = bundle
        .blocks
        .iter()
        .find(|(_, b)| matches!(b.block_type, block::Type::Unrecognised(201)))
        .map(|(n, _)| *n)
        .expect("the bystander block is present");

    let kek: key::Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "HS256+A128KW",
        "key_ops": ["sign", "verify", "wrapKey", "unwrapKey"],
        "k": rand_k(16)
    }))
    .unwrap();
    let mut signer = signer::Signer::new(&bundle, &bystander_data);
    signer
        .sign_block(
            ext,
            signer::Context::HMAC_SHA2(ScopeFlags::default()),
            "ipn:2.1".parse().unwrap(),
            &kek,
        )
        .expect("sign the extension block");
    let signed_bytes = signer.rebuild().expect("rebuild signed");
    let signed = reparse(&signed_bytes);

    let enc_key: key::Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "A128KW",
        "enc": "A128GCM",
        "key_ops": ["encrypt", "decrypt", "wrapKey", "unwrapKey"],
        "k": rand_k(16)
    }))
    .unwrap();
    let flags = ScopeFlags {
        include_security_header: false,
        ..ScopeFlags::default()
    };
    let mut encryptor = encryptor::Encryptor::new(&signed, &signed_bytes);
    encryptor
        .encrypt_block(
            ext,
            encryptor::Context::AES_GCM(flags),
            "ipn:2.1".parse().unwrap(),
            &enc_key,
        )
        .expect("encrypt the signed extension block (and so its covering BIB)");
    let encrypted_bytes = encryptor.rebuild().expect("rebuild encrypted");
    let encrypted = reparse(&encrypted_bytes);

    // The actual hidden target: Maybe, with the cascade's BCB.
    let ext_block = encrypted.blocks.get(&ext).unwrap();
    assert!(
        matches!(ext_block.bib, block::BibCoverage::Maybe) && ext_block.bcb.is_some(),
        "the encrypted BIB's real target is swept to Maybe and BCB-covered"
    );
    // The bystander: no BCB, so no conformant encrypted BIB can target it.
    let bystander_block = encrypted.blocks.get(&bystander).unwrap();
    assert!(
        matches!(bystander_block.bib, block::BibCoverage::None) && bystander_block.bcb.is_none(),
        "the sweep must leave a block no BCB covers uncovered"
    );

    let mut owner = Editor::new(&encrypted, &encrypted_bytes);
    let mut editor = ExtensionEditor::new(&mut owner);
    assert!(matches!(
        editor.replace(ext, b"x".as_slice().into()),
        Err(extension_editor::Error::Covered(n)) if n == ext
    ));
    editor
        .replace(bystander, b"x".as_slice().into())
        .expect("a bystander is editable");
    let (_, chunks) = owner.rebuild_bundle().expect("materialise");
    let new_data = Chunk::flatten(chunks, &encrypted_bytes);
    let reparsed = reparse(&new_data);
    assert_eq!(
        reparsed
            .blocks
            .get(&bystander)
            .unwrap()
            .payload(&new_data)
            .expect("resident"),
        b"x"
    );
    // The hidden target keeps its protection through the bystander edit.
    let ext_after = reparsed.blocks.get(&ext).unwrap();
    assert!(
        matches!(ext_after.bib, block::BibCoverage::Maybe) && ext_after.bcb.is_some(),
        "the encrypted BIB's real target is still BCB-covered and Maybe"
    );
}

#[test]
fn extension_editor_targets_its_own_inserts() {
    let (bundle, data) = make_bundle();
    let mut owner = Editor::new(&bundle, &data);
    let mut editor = ExtensionEditor::new(&mut owner);

    let n = editor
        .insert(
            block::Type::Unrecognised(201),
            block::Flags::default(),
            crc::CrcType::None,
            b"first".as_slice().into(),
        )
        .expect("insert an extension block");
    editor
        .replace(n, b"second".as_slice().into())
        .expect("a fresh insert is a valid replace target");
    editor
        .remove(n)
        .expect("a fresh insert is a valid remove target");

    // Everything cancelled out, but edits were applied: the handle reports
    // them, and the owner's rebuild holds no trace of the block.
    assert!(editor.is_modified());
    let (_, chunks) = owner.rebuild_bundle().expect("materialise");
    let reparsed = reparse(&Chunk::flatten(chunks, &data));
    assert!(
        !reparsed
            .blocks
            .values()
            .any(|b| matches!(b.block_type, block::Type::Unrecognised(201)))
    );
}

#[test]
fn extension_editor_inserts_reach_the_owners_rebuild() {
    let (bundle, data) = make_bundle();

    let mut owner = Editor::new(&bundle, &data);
    let untouched = ExtensionEditor::new(&mut owner);
    assert!(!untouched.is_modified(), "a fresh handle has made no edit");

    let mut owner = Editor::new(&bundle, &data);
    let mut editor = ExtensionEditor::new(&mut owner);
    let n = editor
        .insert(
            block::Type::Unrecognised(202),
            block::Flags::default(),
            crc::CrcType::None,
            b"materialised".as_slice().into(),
        )
        .expect("insert");
    let (new_bundle, chunks) = owner.rebuild_bundle().expect("materialise");
    let new_data = Chunk::flatten(chunks, &data);
    let reparsed = reparse(&new_data);
    let block = reparsed.blocks.get(&n).expect("the insert is on the wire");
    assert!(matches!(block.block_type, block::Type::Unrecognised(202)));
    assert_eq!(block.payload(&new_data).expect("resident"), b"materialised");
    assert_eq!(new_bundle.blocks.len(), reparsed.blocks.len());
}

#[test]
fn extension_editor_a_removal_alone_reaches_the_owners_rebuild() {
    let (bundle, data, ext) = make_bundle_with_extension();
    let mut owner = Editor::new(&bundle, &data);
    let mut editor = ExtensionEditor::new(&mut owner);
    editor.remove(ext).expect("remove the extension block");
    assert!(editor.is_modified(), "a removal is an edit");
    let (new_bundle, chunks) = owner.rebuild_bundle().expect("materialise");
    let reparsed = reparse(&Chunk::flatten(chunks, &data));
    let expected = HashSet::from([0, 1]);
    assert_eq!(
        reparsed.blocks.keys().copied().collect::<HashSet<_>>(),
        expected
    );
    assert_eq!(
        new_bundle.blocks.keys().copied().collect::<HashSet<_>>(),
        expected
    );
}

// The handle checks the owner's current coverage: once the owner removes the
// BIB, its target's parsed stamp still names the BIB, but the editor's coverage
// record frees it, so the handle may replace it.
#[test]
fn extension_editor_gates_on_the_owners_current_coverage() {
    let (signed, signed_bytes, ext, bib, _) = make_signed_extension();
    assert_eq!(signed.blocks[&ext].bib, block::BibCoverage::Some(bib));
    let mut owner = Editor::new(&signed, &signed_bytes);
    let removed = owner
        .remove_blocks(&HashSet::from([bib]))
        .expect("remove the BIB");
    assert_eq!(removed, HashSet::from([bib]));

    let mut editor = ExtensionEditor::new(&mut owner);
    editor
        .replace(ext, b"x".as_slice().into())
        .expect("the owner released the block from its BIB");
    let (_, chunks) = owner.rebuild_bundle().expect("materialise");
    let new_data = Chunk::flatten(chunks, &signed_bytes);
    let reparsed = reparse(&new_data);
    assert_eq!(
        reparsed.blocks[&ext].payload(&new_data),
        Some(b"x".as_slice())
    );
}

// A refused edit, from the handle's checks or from the owner's editor, leaves
// the owner's editor as it was: the owner's earlier edit and the handle's
// later one both reach the rebuild.
#[test]
fn extension_editor_refusals_keep_the_owners_edits() {
    let (bundle, data) = make_bundle_with_hop_count();
    let mut owner = Editor::new(&bundle, &data);
    owner
        .push_block(block::Type::Unrecognised(201))
        .expect("push the owner's block")
        .with_data(b"owner".as_slice().into())
        .rebuild();

    let mut editor = ExtensionEditor::new(&mut owner);
    assert!(matches!(
        editor.replace(1, b"x".as_slice().into()),
        Err(extension_editor::Error::ReservedBlock(1))
    ));
    assert!(matches!(
        editor.insert(
            block::Type::HopCount,
            block::Flags::default(),
            crc::CrcType::None,
            hop_count_body(),
        ),
        Err(extension_editor::Error::Editor(Error::IllegalDuplicate(
            block::Type::HopCount
        )))
    ));
    assert!(!editor.is_modified());
    editor
        .insert(
            block::Type::Unrecognised(202),
            block::Flags::default(),
            crc::CrcType::None,
            b"handle".as_slice().into(),
        )
        .expect("insert after the refusals");

    let (_, chunks) = owner.rebuild_bundle().expect("materialise");
    let new_data = Chunk::flatten(chunks, &data);
    let reparsed = reparse(&new_data);
    for (block_type, body) in [
        (block::Type::Unrecognised(201), b"owner".as_slice()),
        (block::Type::Unrecognised(202), b"handle".as_slice()),
    ] {
        let block = reparsed
            .blocks
            .values()
            .find(|b| b.block_type == block_type)
            .unwrap_or_else(|| panic!("the {block_type:?} edit reaches the rebuild"));
        assert_eq!(block.payload(&new_data), Some(body));
    }
}

// Two handles edit one owner's editor in turn: the second starts with no edit
// of its own, targets the first's insert, and both handles' edits reach the
// owner's one rebuild.
#[test]
fn extension_editor_handles_edit_one_owner_in_turn() {
    let (bundle, data) = make_bundle_with_hop_count();
    let mut owner = Editor::new(&bundle, &data);
    let first = {
        let mut editor = ExtensionEditor::new(&mut owner);
        let first = editor
            .insert(
                block::Type::Unrecognised(201),
                block::Flags::default(),
                crc::CrcType::None,
                b"first".as_slice().into(),
            )
            .expect("the first handle inserts");
        assert!(editor.is_modified());
        first
    };

    let mut editor = ExtensionEditor::new(&mut owner);
    assert!(!editor.is_modified(), "a new handle has made no edit");
    editor
        .replace(first, b"replaced".as_slice().into())
        .expect("the second handle replaces the first's insert");
    let second = editor
        .insert(
            block::Type::Unrecognised(202),
            block::Flags::default(),
            crc::CrcType::None,
            b"second".as_slice().into(),
        )
        .expect("the second handle inserts");
    assert!(editor.is_modified());

    let (_, chunks) = owner.rebuild_bundle().expect("materialise");
    let new_data = Chunk::flatten(chunks, &data);
    let reparsed = reparse(&new_data);
    assert_eq!(
        reparsed.blocks[&first].payload(&new_data),
        Some(b"replaced".as_slice())
    );
    assert_eq!(
        reparsed.blocks[&second].payload(&new_data),
        Some(b"second".as_slice())
    );
}

// === ExtensionEditor: the parser's accept-set at call time =============

// A well-formed Hop Count body.
fn hop_count_body() -> Box<[u8]> {
    emit(&hop_info::HopInfo {
        limit: NonZeroU8::new(30).unwrap(),
        count: 0,
    })
    .0
    .into()
}

// A parsed bundle built with the given source and bundle flags.
fn make_bundle_from(source: &str, flags: bundle::Flags) -> (Bundle, Box<[u8]>) {
    let (_, data) = builder::Builder::new(source.parse().unwrap(), "ipn:2.0".parse().unwrap())
        .with_flags(flags)
        .with_payload(b"Hello".as_slice().into())
        .build(creation_timestamp::CreationTimestamp::now())
        .unwrap();
    let bundle = reparse(&data);
    (bundle, data)
}

// Insert an Unrecognised(200) block with `report_on_failure` set.
fn insert_reporting_block(editor: &mut ExtensionEditor<'_, '_>) -> extension_editor::Result<u64> {
    editor.insert(
        block::Type::Unrecognised(200),
        block::Flags {
            report_on_failure: true,
            ..Default::default()
        },
        crc::CrcType::None,
        b"ext-data".as_slice().into(),
    )
}

#[test]
fn extension_editor_refuses_report_on_failure_the_bundle_forbids() {
    // RFC 9171 §4.2.3-4/-5: a null-source bundle (which must also be
    // unfragmentable) and an administrative record both forbid the flag.
    let null_source = make_bundle_from(
        "dtn:none",
        bundle::Flags {
            do_not_fragment: true,
            ..Default::default()
        },
    );
    let admin_record = make_bundle_from(
        "ipn:1.0",
        bundle::Flags {
            is_admin_record: true,
            ..Default::default()
        },
    );
    for (bundle, data) in [&null_source, &admin_record] {
        assert!(
            bundle.primary.forbids_report_on_failure(),
            "precondition: the fixture forbids report_on_failure"
        );
        let mut owner = Editor::new(bundle, data);
        let mut editor = ExtensionEditor::new(&mut owner);
        assert!(matches!(
            insert_reporting_block(&mut editor),
            Err(extension_editor::Error::Invalid(Bpv7Error::InvalidFlags))
        ));
        assert!(!editor.is_modified(), "a refusal is not an edit");
    }

    // Control: an ordinary bundle takes the same insert, and the rewrite
    // re-parses.
    let (bundle, data) = make_bundle();
    assert!(!bundle.primary.forbids_report_on_failure());
    let mut owner = Editor::new(&bundle, &data);
    let mut editor = ExtensionEditor::new(&mut owner);
    let inserted = insert_reporting_block(&mut editor).expect("the insert is accepted");
    let (_, chunks) = owner.rebuild_bundle().expect("an edit materialises");
    let rewritten = reparse(&Chunk::flatten(chunks, &data));
    assert!(rewritten.blocks[&inserted].flags.report_on_failure);
}

// A named bit carried in `unrecognised` is the flag it encodes: the editor
// refuses `report_on_failure`'s alias on an administrative record as the
// forbidden flag, and on an ordinary bundle the alias reports, with a
// genuinely unrecognised bit passing through.
#[test]
fn extension_editor_canonicalizes_unrecognised_aliases_of_named_flags() {
    fn aliased() -> block::Flags {
        block::Flags {
            unrecognised: (1 << 1) | (1 << 8),
            ..Default::default()
        }
    }

    let (bundle, data) = make_bundle_from(
        "ipn:1.0",
        bundle::Flags {
            is_admin_record: true,
            ..Default::default()
        },
    );
    let mut owner = Editor::new(&bundle, &data);
    let mut editor = ExtensionEditor::new(&mut owner);
    assert!(matches!(
        editor.insert(
            block::Type::Unrecognised(200),
            aliased(),
            crc::CrcType::None,
            b"ext-data".as_slice().into(),
        ),
        Err(extension_editor::Error::Invalid(Bpv7Error::InvalidFlags))
    ));
    assert!(!editor.is_modified(), "a refusal is not an edit");

    let (bundle, data) = make_bundle_from("ipn:1.0", bundle::Flags::default());
    let mut owner = Editor::new(&bundle, &data);
    let mut editor = ExtensionEditor::new(&mut owner);
    let inserted = editor
        .insert(
            block::Type::Unrecognised(200),
            aliased(),
            crc::CrcType::None,
            b"ext-data".as_slice().into(),
        )
        .expect("an ordinary bundle permits the flag");
    let (_, chunks) = owner.rebuild_bundle().expect("an edit materialises");
    let rewritten = reparse(&Chunk::flatten(chunks, &data));
    let flags = &rewritten.blocks[&inserted].flags;
    assert!(flags.report_on_failure);
    assert_eq!(flags.unrecognised, 1 << 8);
}

#[test]
fn extension_editor_refuses_an_unrecognised_crc_type() {
    let (bundle, data) = make_bundle();
    let mut owner = Editor::new(&bundle, &data);
    let mut editor = ExtensionEditor::new(&mut owner);
    assert!(matches!(
        editor.insert(
            block::Type::Unrecognised(200),
            block::Flags::default(),
            crc::CrcType::Unrecognised(5),
            b"ext-data".as_slice().into(),
        ),
        Err(extension_editor::Error::Invalid(Bpv7Error::InvalidCrc(
            crc::Error::InvalidType(5)
        )))
    ));
    assert!(!editor.is_modified());

    // Control: each recognised CRC type is accepted and the inserted block
    // carries it — the re-parse checks the CRC value too.
    for crc_type in [crc::CrcType::CRC16_X25, crc::CrcType::CRC32_CASTAGNOLI] {
        let mut owner = Editor::new(&bundle, &data);
        let mut editor = ExtensionEditor::new(&mut owner);
        let inserted = editor
            .insert(
                block::Type::Unrecognised(200),
                block::Flags::default(),
                crc_type,
                b"ext-data".as_slice().into(),
            )
            .expect("a recognised CRC type is accepted");
        let (_, chunks) = owner.rebuild_bundle().expect("an edit materialises");
        let rewritten = reparse(&Chunk::flatten(chunks, &data));
        assert_eq!(rewritten.blocks[&inserted].crc_type, crc_type);
    }
}

// Insert `body` as `block_type` into a fresh bundle, expecting a refusal;
// returns the parser error the refusal carries.
fn refused_insert(block_type: block::Type, body: &[u8]) -> Bpv7Error {
    let (bundle, data) = make_bundle();
    let mut owner = Editor::new(&bundle, &data);
    let mut editor = ExtensionEditor::new(&mut owner);
    let result = editor.insert(
        block_type,
        block::Flags::default(),
        crc::CrcType::None,
        body.into(),
    );
    assert!(!editor.is_modified(), "a refusal is not an edit");
    match result {
        Err(extension_editor::Error::UndecodableBody {
            block_type: checked,
            source,
        }) => {
            assert_eq!(checked, block_type, "the refusal names the type checked");
            *source
        }
        other => panic!("{block_type:?} must be refused as UndecodableBody, got {other:?}"),
    }
}

#[test]
fn extension_editor_refuses_undecodable_well_known_insert_bodies() {
    // Each type's body decoder rejects a CBOR text string ("bad") with its
    // own error, and the refusal carries exactly that error.
    let bad = b"\x63bad".as_slice();
    assert!(matches!(
        refused_insert(block::Type::PreviousNode, bad),
        Bpv7Error::InvalidEid(eid::Error::InvalidCBOR(CborError::IncorrectType(..)))
    ));
    assert!(matches!(
        refused_insert(block::Type::BundleAge, bad),
        Bpv7Error::InvalidCBOR(CborError::IncorrectType(..))
    ));
    assert!(matches!(
        refused_insert(block::Type::HopCount, bad),
        Bpv7Error::InvalidCBOR(CborError::IncorrectType(..))
    ));
    // The `Unrecognised` alias of Hop Count's code is validated as a Hop
    // Count: a bare integer is not the Hop Count array.
    assert!(matches!(
        refused_insert(block::Type::Unrecognised(10), &[0x00]),
        Bpv7Error::InvalidCBOR(CborError::IncorrectType(..))
    ));

    // Control: a valid body of each type is accepted and re-parses.
    let valid_bodies: [(block::Type, Box<[u8]>); 3] = [
        (
            block::Type::PreviousNode,
            emit(&"ipn:3.0".parse::<eid::Eid>().unwrap()).0.into(),
        ),
        (block::Type::BundleAge, emit(&0u64).0.into()),
        (block::Type::HopCount, hop_count_body()),
    ];
    for (block_type, valid) in valid_bodies {
        let (bundle, data) = make_bundle();
        let mut owner = Editor::new(&bundle, &data);
        let mut editor = ExtensionEditor::new(&mut owner);
        let inserted = editor
            .insert(
                block_type,
                block::Flags::default(),
                crc::CrcType::None,
                valid.clone(),
            )
            .expect("a valid body is accepted");
        let (_, chunks) = owner.rebuild_bundle().expect("an edit materialises");
        let rewritten_data = Chunk::flatten(chunks, &data);
        let block = &reparse(&rewritten_data).blocks[&inserted];
        assert_eq!(block.block_type, block_type);
        assert_eq!(block.payload(&rewritten_data), Some(&*valid));
    }
}

#[test]
fn extension_editor_refuses_an_undecodable_well_known_replacement() {
    let (bundle, data) = make_bundle_with_hop_count();
    let hop = bundle
        .blocks
        .iter()
        .find(|(_, b)| matches!(b.block_type, block::Type::HopCount))
        .map(|(n, _)| *n)
        .expect("the hop count is present");
    let mut owner = Editor::new(&bundle, &data);
    let mut editor = ExtensionEditor::new(&mut owner);
    // Well-formed CBOR, but a hop limit of 0 is outside RFC 9171 §4.4.3's
    // 1..=255: the semantic check refuses it, not just the shape check.
    let Err(extension_editor::Error::UndecodableBody {
        block_type: block::Type::HopCount,
        source,
    }) = editor.replace(hop, [0x82, 0x00, 0x00].as_slice().into())
    else {
        panic!("an out-of-range hop limit must be refused as UndecodableBody");
    };
    assert!(matches!(*source, Bpv7Error::InvalidHopLimit(0)));
    assert!(!editor.is_modified());

    // Control: a valid body is accepted, and the replace changes the data
    // alone — the block keeps its flags and CRC type.
    let replacement = hop_info::HopInfo {
        limit: NonZeroU8::new(30).unwrap(),
        count: 1,
    };
    editor
        .replace(hop, emit(&replacement).0.into())
        .expect("a valid body is accepted");
    let (_, chunks) = owner.rebuild_bundle().expect("an edit materialises");
    let rewritten_data = Chunk::flatten(chunks, &data);
    let rewritten = reparse(&rewritten_data);
    let original = &bundle.blocks[&hop];
    let replaced = &rewritten.blocks[&hop];
    assert_eq!(replaced.flags, original.flags);
    assert_eq!(replaced.crc_type, original.crc_type);
    assert_eq!(
        replaced
            .extract::<hop_info::HopInfo>(&rewritten_data)
            .unwrap(),
        Some(replacement)
    );
}

// === insert_block replace-by-type: BIB/BCB coverage parity =============

// A scope under which two targets can share one BIB: no security header
// (RFC 9172 erratum 8723), with or without the primary block.
fn shared(include_primary_block: bool) -> ScopeFlags {
    ScopeFlags {
        include_primary_block,
        include_security_header: false,
        ..ScopeFlags::default()
    }
}

// A scope that leaves the primary block out of an operation's input, so a
// primary edit does not break it.
fn primary_excluded() -> ScopeFlags {
    ScopeFlags {
        include_primary_block: false,
        ..ScopeFlags::default()
    }
}

// A bundle whose Hop Count block is BIB-signed under `scope`: (bundle,
// data, Hop Count block number, BIB block number, signing key). With
// `sign_primary` the same BIB also signs the primary block, which takes a
// scope the two targets can share (`shared`).
fn make_signed_hop_count(
    sign_primary: bool,
    scope: ScopeFlags,
) -> (Bundle, Box<[u8]>, u64, u64, key::Key) {
    let (bundle, data) = make_bundle_with_hop_count();
    let hop = bundle
        .blocks
        .iter()
        .find(|(_, b)| matches!(b.block_type, block::Type::HopCount))
        .map(|(n, _)| *n)
        .expect("the hop count block is present");
    let kek: key::Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "HS256+A128KW",
        "key_ops": ["sign", "verify", "wrapKey", "unwrapKey"],
        "k": rand_k(16)
    }))
    .unwrap();
    let mut signing = signer::Signer::new(&bundle, &data);
    if sign_primary {
        signing
            .sign_block(
                0,
                signer::Context::HMAC_SHA2(scope.clone()),
                "ipn:2.1".parse().unwrap(),
                &kek,
            )
            .expect("sign the primary block");
    }
    signing
        .sign_block(
            hop,
            signer::Context::HMAC_SHA2(scope),
            "ipn:2.1".parse().unwrap(),
            &kek,
        )
        .expect("sign the hop count block");
    let signed_bytes = signing.rebuild().expect("rebuild signed");
    let signed = reparse(&signed_bytes);
    let bib = signed
        .blocks
        .iter()
        .find(|(_, b)| matches!(b.block_type, block::Type::BlockIntegrity))
        .map(|(n, _)| *n)
        .expect("the BIB is present");
    if sign_primary {
        assert_eq!(
            signed.blocks[&0].bib,
            block::BibCoverage::Some(bib),
            "one BIB covers the primary and the Hop Count"
        );
    }
    (signed, signed_bytes, hop, bib, kek)
}

#[test]
fn insert_block_replace_strips_bib_coverage_like_update_block() {
    let (signed, signed_bytes, hop, _, _) = make_signed_hop_count(false, ScopeFlags::default());

    let mut editor = Editor::new(&signed, &signed_bytes);
    editor
        .insert_block(block::Type::HopCount)
        .unwrap()
        .with_data(
            emit(&hop_info::HopInfo {
                limit: NonZeroU8::new(30).unwrap(),
                count: 1,
            })
            .0
            .into(),
        )
        .rebuild();
    // Replace the signed hop count via the replace-by-type door.
    let (rebuilt, chunks) = editor
        .rebuild_bundle()
        .expect("rebuild the replaced bundle");

    // In-memory and wire agree: no BIB claims the replaced block.
    assert!(
        matches!(
            rebuilt.blocks.get(&hop).unwrap().bib,
            block::BibCoverage::None
        ),
        "the rebuilt Bundle must not report BIB coverage on the replaced block"
    );
    let new_data = Chunk::flatten(chunks, &signed_bytes);
    let parsed =
        parse::parse(Bytes::copy_from_slice(&new_data)).expect("the emitted wire form parses");
    assert!(
        parsed
            .bibs
            .values()
            .all(|ops| !ops.operations().contains_key(&hop)),
        "no BIB on the wire may still target the block whose body was replaced"
    );
    assert!(
        matches!(
            parsed.bundle.blocks.get(&hop).unwrap().bib,
            block::BibCoverage::None
        ),
        "a reparse agrees the replaced block is uncovered"
    );
}

#[test]
fn insert_block_replace_refuses_an_encrypted_bib() {
    let (signed, signed_bytes, hop, _, _) = make_signed_hop_count(false, ScopeFlags::default());

    // Encrypt the signed hop count: the cascade also encrypts its BIB.
    let enc_key: key::Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "A128KW",
        "enc": "A128GCM",
        "key_ops": ["encrypt", "decrypt", "wrapKey", "unwrapKey"],
        "k": rand_k(16)
    }))
    .unwrap();
    let flags = ScopeFlags {
        include_security_header: false,
        ..ScopeFlags::default()
    };
    let mut encryptor = encryptor::Encryptor::new(&signed, &signed_bytes);
    encryptor
        .encrypt_block(
            hop,
            encryptor::Context::AES_GCM(flags),
            "ipn:2.1".parse().unwrap(),
            &enc_key,
        )
        .expect("encrypt the signed hop count");
    let encrypted_bytes = encryptor.rebuild().expect("rebuild encrypted");
    let encrypted = reparse(&encrypted_bytes);

    let mut editor = Editor::new(&encrypted, &encrypted_bytes);
    // A structural (keyless) parse cannot prove what the encrypted BIB
    // covers, and the hop count is BCB-covered, so it may be a hidden
    // target: it reads as Maybe, and the replace refuses on unprovable
    // coverage, exactly as update_block does. (BibIsEncrypted is the
    // verify-stamped shape, where coverage is known to be Some.)
    let result = editor.insert_block(block::Type::HopCount);
    assert!(
        matches!(
            result,
            Err(Error::MaybeHasBib(n)) if n == hop
        ),
        "replacing a block under an encrypted BIB must refuse, as update_block does"
    );
}

#[test]
fn insert_block_replace_proceeds_on_a_bystander() {
    // The forwarder's shape: the payload is signed then encrypted (so its
    // BIB is encrypted too), and the relay must rewrite a hop count no BCB
    // covers. A conformant encrypted BIB cannot target it, so the replace
    // goes ahead and leaves every BPSec block exactly as it found it.
    let (bundle, data) = make_bundle_with_hop_count();
    let hop = bundle
        .blocks
        .iter()
        .find(|(_, b)| matches!(b.block_type, block::Type::HopCount))
        .map(|(n, _)| *n)
        .expect("the hop count block is present");
    let kek: key::Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "HS256+A128KW",
        "key_ops": ["sign", "verify", "wrapKey", "unwrapKey"],
        "k": rand_k(16)
    }))
    .unwrap();
    let mut signer = signer::Signer::new(&bundle, &data);
    signer
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(ScopeFlags::default()),
            "ipn:2.1".parse().unwrap(),
            &kek,
        )
        .expect("sign the payload");
    let signed_bytes = signer.rebuild().expect("rebuild signed");
    let signed = reparse(&signed_bytes);
    let enc_key: key::Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "A128KW",
        "enc": "A128GCM",
        "key_ops": ["encrypt", "decrypt", "wrapKey", "unwrapKey"],
        "k": rand_k(16)
    }))
    .unwrap();
    let flags = ScopeFlags {
        include_security_header: false,
        ..ScopeFlags::default()
    };
    let mut encryptor = encryptor::Encryptor::new(&signed, &signed_bytes);
    encryptor
        .encrypt_block(
            1,
            encryptor::Context::AES_GCM(flags),
            "ipn:2.1".parse().unwrap(),
            &enc_key,
        )
        .expect("encrypt the payload (and so its covering BIB)");
    let encrypted_bytes = encryptor.rebuild().expect("rebuild encrypted");
    let encrypted = reparse(&encrypted_bytes);
    let hop_block = encrypted.blocks.get(&hop).unwrap();
    assert!(
        matches!(hop_block.bib, block::BibCoverage::None) && hop_block.bcb.is_none(),
        "the sweep must leave a hop count no BCB covers uncovered"
    );

    let mut editor = Editor::new(&encrypted, &encrypted_bytes);
    editor
        .insert_block(block::Type::HopCount)
        .unwrap()
        .with_data(
            emit(&hop_info::HopInfo {
                limit: NonZeroU8::new(30).unwrap(),
                count: 1,
            })
            .0
            .into(),
        )
        .rebuild();
    let new_data = editor
        .rebuild()
        .map(|c| Chunk::flatten(c, &encrypted_bytes))
        .expect("the bystander replace rebuilds");
    let replaced = reparse(&new_data);
    let hop_info = replaced
        .blocks
        .get(&hop)
        .unwrap()
        .extract::<hop_info::HopInfo>(&new_data)
        .expect("the hop count decodes")
        .expect("the hop count is resident");
    assert_eq!(hop_info.count, 1);

    // Every block the encrypted BIB or a BCB protects or occupies — the
    // payload, the BIB, the BCBs — is byte-identical after the replace.
    for (n, before) in encrypted.blocks.iter().filter(|(_, b)| {
        b.bcb.is_some()
            || matches!(
                b.block_type,
                block::Type::BlockIntegrity | block::Type::BlockSecurity
            )
    }) {
        let after = replaced.blocks.get(n).expect("the block survives");
        assert_eq!(after.block_type, before.block_type);
        assert_eq!(
            after.payload(&new_data),
            before.payload(&encrypted_bytes),
            "block {n} must be untouched by the bystander replace"
        );
    }
}

fn hs256_key() -> key::Key {
    serde_json::from_value(serde_json::json!({
        "kty": "oct",
        "alg": "HS256",
        "key_ops": ["sign", "verify"],
        "k": rand_k(32)
    }))
    .unwrap()
}

// An AES-GCM key for the encryption fixtures below; its value is
// immaterial, so it is generated.
fn aes_key() -> key::Key {
    serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "A128KW",
        "enc": "A128GCM",
        "key_ops": ["encrypt", "decrypt", "wrapKey", "unwrapKey"],
        "k": rand_k(16)
    }))
    .unwrap()
}

// Encrypt block `n` of (bundle, data) with `key`, returning the reparsed
// bundle and its bytes. The security header stays out of the AAD, as in the
// other encryption fixtures here.
fn encrypt(bundle: &Bundle, data: &[u8], n: u64, key: &key::Key) -> (Bundle, Box<[u8]>) {
    encrypt_scoped(
        bundle,
        data,
        n,
        key,
        ScopeFlags {
            include_security_header: false,
            ..ScopeFlags::default()
        },
    )
}

// `encrypt` under the AAD scope `flags`.
fn encrypt_scoped(
    bundle: &Bundle,
    data: &[u8],
    n: u64,
    key: &key::Key,
    flags: ScopeFlags,
) -> (Bundle, Box<[u8]>) {
    let mut encryptor = encryptor::Encryptor::new(bundle, data);
    encryptor
        .encrypt_block(
            n,
            encryptor::Context::AES_GCM(flags),
            "ipn:2.1".parse().unwrap(),
            key,
        )
        .expect("encrypt the block");
    let bytes = encryptor.rebuild().expect("rebuild encrypted");
    (reparse(&bytes), bytes)
}

#[test]
fn insert_block_replace_refuses_a_resolved_encrypted_bib() {
    // A key source resolves the encrypted BIB's targets: the hop count's BIB is
    // BCB-encrypted, and the replace refuses with BibIsEncrypted — the
    // target cannot be stripped from the BIB's ciphertext.
    let (signed, signed_bytes, hop, bib, _) = make_signed_hop_count(false, ScopeFlags::default());
    let enc_key = aes_key();
    let (_, encrypted_bytes) = encrypt(&signed, &signed_bytes, hop, &enc_key);

    let parse::Parsed { data, bundle, .. } =
        parse::parse(Bytes::copy_from_slice(&encrypted_bytes)).expect("parse encrypted");
    assert_eq!(bundle.blocks[&hop].bib, block::BibCoverage::Maybe);
    assert!(
        bundle.blocks[&bib].bcb.is_some(),
        "the covering BIB is itself encrypted"
    );
    // Decrypting the BIB is all it takes to learn its targets; the signing
    // key stays out, since KeySet serves the first key whose operations
    // match and the HS256+A128KW key would answer the BCB's unwrap.
    let keys = key::KeySet::new(vec![enc_key]);

    let mut editor = Editor::new(&bundle, &data).with_key_source(&keys);
    let Err(Error::BibIsEncrypted(n)) = editor.insert_block(block::Type::HopCount) else {
        panic!("the replace must refuse");
    };
    assert_eq!(n, hop);
    // The editor keeps what it resolved.
    let (rebuilt, _) = editor
        .rebuild_bundle()
        .expect("the refused editor rebuilds");
    assert_eq!(rebuilt.blocks[&hop].bib, block::BibCoverage::Some(bib));
}

// RFC 9172 §5.1.1 removal of a signed-then-encrypted block by a node that
// holds the key: the cascade decrypts the BIB, strips the block from it,
// and drops the emptied BIB with the BCB's operation on it, so the BIB
// never leaves in plaintext under a BCB that still lists it.
#[test]
fn remove_blocks_drops_an_emptied_encrypted_bib() {
    let (signed, signed_bytes, hop, bib, _) = make_signed_hop_count(false, ScopeFlags::default());
    let enc_key = aes_key();
    let (encrypted, encrypted_bytes) = encrypt(&signed, &signed_bytes, hop, &enc_key);
    let keys = key::KeySet::new(vec![enc_key]);

    let mut editor = Editor::new(&encrypted, &encrypted_bytes).with_key_source(&keys);
    let removed = editor
        .remove_blocks(&HashSet::from([hop]))
        .expect("remove the hop count");
    assert_eq!(removed, HashSet::from([hop]));
    let out = editor
        .rebuild()
        .map(|c| Chunk::flatten(c, &encrypted_bytes))
        .expect("rebuild after the removal");
    let out = reparse(&out);

    assert!(!out.blocks.contains_key(&hop), "the hop count is removed");
    assert!(!out.blocks.contains_key(&bib), "its emptied BIB goes too");
    assert!(
        out.blocks.values().all(|b| !matches!(
            b.block_type,
            block::Type::BlockIntegrity | block::Type::BlockSecurity
        )),
        "no security block survives: the BCB covered only the two removed blocks"
    );
}

// The same with a BIB shared by the payload and the hop count: removing the
// hop count would shrink the encrypted BIB, which only its BCB's source may
// encrypt again, so the removal is refused even with that key.
#[test]
fn remove_blocks_refuses_to_shrink_a_shared_encrypted_bib() {
    let (bundle, data) = make_bundle_with_hop_count();
    let hop = bundle
        .blocks
        .iter()
        .find(|(_, b)| matches!(b.block_type, block::Type::HopCount))
        .map(|(n, _)| *n)
        .expect("the hop count block is present");
    let sign_key: key::Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "HS256+A128KW",
        "key_ops": ["sign", "verify", "wrapKey", "unwrapKey"],
        "k": rand_k(16)
    }))
    .unwrap();
    // One BIB over both targets: a scope without the security header shares.
    let context = signer::Context::HMAC_SHA2(shared(false));
    let mut signer = signer::Signer::new(&bundle, &data);
    signer
        .sign_block(1, context.clone(), "ipn:2.1".parse().unwrap(), &sign_key)
        .expect("sign the payload");
    signer
        .sign_block(hop, context, "ipn:2.1".parse().unwrap(), &sign_key)
        .expect("sign the hop count");
    let signed_bytes = signer.rebuild().expect("rebuild signed");
    let signed = reparse(&signed_bytes);
    let bib = *signed
        .blocks
        .iter()
        .find(|(_, b)| matches!(b.block_type, block::Type::BlockIntegrity))
        .expect("the shared BIB is present")
        .0;
    let enc_key = aes_key();
    let (encrypted, encrypted_bytes) = encrypt(&signed, &signed_bytes, hop, &enc_key);
    let keys = key::KeySet::new(vec![enc_key]);

    let mut editor = Editor::new(&encrypted, &encrypted_bytes).with_key_source(&keys);
    let refused = editor.remove_blocks(&HashSet::from([hop])).map(|_| ());
    assert!(
        matches!(
            refused,
            Err(Error::ShrinksEncryptedBib { block, bib: b }) if block == hop && b == bib
        ),
        "{refused:?}"
    );
}

// A Previous Node or Bundle Age block encrypted on its own never reads `Maybe`:
// no valid bundle has an encrypted BIB over either. A Hop Count beside them
// still does, since a signature on one can stand.
#[test]
fn a_previous_node_or_bundle_age_is_never_maybe() {
    let (_, data) = builder::Builder::new("ipn:1.0".parse().unwrap(), "ipn:2.0".parse().unwrap())
        .add_extension_block(block::Type::PreviousNode)
        .unwrap()
        .build(emit(&"ipn:3.0".parse::<eid::Eid>().unwrap()).0.into())
        .add_extension_block(block::Type::BundleAge)
        .unwrap()
        .build(emit(&5_000u64).0.into())
        .with_hop_count(&hop_info::HopInfo {
            limit: NonZeroU8::new(30).unwrap(),
            count: 0,
        })
        .with_payload("Hello".as_bytes().into())
        .build(creation_timestamp::CreationTimestamp::now())
        .unwrap();
    let mut data = data;
    let mut bundle = reparse(&data);
    let number = |bundle: &Bundle, block_type: block::Type| {
        *bundle
            .blocks
            .iter()
            .find(|(_, b)| b.block_type == block_type)
            .expect("the block is present")
            .0
    };
    let (previous, age, hop) = (
        number(&bundle, block::Type::PreviousNode),
        number(&bundle, block::Type::BundleAge),
        number(&bundle, block::Type::HopCount),
    );

    let enc_key = aes_key();
    for target in [previous, age, hop] {
        (bundle, data) = encrypt(&bundle, &data, target, &enc_key);
    }
    let sign_key: key::Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "HS256",
        "key_ops": ["sign", "verify"],
        "k": rand_k(16)
    }))
    .unwrap();
    let mut signer = signer::Signer::new(&bundle, &data);
    signer
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(ScopeFlags::default()),
            "ipn:2.1".parse().unwrap(),
            &sign_key,
        )
        .expect("sign the payload");
    let signed_bytes = signer.rebuild().expect("rebuild signed");
    let (both, both_bytes) = encrypt(&reparse(&signed_bytes), &signed_bytes, 1, &enc_key);

    assert_eq!(both.blocks[&previous].bib, block::BibCoverage::None);
    assert_eq!(both.blocks[&age].bib, block::BibCoverage::None);
    assert_eq!(both.blocks[&hop].bib, block::BibCoverage::Maybe);

    let mut editor = Editor::new(&both, &both_bytes);
    editor
        .insert_block(block::Type::PreviousNode)
        .unwrap()
        .with_data(emit(&"ipn:4.0".parse::<eid::Eid>().unwrap()).0.into())
        .rebuild();
    let replaced = editor
        .rebuild()
        .map(|c| Chunk::flatten(c, &both_bytes))
        .expect("a keyless editor replaces the Previous Node");
    let replaced = reparse(&replaced);
    assert!(
        replaced.blocks[&previous].bcb.is_none(),
        "the replacement is plaintext"
    );
}

// A hop count encrypted on its own reads `Maybe` once the payload is signed and
// encrypted with its BIB: a keyless editor refuses to replace it, and one with
// the BIB's key finds the BIB does not cover it and replaces it.
#[test]
fn a_key_source_resolves_maybe_coverage() {
    let (bundle, data) = make_bundle_with_hop_count();
    let hop = bundle
        .blocks
        .iter()
        .find(|(_, b)| matches!(b.block_type, block::Type::HopCount))
        .map(|(n, _)| *n)
        .expect("the hop count block is present");
    let enc_key = aes_key();
    let (encrypted, encrypted_bytes) = encrypt(&bundle, &data, hop, &enc_key);
    let sign_key: key::Key = serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "HS256",
        "key_ops": ["sign", "verify"],
        "k": rand_k(16)
    }))
    .unwrap();
    let mut signer = signer::Signer::new(&encrypted, &encrypted_bytes);
    signer
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(ScopeFlags::default()),
            "ipn:2.1".parse().unwrap(),
            &sign_key,
        )
        .expect("sign the payload");
    let signed_bytes = signer.rebuild().expect("rebuild signed");
    let (both, both_bytes) = encrypt(&reparse(&signed_bytes), &signed_bytes, 1, &enc_key);
    assert_eq!(both.blocks[&hop].bib, block::BibCoverage::Maybe);

    let mut editor = Editor::new(&both, &both_bytes);
    assert!(matches!(
        editor.insert_block(block::Type::HopCount),
        Err(Error::MaybeHasBib(n))
            if n == hop
    ));

    let keys = key::KeySet::new(vec![enc_key]);
    let mut editor = Editor::new(&both, &both_bytes);
    // No BIB covers it: removing its integrity has nothing to strip, and
    // removing it strips only its BCB operation.
    assert!(matches!(
        editor.remove_integrity(hop),
        Err(Error::MaybeHasBib(n))
            if n == hop
    ));
    let mut editor = Editor::new(&both, &both_bytes).with_key_source(&keys);
    assert!(matches!(
        editor.remove_integrity(hop),
        Err(Error::NotSigned)
    ));
    let mut editor = Editor::new(&both, &both_bytes);
    assert!(matches!(
        editor.remove_block(hop),
        Err(Error::MaybeHasBib(n))
            if n == hop
    ));
    let mut editor = Editor::new(&both, &both_bytes).with_key_source(&keys);
    editor.remove_block(hop).expect("remove the hop count");
    let (removed, _) = editor
        .rebuild_bundle()
        .expect("rebuild without the hop count");
    assert!(!removed.blocks.contains_key(&hop));

    let new_body = emit(&hop_info::HopInfo {
        limit: NonZeroU8::new(30).unwrap(),
        count: 1,
    })
    .0;
    let mut editor = Editor::new(&both, &both_bytes).with_key_source(&keys);
    editor
        .insert_block(block::Type::HopCount)
        .unwrap()
        .with_data(new_body.clone().into())
        .rebuild();
    let (rebuilt, chunks) = editor.rebuild_bundle().expect("rebuild with fresh data");
    assert_eq!(rebuilt.blocks[&hop].bib, block::BibCoverage::None);
    let new_data = Chunk::flatten(chunks, &both_bytes);
    let replaced = parse::parse(Bytes::copy_from_slice(&new_data))
        .expect("the emitted wire form parses")
        .bundle;
    assert_eq!(
        replaced.blocks[&hop].payload(&new_data),
        Some(new_body.as_slice())
    );
}

#[test]
fn insert_block_replace_of_a_bcb_only_block_needs_fresh_data() {
    // An encrypted hop count no BIB covers: the replace strips it from its
    // BCB and hands back a builder with no data, its body being ciphertext.
    let (bundle, data) = make_bundle_with_hop_count();
    let hop = bundle
        .blocks
        .iter()
        .find(|(_, b)| matches!(b.block_type, block::Type::HopCount))
        .map(|(n, _)| *n)
        .expect("the hop count block is present");
    let (encrypted, encrypted_bytes) = encrypt(&bundle, &data, hop, &aes_key());
    let hop_block = encrypted.blocks.get(&hop).unwrap();
    assert!(
        hop_block.bcb.is_some() && matches!(hop_block.bib, block::BibCoverage::None),
        "the hop count is BCB-covered and nothing else"
    );

    let mut editor = Editor::new(&encrypted, &encrypted_bytes);
    editor
        .insert_block(block::Type::HopCount)
        .unwrap()
        .with_flags(block::Flags::default())
        .rebuild();
    // Flags alone leave the builder data-less, and the rebuild refuses.
    let result = editor.rebuild();
    assert!(matches!(
        result,
        Err(Error::Builder(builder::Error::NoBlockData))
    ));

    // Fresh data rebuilds, and neither the rebuilt bundle nor the wire
    // keeps the block under its old BCB.
    let new_body = emit(&hop_info::HopInfo {
        limit: NonZeroU8::new(30).unwrap(),
        count: 1,
    })
    .0;
    let mut editor = Editor::new(&encrypted, &encrypted_bytes);
    editor
        .insert_block(block::Type::HopCount)
        .unwrap()
        .with_data(new_body.clone().into())
        .rebuild();
    let (rebuilt, chunks) = editor.rebuild_bundle().expect("rebuild with fresh data");
    assert!(rebuilt.blocks.get(&hop).unwrap().bcb.is_none());
    let new_data = Chunk::flatten(chunks, &encrypted_bytes);
    let parsed =
        parse::parse(Bytes::copy_from_slice(&new_data)).expect("the emitted wire form parses");
    assert!(
        parsed
            .bcbs
            .values()
            .all(|ops| !ops.operations().contains_key(&hop)),
        "no BCB on the wire may still target the replaced block"
    );
    let replaced = parsed.bundle.blocks.get(&hop).unwrap();
    assert!(replaced.bcb.is_none());
    assert_eq!(replaced.payload(&new_data), Some(new_body.as_slice()));
}

#[test]
fn insert_block_replace_keeps_an_uncovered_blocks_flags_and_crc() {
    // The common forwarding case: an uncovered hop count with non-default
    // flags and a CRC. Replacing its data keeps both, and the rebuilt
    // bundle agrees with a reparse.
    let flags = block::Flags {
        must_replicate: true,
        report_on_failure: true,
        delete_block_on_failure: true,
        ..Default::default()
    };
    let (_, data) = builder::Builder::new("ipn:1.0".parse().unwrap(), "ipn:2.0".parse().unwrap())
        .add_extension_block(block::Type::HopCount)
        .expect("add the hop count")
        .with_flags(flags.clone())
        .with_crc_type(crc::CrcType::CRC32_CASTAGNOLI)
        .build(
            emit(&hop_info::HopInfo {
                limit: NonZeroU8::new(30).unwrap(),
                count: 0,
            })
            .0
            .into(),
        )
        .with_payload("Hello".as_bytes().into())
        .build(creation_timestamp::CreationTimestamp::now())
        .unwrap();
    let bundle = reparse(&data);
    let hop = bundle
        .blocks
        .iter()
        .find(|(_, b)| matches!(b.block_type, block::Type::HopCount))
        .map(|(n, _)| *n)
        .expect("the hop count block is present");

    let mut editor = Editor::new(&bundle, &data);
    editor
        .insert_block(block::Type::HopCount)
        .unwrap()
        .with_data(
            emit(&hop_info::HopInfo {
                limit: NonZeroU8::new(30).unwrap(),
                count: 1,
            })
            .0
            .into(),
        )
        .rebuild();
    let (rebuilt, chunks) = editor
        .rebuild_bundle()
        .expect("rebuild the replaced bundle");
    let new_data = Chunk::flatten(chunks, &data);
    assert_rebuild_matches_parse(&rebuilt, &new_data);

    let replaced = reparse(&new_data);
    let hop_block = replaced.blocks.get(&hop).unwrap();
    assert_eq!(hop_block.flags, flags);
    assert_eq!(hop_block.crc_type, crc::CrcType::CRC32_CASTAGNOLI);
    let hop_info = hop_block
        .extract::<hop_info::HopInfo>(&new_data)
        .expect("the hop count decodes")
        .expect("the hop count is resident");
    assert_eq!(hop_info.count, 1);
}

// `update_block` strips an encrypted block from its BCB, which then goes
// and frees its number; a pushed block reuses it. Removing the first block
// reads its current coverage, not the stale stamp naming that number, so
// the pushed block is left alone.
#[test]
fn remove_block_after_update_reads_the_current_coverage() {
    let (bundle, data) = make_bundle_with_hop_count();
    let hop = *bundle
        .blocks
        .iter()
        .find(|(_, b)| b.block_type == block::Type::HopCount)
        .expect("the bundle carries a Hop Count block")
        .0;
    let (encrypted, bytes) = encrypt(&bundle, &data, hop, &aes_key());
    let bcb = *encrypted
        .blocks
        .iter()
        .find(|(_, b)| b.block_type == block::Type::BlockSecurity)
        .expect("the bundle carries a BCB")
        .0;

    let mut editor = Editor::new(&encrypted, &bytes);
    editor
        .update_block(hop)
        .unwrap()
        .with_data(hop_count_body().into_vec().into())
        .rebuild();
    let pushed = editor
        .push_block(block::Type::Unrecognised(200))
        .unwrap()
        .with_data(b"ext-data".as_slice().into());
    assert_eq!(
        pushed.block_number(),
        bcb,
        "precondition: the pushed block reuses the BCB's number"
    );
    pushed.rebuild();
    editor.remove_block(hop).unwrap();
    let rebuilt = editor
        .rebuild()
        .map(|c| Chunk::flatten(c, &bytes))
        .expect("rebuild the edited bundle");
    let rebuilt = reparse(&rebuilt);
    assert!(!rebuilt.blocks.contains_key(&hop));
    assert_eq!(
        rebuilt.blocks[&bcb].block_type,
        block::Type::Unrecognised(200)
    );
}

// A second update of a block whose BCB the first update stripped and
// emptied reads the block's current coverage, not its template's stale
// stamp, though a pushed block now holds the BCB's number. The first update
// leaves an `Update` template, so `update_block`'s read and
// `update_block_inner`'s stamps each cover for the other, and the test fails
// only with both stale; `a_removed_bibs_target_reads_its_current_coverage`
// pins `update_block`'s read alone.
#[test]
fn update_block_after_update_reads_the_current_coverage() {
    let (bundle, data) = make_bundle_with_hop_count();
    let hop = *bundle
        .blocks
        .iter()
        .find(|(_, b)| b.block_type == block::Type::HopCount)
        .expect("the bundle carries a Hop Count block")
        .0;
    let (encrypted, bytes) = encrypt(&bundle, &data, hop, &aes_key());
    let bcb = *encrypted
        .blocks
        .iter()
        .find(|(_, b)| b.block_type == block::Type::BlockSecurity)
        .expect("the bundle carries a BCB")
        .0;

    let mut editor = Editor::new(&encrypted, &bytes);
    editor
        .update_block(hop)
        .unwrap()
        .with_data(hop_count_body().into_vec().into())
        .rebuild();
    let pushed = editor
        .push_block(block::Type::Unrecognised(200))
        .unwrap()
        .with_data(b"ext-data".as_slice().into());
    assert_eq!(
        pushed.block_number(),
        bcb,
        "precondition: the pushed block reuses the BCB's number"
    );
    pushed.rebuild();
    editor
        .update_block(hop)
        .unwrap()
        .with_data(hop_count_body().into_vec().into())
        .rebuild();
    let rebuilt = editor
        .rebuild()
        .map(|c| Chunk::flatten(c, &bytes))
        .expect("rebuild the edited bundle");
    let rebuilt = reparse(&rebuilt);
    assert_eq!(
        rebuilt.blocks[&hop].bcb, None,
        "the hop count is in the clear"
    );
    assert_eq!(
        rebuilt.blocks[&bcb].block_type,
        block::Type::Unrecognised(200)
    );
}

// Takes a builder from `update_block(n)` and drops it. The editor stages
// nothing and rebuilds the bundle it was given, byte for byte.
fn assert_a_dropped_update_builder_stages_nothing(bundle: &Bundle, data: &[u8], n: u64) {
    let mut editor = Editor::new(bundle, data);
    drop(editor.update_block(n).expect("take a builder"));
    assert_eq!(editor.generation(), 0);
    let (rebuilt, chunks) = editor.rebuild_bundle().expect("rebuild the bundle");
    assert_eq!(rebuilt, *bundle);
    assert_eq!(*Chunk::flatten(chunks, data), *data);
}

#[test]
fn dropping_an_update_builder_keeps_the_bib() {
    let (signed, signed_bytes, ext, _, _) = make_signed_extension();
    assert_a_dropped_update_builder_stages_nothing(&signed, &signed_bytes, ext);
}

#[test]
fn dropping_an_update_builder_keeps_the_bcb() {
    let (bundle, data, ext) = make_bundle_with_extension();
    let (encrypted, encrypted_bytes) = encrypt(&bundle, &data, ext, &aes_key());
    assert_a_dropped_update_builder_stages_nothing(&encrypted, &encrypted_bytes, ext);
}

// Updates block `n` and reads it back through the editor's `Reader`: the
// staged block is under no BIB or BCB.
fn assert_an_updated_block_reads_uncovered(bundle: &Bundle, data: &[u8], n: u64) {
    let mut editor = Editor::new(bundle, data);
    editor
        .update_block(n)
        .expect("take a builder")
        .with_data(b"new-data".as_slice().into())
        .rebuild();
    let block = editor.block_header(n).expect("the block is staged");
    assert_eq!(block.bib, block::BibCoverage::None);
    assert_eq!(block.bcb, None);
}

#[test]
fn an_updated_block_reads_without_its_bib() {
    let (signed, signed_bytes, ext, _, _) = make_signed_extension();
    assert_an_updated_block_reads_uncovered(&signed, &signed_bytes, ext);
}

#[test]
fn an_updated_block_reads_without_its_bcb() {
    let (bundle, data, ext) = make_bundle_with_extension();
    let (encrypted, encrypted_bytes) = encrypt(&bundle, &data, ext, &aes_key());
    assert_an_updated_block_reads_uncovered(&encrypted, &encrypted_bytes, ext);
}

// A BIB removed outright leaves its target's template untouched, so once a
// pushed block holds the BIB's number, each door that edits the target must
// read its current coverage; the stale stamp would strip the target from the
// pushed block's body.
#[test]
fn a_removed_bibs_target_reads_its_current_coverage() {
    let (signed, signed_bytes, hop, bib, _) = make_signed_hop_count(false, primary_excluded());
    let reused = || {
        let mut editor = Editor::new(&signed, &signed_bytes);
        let removed = editor
            .remove_blocks(&HashSet::from([bib]))
            .expect("remove the BIB");
        assert_eq!(removed, HashSet::from([bib]));
        let pushed = editor
            .push_block(block::Type::Unrecognised(203))
            .unwrap()
            .with_data(b"ext-data".as_slice().into());
        assert_eq!(
            pushed.block_number(),
            bib,
            "precondition: the pushed block reuses the BIB's number"
        );
        pushed.rebuild();
        editor
    };
    let finish = |editor: Editor| {
        let rebuilt = editor
            .rebuild()
            .map(|c| Chunk::flatten(c, &signed_bytes))
            .expect("rebuild the edited bundle");
        let rebuilt = reparse(&rebuilt);
        assert_eq!(
            rebuilt.blocks[&bib].block_type,
            block::Type::Unrecognised(203)
        );
        rebuilt
    };

    let updated = finish({
        let mut editor = reused();
        editor
            .update_block(hop)
            .unwrap()
            .with_data(hop_count_body().into_vec().into())
            .rebuild();
        editor
    });
    assert_eq!(updated.blocks[&hop].bib, block::BibCoverage::None);

    let replaced = finish({
        let mut editor = reused();
        editor
            .insert_block(block::Type::HopCount)
            .unwrap()
            .with_data(hop_count_body().into_vec().into())
            .rebuild();
        editor
    });
    assert_eq!(replaced.blocks[&hop].bib, block::BibCoverage::None);

    let removed = finish({
        let mut editor = reused();
        editor.remove_block(hop).unwrap();
        editor
    });
    assert!(!removed.blocks.contains_key(&hop), "the hop count is gone");

    let mut editor = reused();
    assert!(matches!(
        editor.remove_integrity(hop),
        Err(Error::NotSigned)
    ));
}

// The headers of `data` alone, as a streaming receiver holds them before the
// payload's data arrives, parsed: the payload block's extents over-claim.
fn headers_only(data: &[u8]) -> (Bundle, Bytes) {
    let parsed = headers_parsed(data);
    (parsed.bundle, parsed.data)
}

// The headers-only parse of `data`, a bundle whose payload streams, as the
// streaming parser hands it over at the payload.
fn headers_parsed(data: &[u8]) -> parse::Parsed {
    let mut parser = parse::BundleParser::new(256);
    for chunk in data.chunks(64) {
        match parser.push(Bytes::copy_from_slice(chunk)).unwrap() {
            parse::ParserProgress::NeedMore(_) => {}
            parse::ParserProgress::Partial { consumed, .. } => {
                return parser.finish(consumed).unwrap();
            }
            parse::ParserProgress::Ready(_) => panic!("a payload this large is streamed"),
        }
    }
    panic!("the parser never reached the payload");
}

// A generated HMAC key, its value immaterial.
fn hmac_key() -> key::Key {
    serde_json::from_value(serde_json::json!({
        "kid": "ipn:2.1",
        "kty": "oct",
        "alg": "HS256",
        "key_ops": ["sign", "verify"],
        "k": rand_k(32)
    }))
    .unwrap()
}

// A bundle whose 4 KiB payload, with `signed` a BIB over it, its source then
// encrypted, encrypting the BIB too (RFC 9172 §3.9): the bundle, its bytes,
// the payload's plaintext and the keys.
fn encrypted_payload(signed: bool) -> (Bundle, Box<[u8]>, Vec<u8>, key::KeySet) {
    let plaintext: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
    let (_, data) = builder::Builder::new("ipn:1.0".parse().unwrap(), "ipn:2.0".parse().unwrap())
        .with_payload(plaintext.as_slice().into())
        .build(creation_timestamp::CreationTimestamp::now())
        .unwrap();
    let (mut bundle, mut data) = (reparse(&data), data);
    let sign = hmac_key();
    if signed {
        let mut signer = signer::Signer::new(&bundle, &data);
        signer
            .sign_block(
                1,
                signer::Context::HMAC_SHA2(ScopeFlags::default()),
                "ipn:2.1".parse().unwrap(),
                &sign,
            )
            .unwrap();
        data = signer.rebuild().unwrap();
        bundle = reparse(&data);
    }
    let enc = aes_key();
    let (bundle, data) = encrypt(&bundle, &data, 1, &enc);
    (bundle, data, plaintext, key::KeySet::new(vec![sign, enc]))
}

// The payload's plaintext, decrypted as it streams from the headers alone,
// as its security acceptor's drain decrypts it.
fn streamed_plaintext(full: &[u8], keys: &key::KeySet) -> zeroize::Zeroizing<Box<[u8]>> {
    let (headers_bundle, headers) = headers_only(full);
    let parsed = parse::parse(Bytes::copy_from_slice(full)).unwrap();
    let bcb = parsed.bundle.blocks[&1].bcb.unwrap();
    let ops = &parsed.bcbs[&bcb];
    let data = &parsed.bundle.blocks[&1].data;
    let mut decryptor = ops.operations()[&1]
        .begin_decrypt(
            keys,
            &bpsec::bcb::OperationArgs {
                source: ops.source(),
                target: 1,
                security_block: bcb,
                blocks: &reader::PlainReader {
                    blocks: &headers_bundle.blocks,
                    source_data: &headers,
                },
            },
            data.end - data.start,
        )
        .unwrap();
    decryptor.update(parsed.bundle.blocks[&1].payload(&parsed.data).unwrap());
    decryptor.finish().unwrap()
}

// The streamed rebuild framed around `plaintext`, fed to its trailer in
// `run`-byte runs: the bundle as the store would hold it.
fn assemble(
    chunks: Vec<Chunk>,
    source: &[u8],
    plaintext: &[u8],
    mut trailer: builder::PayloadTrailer,
    run: usize,
) -> Vec<u8> {
    let mut out = Chunk::flatten(chunks, source).into_vec();
    assert_eq!(
        out.pop(),
        Some(0xFF),
        "the flattened headers end in the outer break"
    );
    for piece in plaintext.chunks(run) {
        trailer.update(piece).unwrap();
        out.extend_from_slice(piece);
    }
    out.extend(trailer.finish().unwrap());
    out
}

// The streamed rebuild of the payload's acceptor, holding only the headers:
// the payload's encryption removed for `plaintext_len` streamed bytes, with
// `plaintexts` for any coupled block and, where `accept_bib`, its BIB too.
fn streamed_rebuild(
    headers_bundle: &Bundle,
    headers: &[u8],
    plaintext_len: u64,
    plaintexts: Option<&HashMap<u64, zeroize::Zeroizing<Box<[u8]>>>>,
    keys: &key::KeySet,
    accept_bib: bool,
) -> StreamRebuild {
    let cache = plaintexts.map(|plaintext| Decrypted {
        plaintext: plaintext.clone(),
        ..Default::default()
    });
    let mut editor = Editor::new(headers_bundle, headers)
        .with_streamed_payload(plaintext_len)
        .with_key_source(keys);
    if let Some(cache) = &cache {
        editor = editor.with_decrypted(cache);
    }
    editor
        .remove_encryption(1)
        .expect("remove the payload's encryption");
    if accept_bib {
        editor.remove_integrity(1).unwrap();
    }
    editor.rebuild_streamed().unwrap()
}

// The payload's acceptor, holding only the headers, removes the payload's
// encryption for a streamed plaintext: however it is fed, the stored bundle
// has the payload in plaintext under its source's CRC and matches the index.
#[test]
fn a_streamed_payload_is_written_in_plaintext() {
    let (_, full, plaintext, keys) = encrypted_payload(false);
    let decrypted = streamed_plaintext(&full, &keys);
    assert_eq!(decrypted.as_ref(), plaintext.as_slice());
    let (headers_bundle, headers) = headers_only(&full);

    for run in [1, 7, 4096] {
        let StreamRebuild {
            bundle: index,
            chunks,
            trailer,
        } = streamed_rebuild(
            &headers_bundle,
            &headers,
            decrypted.len() as u64,
            None,
            &key::KeySet::new(Vec::new()),
            false,
        );
        let stored = assemble(chunks, &headers, &decrypted, trailer, run);
        let parsed = parse::parse(Bytes::from(stored)).unwrap();
        assert_eq!(
            parsed.bundle.blocks[&1].payload(&parsed.data),
            Some(plaintext.as_slice()),
            "run {run}"
        );
        assert_eq!(parsed.bundle.blocks[&1].bcb, None);
        assert_eq!(
            parsed.bundle.blocks[&1].crc_type,
            crc::CrcType::CRC32_CASTAGNOLI
        );
        assert!(
            parsed.bcbs.is_empty(),
            "the BCB is gone with its one target"
        );
        assert_eq!(
            parsed.bundle.blocks, index.blocks,
            "run {run}: the index is the stored form's"
        );
    }
}

// An encrypted BIB over the payload goes with the payload's BCB (RFC 9172
// §3.9): written in plaintext from the acceptor's cache, it verifies over the
// payload; accepting the BIB too removes it, and the payload keeps its CRC.
#[test]
fn a_streamed_payloads_encrypted_bib_goes_with_its_bcb() {
    let (full_bundle, full, plaintext, keys) = encrypted_payload(true);
    let decrypted = streamed_plaintext(&full, &keys);
    // The acceptor's cache, as the receiver's keyed pass leaves it: the
    // encrypted BIB over the payload, decrypted by necessity.
    let mut parsed = headers_parsed(&full);
    common::verify_as_receiver(&mut parsed, &keys, &HashSet::from([1])).unwrap();
    let parse::Parsed {
        data: headers,
        bundle: headers_bundle,
        decrypted: cache,
        ..
    } = parsed;
    let bib = *full_bundle
        .blocks
        .iter()
        .find(|(_, b)| b.block_type == block::Type::BlockIntegrity)
        .unwrap()
        .0;
    assert!(
        cache.plaintext.contains_key(&bib),
        "the encrypted BIB is in the cache"
    );

    let StreamRebuild {
        chunks, trailer, ..
    } = streamed_rebuild(
        &headers_bundle,
        &headers,
        decrypted.len() as u64,
        Some(&cache.plaintext),
        &key::KeySet::new(Vec::new()),
        false,
    );
    let stored = assemble(chunks, &headers, &decrypted, trailer, 512);
    let parsed = parse::parse(Bytes::from(stored)).unwrap();
    assert_eq!(
        parsed.bundle.blocks[&1].payload(&parsed.data),
        Some(plaintext.as_slice())
    );
    assert!(parsed.bcbs.is_empty(), "both BCBs are gone");
    assert_eq!(
        parsed.bundle.blocks[&bib].bcb, None,
        "the BIB is in plaintext"
    );
    common::verify_all_bibs(&parsed.data, &keys)
        .expect("the BIB verifies over the plaintext payload");

    let StreamRebuild {
        chunks, trailer, ..
    } = streamed_rebuild(
        &headers_bundle,
        &headers,
        decrypted.len() as u64,
        Some(&cache.plaintext),
        &key::KeySet::new(Vec::new()),
        true,
    );
    let stored = assemble(chunks, &headers, &decrypted, trailer, 512);
    let parsed = parse::parse(Bytes::from(stored)).unwrap();
    assert!(parsed.bibs.is_empty(), "the accepted BIB is removed");
    assert_eq!(parsed.bundle.blocks[&1].bib, block::BibCoverage::None);
    assert_eq!(
        parsed.bundle.blocks[&1].crc_type,
        crc::CrcType::CRC32_CASTAGNOLI
    );
    assert_eq!(
        parsed.bundle.blocks[&1].payload(&parsed.data),
        Some(plaintext.as_slice())
    );
}

// A streamed rebuild needs the payload declared as streamed, and its
// encryption removed for the stream: otherwise there is no payload to
// frame.
#[test]
fn a_streamed_rebuild_needs_its_payload_accepted() {
    let (_, full, _, _) = encrypted_payload(false);
    let (headers_bundle, headers) = headers_only(&full);
    assert!(matches!(
        Editor::new(&headers_bundle, &headers).rebuild_streamed(),
        Err(Error::NotStreamed)
    ));
    assert!(matches!(
        Editor::new(&headers_bundle, &headers)
            .with_streamed_payload(10)
            .rebuild_streamed(),
        Err(Error::Builder(builder::Error::NoBlockData))
    ));
}

// A payload whose data was staged cannot stream: the staged bytes would
// never reach the wire, so the rebuild refuses rather than drop them.
#[test]
fn a_streamed_rebuild_refuses_a_staged_payload() {
    let (bundle, data) = make_bundle();
    let mut editor = Editor::new(&bundle, &data).with_streamed_payload(6);
    editor
        .restore_block(1)
        .expect("stage the payload's data")
        .with_data(b"staged".as_slice().into())
        .rebuild();
    assert!(matches!(
        editor.rebuild_streamed(),
        Err(Error::StagedPayload)
    ));
}

// Fed short, the trailer refuses to end the wire form: the declared length
// framed the payload's header.
#[test]
fn a_streamed_payload_fed_short_is_refused() {
    let (_, full, _, keys) = encrypted_payload(false);
    let decrypted = streamed_plaintext(&full, &keys);
    let (headers_bundle, headers) = headers_only(&full);
    let StreamRebuild { mut trailer, .. } = streamed_rebuild(
        &headers_bundle,
        &headers,
        decrypted.len() as u64,
        None,
        &key::KeySet::new(Vec::new()),
        false,
    );
    trailer.update(&decrypted[..decrypted.len() - 1]).unwrap();
    let len = decrypted.len() as u64;
    let underrun = trailer
        .finish()
        .expect_err("the trailer refuses a short payload");
    assert_eq!((underrun.declared, underrun.received), (len, len - 1));
}

// The resident path keeps the payload's CRC too: removing the payload's
// encryption and then its BIB in one editor leaves the CRC its source gave
// it, computed over the plaintext.
#[test]
fn removing_encryption_then_integrity_keeps_the_crc() {
    let (bundle, data, plaintext, keys) = encrypted_payload(true);
    let mut editor = Editor::new(&bundle, &data).with_key_source(&keys);
    editor.remove_encryption(1).unwrap();
    editor.remove_integrity(1).unwrap();
    let rebuilt = editor.rebuild().map(|c| Chunk::flatten(c, &data)).unwrap();
    let parsed = parse::parse(Bytes::from(rebuilt.into_vec())).unwrap();
    assert_eq!(
        parsed.bundle.blocks[&1].crc_type,
        crc::CrcType::CRC32_CASTAGNOLI
    );
    assert_eq!(
        parsed.bundle.blocks[&1].payload(&parsed.data),
        Some(plaintext.as_slice())
    );
}

// A payload received in plaintext streams as it stands: its acceptor, holding
// only the headers, removes the BIB over it and the payload keeps its CRC,
// framed for its received length.
#[test]
fn a_plaintext_payloads_accepted_bib_streams() {
    let plaintext: Vec<u8> = (0..4096u32).map(|i| (i % 241) as u8).collect();
    let (_, data) = builder::Builder::new("ipn:1.0".parse().unwrap(), "ipn:2.0".parse().unwrap())
        .with_payload(plaintext.as_slice().into())
        .build(creation_timestamp::CreationTimestamp::now())
        .unwrap();
    let bundle = reparse(&data);
    let sign = hmac_key();
    let mut signer = signer::Signer::new(&bundle, &data);
    signer
        .sign_block(
            1,
            signer::Context::HMAC_SHA2(ScopeFlags::default()),
            "ipn:2.1".parse().unwrap(),
            &sign,
        )
        .unwrap();
    let signed = signer.rebuild().unwrap();
    let (headers_bundle, headers) = headers_only(&signed);
    assert_eq!(
        headers_bundle.blocks[&1].crc_type,
        crc::CrcType::CRC32_CASTAGNOLI,
        "signing leaves the payload's CRC"
    );

    let mut editor =
        Editor::new(&headers_bundle, &headers).with_streamed_payload(plaintext.len() as u64);
    editor.remove_integrity(1).unwrap();
    let StreamRebuild {
        bundle: index,
        chunks,
        trailer,
    } = editor.rebuild_streamed().unwrap();
    let stored = assemble(chunks, &headers, &plaintext, trailer, 100);
    let parsed = parse::parse(Bytes::from(stored)).unwrap();
    assert!(parsed.bibs.is_empty(), "the accepted BIB is removed");
    assert_eq!(
        parsed.bundle.blocks[&1].crc_type,
        crc::CrcType::CRC32_CASTAGNOLI
    );
    assert_eq!(
        parsed.bundle.blocks[&1].payload(&parsed.data),
        Some(plaintext.as_slice())
    );
    assert_eq!(parsed.bundle.blocks, index.blocks);
}

// Reading an editor's staged edits.

// The plaintext a reader yields for `block_number`, or `None` for a block it
// does not hold. Any other state fails the test, naming the state.
fn body<'a>(reader: &'a dyn reader::Reader<'a>, block_number: u64) -> Option<Vec<u8>> {
    let (_, availability) = reader.block(block_number)?;
    match availability {
        reader::Availability::Available(payload) => Some(payload.as_ref().to_vec()),
        other => panic!("block {block_number} reads as {other:?}"),
    }
}

// The BCB operation sets `editor`'s BCB blocks carry as staged, keyed by
// block number, decoded from the bodies the editor reads for them: what a
// decrypting reader over the editor is built with.
fn staged_bcbs(current: &Bundle, editor: &Editor<'_>) -> HashMap<u64, bpsec::bcb::OperationSet> {
    current
        .blocks
        .iter()
        .filter(|(_, b)| b.block_type == block::Type::BlockSecurity)
        .map(|(&n, _)| {
            let (_, availability) = reader::Reader::block(editor, n).expect("the BCB is held");
            let reader::Availability::Available(body) = availability else {
                panic!("the BCB's body is resident");
            };
            let opset = parse_exact::<bpsec::bcb::OperationSet>(body.as_ref())
                .expect("the BCB body decodes");
            (n, opset)
        })
        .collect()
}

// The current bundle copies the edits staged when it was taken — an insert
// and an update over kept wire blocks — and none made after it; the editor
// and a decrypting reader over it read the staged bodies.
#[test]
fn the_current_bundle_copies_the_edits_staged_when_taken() {
    let (bundle, data, ext) = make_bundle_with_extension();
    let mut owner = Editor::new(&bundle, &data);
    owner
        .push_block(block::Type::Unrecognised(201))
        .expect("push a block")
        .with_data(b"inserted".as_slice().into())
        .rebuild();
    let inserted = *owner
        .current_bundle()
        .blocks
        .iter()
        .find(|(_, b)| b.block_type == block::Type::Unrecognised(201))
        .expect("the insert is in the current bundle")
        .0;
    owner
        .update_block(ext)
        .expect("update the extension block")
        .with_data(b"updated".as_slice().into())
        .rebuild();
    let current = owner.current_bundle();

    let keys = key::KeySet::EMPTY;
    let bcbs = staged_bcbs(&current, &owner);
    let decrypting = bpsec::DecryptingReader::over_editor(&current.blocks, &owner, &bcbs, &keys);
    for reader in [
        &owner as &dyn reader::Reader,
        &decrypting as &dyn reader::Reader,
    ] {
        assert_eq!(body(reader, inserted), Some(b"inserted".to_vec()));
        assert_eq!(body(reader, ext), Some(b"updated".to_vec()));
        assert_eq!(body(reader, 1), Some(b"Hello".to_vec()), "the kept payload");
    }
    drop(decrypting);

    // A later edit leaves the copy alone: the editor has moved on past it.
    owner.remove_block(inserted).expect("remove the insert");
    owner.remove_block(ext).expect("remove the extension block");
    assert!(current.blocks.contains_key(&ext));
    assert!(!owner.current_bundle().blocks.contains_key(&ext));
    assert_eq!(body(&owner, ext), None, "a removed block reads as absent");
}

// A kept BCB-covered block decrypts through a reader over the editor with
// the key, and reads as no-key without it.
#[test]
fn a_reader_over_an_editor_decrypts_a_kept_covered_block() {
    let (bundle, data, ext) = make_bundle_with_extension();
    let enc_key = aes_key();
    let (encrypted, encrypted_bytes) = encrypt(&bundle, &data, ext, &enc_key);
    let editor = Editor::new(&encrypted, &encrypted_bytes);
    let current = editor.current_bundle();
    let bcbs = staged_bcbs(&current, &editor);

    let keys = key::KeySet::new(vec![enc_key]);
    assert_eq!(
        body(
            &bpsec::DecryptingReader::over_editor(&current.blocks, &editor, &bcbs, &keys),
            ext
        ),
        Some(b"ext-data".to_vec())
    );
    let no_keys = key::KeySet::EMPTY;
    let keyless = bpsec::DecryptingReader::over_editor(&current.blocks, &editor, &bcbs, &no_keys);
    assert!(matches!(
        reader::Reader::block(&keyless, ext),
        Some((_, reader::Availability::NoKey))
    ));
}

// A block whose encryption an earlier edit removed is staged in plaintext,
// released from its BCB: a reader over the editor serves the staged
// plaintext with no key.
#[test]
fn a_reader_over_an_editor_serves_a_decrypted_blocks_plaintext() {
    let (bundle, data, ext) = make_bundle_with_extension();
    let enc_key = aes_key();
    let (encrypted, encrypted_bytes) = encrypt(&bundle, &data, ext, &enc_key);
    let bcb = encrypted.blocks[&ext]
        .bcb
        .expect("the extension block is encrypted");
    let keys = key::KeySet::new(vec![enc_key]);

    let mut editor = Editor::new(&encrypted, &encrypted_bytes).with_key_source(&keys);
    editor
        .remove_encryption(ext)
        .expect("remove the extension block's encryption");
    let current = editor.current_bundle();
    assert_eq!(
        current.blocks[&ext].bcb, None,
        "the current headers release the block from its BCB"
    );
    assert!(
        !current.blocks.contains_key(&bcb),
        "the BCB, with no target left, is gone"
    );
    let bcbs = staged_bcbs(&current, &editor);

    assert_eq!(
        body(
            &bpsec::DecryptingReader::over_editor(
                &current.blocks,
                &editor,
                &bcbs,
                &key::KeySet::EMPTY
            ),
            ext
        ),
        Some(b"ext-data".to_vec()),
        "the staged plaintext needs no key"
    );
}
