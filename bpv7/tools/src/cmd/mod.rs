use crate::{flags, io, keys};
use bytes::Bytes;
use clap::{Parser, ValueEnum};
use hardy_bpv7::{
    Bundle, CaptureFieldErr,
    block::{Block, Type},
    bpsec::{bib, key::KeySet},
    bundle_age::BundleAge,
    checks,
    editor::Chunk,
    eid::Eid,
    hop_info::HopInfo,
    parse,
};
use hardy_cbor::{decode::FromCbor, encode::emit};
use std::collections::{HashMap, HashSet};
/// Structural parse + keyed BPSec validation in one pass: each tool runs
/// the stages it needs and gets back a `parse::Parsed` (already
/// coverage-stamped) ready to feed to Editor / Signer / Encryptor — no
/// second `parse::parse` call.
///
/// Stages run:
/// * structural parse (`parse::parse`);
/// * §A — `classify_unsupported`, which surfaces `Error::Unsupported(n)`
///   (unknown block) or the security block's `unsupported_error`
///   (unsupported security operation) if a block flagged
///   `delete_bundle_on_failure` can't be processed;
/// * §B — `decrypt_and_validate_covered_bibs` with the supplied keys
///   (`NoKey` is a soft skip; `DecryptionFailed` is rejected here — tools
///   are not Verifiers and do not apply §5.1.1 failure-drop);
/// * §C7 — `verify_all_bibs` with the supplied keys (`NoKey` is soft).
///
/// Returns a [`parse::Parsed`] with the bundle's block-coverage stamps
/// already updated by §B.
pub(crate) fn parse_with_keys(
    data: Bytes,
    keys: &KeySet,
) -> Result<parse::Parsed, hardy_bpv7::Error> {
    let mut parsed = parse::parse(data)?;

    // §A — classification. `?` propagates Unsupported on
    // delete_bundle_on_failure blocks; report-flag side effects are
    // ignored at this layer (tools don't emit status reports).
    checks::classify_unsupported(&parsed.bundle.blocks, &parsed.bcbs, &parsed.bibs, &[])?;

    // §B — decrypt + validate BCB-covered BIBs. NoKey is a soft skip;
    // DecryptionFailed surfaces in `failed_bibs` and is rejected here.
    let mut decrypted_data = HashMap::new();
    let no_updates = HashMap::new();
    let failed_bibs = checks::decrypt_and_validate_covered_bibs(
        &parsed.data,
        keys,
        &mut parsed.bundle.blocks,
        &parsed.bcbs,
        &mut parsed.bibs,
        &mut decrypted_data,
        &no_updates,
    )?;
    if !failed_bibs.is_empty() {
        return Err(hardy_bpv7::bpsec::Error::DecryptionFailed.into());
    }

    // §C7 — verify every BIB with the supplied keys. `verify_all_bibs` borrows
    // the op-map, leaving `parsed.bibs` intact for the later per-block
    // `verify_block`.
    let deferred = checks::verify_all_bibs(
        &parsed.data,
        keys,
        &parsed.bundle.blocks,
        &parsed.bibs,
        &decrypted_data,
        &no_updates,
    )?;
    // Hard assert: this is shipped code, and a silently dropped defer-set is
    // an unverified integrity statement (the tool parses complete buffers via
    // `parse::parse`, so the branch is a one-shot `is_empty` check).
    assert!(deferred.is_empty(), "a complete buffer defers nothing");

    Ok(parsed)
}

/// CBOR-decode `T` from `data`, requiring it to consume the whole slice
/// (rejects trailing garbage). Shared by the per-command extension-block
/// helpers in `validate` / `inspect` / `full_rewrite`.
pub(crate) fn parse_exact<T>(data: &[u8], field: &'static str) -> Result<T, hardy_bpv7::Error>
where
    T: FromCbor,
    T::Error: From<hardy_cbor::decode::Error>,
    hardy_bpv7::Error: From<T::Error>,
{
    hardy_cbor::decode::parse_exact::<T>(data).map_field_err(field)
}

/// Decode a known plaintext extension block's body into `T`, tagging a parse
/// failure with `field`. Returns `None` for a BCB-encrypted block or one whose
/// payload isn't resident — the shared `bcb`-skip + `payload()` + field-tagged
/// `parse_exact` behind the `inspect` / `validate` / `full_rewrite` extraction
/// loops.
pub(crate) fn extract_known<T>(
    block: &Block,
    data: &[u8],
    field: &'static str,
) -> Result<Option<T>, hardy_bpv7::Error>
where
    T: FromCbor,
    T::Error: From<hardy_cbor::decode::Error>,
    hardy_bpv7::Error: From<T::Error>,
{
    if block.bcb.is_some() {
        return Ok(None);
    }
    block
        .payload(data)
        .map(|body| parse_exact::<T>(body, field))
        .transpose()
}

/// Verify the BIB signature over `block_number` using the BIB
/// OperationSets returned from [`parse_with_keys`] (which already
/// folded in any BCB-decrypted BIB bodies during §B). Returns `Ok(true)`
/// when the block is BIB-covered and the signature verified, `Ok(false)`
/// when the block has no BIB, and `Err(_)` for any verification error
/// (including `NoKey` — pass it through so the inspector can render the
/// per-block status).
pub(crate) fn verify_block(
    block_number: u64,
    blocks: &HashMap<u64, Block>,
    data: &[u8],
    bib_ops: &HashMap<u64, bib::OperationSet>,
    keys: &KeySet,
) -> Result<bool, hardy_bpv7::Error> {
    let target = blocks
        .get(&block_number)
        .ok_or(hardy_bpv7::Error::MissingBlock(block_number))?;

    let bib_block_number = match target.bib {
        hardy_bpv7::block::BibCoverage::Some(n) => n,
        hardy_bpv7::block::BibCoverage::None => return Ok(false),
        hardy_bpv7::block::BibCoverage::Maybe => {
            return Err(hardy_bpv7::Error::InvalidBPSec(
                hardy_bpv7::bpsec::Error::MaybeHasBib(block_number),
            ));
        }
    };

    let opset = bib_ops
        .get(&bib_block_number)
        .ok_or(hardy_bpv7::Error::Altered)?;
    let op = opset
        .operations()
        .get(&block_number)
        .ok_or(hardy_bpv7::Error::Altered)?;
    let block_set = hardy_bpv7::reader::PlainReader {
        blocks,
        source_data: data,
    };
    op.verify(
        keys,
        bib::OperationArgs {
            source: opset.source(),
            target: block_number,
            security_block: bib_block_number,
            blocks: &block_set,
        },
    )
    .map(|_| true)
    .map_err(hardy_bpv7::Error::InvalidBPSec)
}

/// Full-mode parse + rewrite, returning the post-rewrite chunk plan
/// (or `None` if the bundle was already canonical and no blocks needed
/// removing). Composes the per-section helpers the same way the BPA
/// pipeline does.
///
/// NoKey policy mirrors Full mode: fatal for `HopCount` and for a
/// `BundleAge` block the bundle must carry (RFC 9171 §4.4.2) under BCB;
/// soft for `PreviousNode` and any other `BundleAge`. A target that fails
/// to decrypt is removed (RFC 9172 §5.1.1), except that the payload, or a
/// `BundleAge` block the bundle must carry, refuses the bundle with
/// `DecryptionFailed`.
#[allow(clippy::result_large_err)]
pub(crate) fn full_rewrite(
    data: Bytes,
    keys: &KeySet,
) -> Result<Option<Vec<Chunk>>, hardy_bpv7::Error> {
    let parse::Parsed {
        data,
        mut bundle,
        bcbs: bcb_ops,
        bibs: mut bib_ops,
        ..
    } = parse::parse(data)?;

    // §A — classify; collect deletables.
    let classification = checks::classify_unsupported(&bundle.blocks, &bcb_ops, &bib_ops, &[])?;
    let mut to_remove: HashSet<u64> = HashSet::new();
    to_remove.extend(classification.unrecognised_deletable);
    for n in &classification.bib_deletable {
        to_remove.insert(*n);
        bib_ops.remove(n);
    }

    // §B + §C8 + §C7 — composed keyed verification (strict NoKey for
    // HopCount + a required BundleAge; a §C8 decrypt failure is rejected).
    let mut decrypted = HashMap::new();
    let mut to_update: HashMap<u64, Vec<u8>> = HashMap::new();
    let facts = checks::verify(
        &data,
        keys,
        &mut bundle.blocks,
        &bcb_ops,
        &mut bib_ops,
        &mut decrypted,
        &to_update,
    )?;
    let is_required_bundle_age =
        |block_type: Type| block_type == Type::BundleAge && bundle.primary.requires_bundle_age();
    // RFC 9172 §5.1.1: corrupt payload → discard bundle; corrupt
    // non-payload → remove the target only. The editor cascade strips it
    // from its covering BCB and drops the BCB once it empties; naming the
    // BCB here would strand a surviving co-target's ciphertext. A Bundle Age
    // block that RFC 9171 §4.4.2 requires cannot go either, so its bundle is
    // refused, as the BPA refuses it.
    for &target in &facts.failed {
        if target == 1
            || bundle
                .blocks
                .get(&target)
                .is_some_and(|block| is_required_bundle_age(block.block_type))
        {
            return Err(hardy_bpv7::bpsec::Error::DecryptionFailed.into());
        }
        to_remove.insert(target);
    }
    for &(_, block_type) in &facts.nokey_ext {
        if block_type == Type::HopCount || is_required_bundle_age(block_type) {
            return Err(hardy_bpv7::bpsec::Error::NoKey.into());
        }
    }

    // §D — canonicalize known plaintext extension blocks. A non-shortest
    // PreviousNode/HopCount body is re-emitted in canonical form; an
    // encrypted body can't be re-emitted without re-encryption, so skip
    // it (`b.bcb.is_some()`). BundleAge is always canonical — decoded
    // here only to reject a malformed body.
    for (&n, b) in &bundle.blocks {
        match b.block_type {
            Type::PreviousNode => {
                if let Some((v, shortest)) =
                    extract_known::<(Eid, bool)>(b, &data, "Previous Node Block")?
                    && !shortest
                {
                    to_update.insert(n, emit(&v).0);
                }
            }
            Type::BundleAge => {
                extract_known::<BundleAge>(b, &data, "Bundle Age Block")?;
            }
            Type::HopCount => {
                if let Some((v, shortest)) =
                    extract_known::<(HopInfo, bool)>(b, &data, "Hop Count Block")?
                    && !shortest
                {
                    to_update.insert(n, emit(&v).0);
                }
            }
            _ => {}
        }
    }

    if to_update.is_empty() && to_remove.is_empty() {
        return Ok(None);
    }

    // §E — apply rewrites; discard the post-rewrite Bundle (tool only
    // needs the chunks for the wire-form output).
    hardy_bpv7::rewrite::apply_rewrites(&data, &bundle, keys, to_update, to_remove)
        .map(|opt| opt.map(|(_b, chunks)| chunks))
}

pub mod add_block;
pub mod compare;
pub mod create;
pub mod encrypt;
pub mod extract;
pub mod inspect;
pub mod remove_block;
pub mod remove_encryption;
pub mod remove_integrity;
pub mod rewrite;
pub mod sign;
pub mod update_block;
pub mod update_primary;
pub mod validate;
pub mod verify;

#[cfg(test)]
mod tests {
    use hardy_bpv7::{
        bpsec::{
            self,
            encryptor::{Context, Encryptor},
            key::{self, EncAlgorithm, Key, KeyAlgorithm, Operation},
            rfc9173::ScopeFlags,
        },
        builder::Builder,
        creation_timestamp::CreationTimestamp,
    };
    use rand::{TryRng as _, rngs::SysRng};

    use super::*;

    fn rand_key_bytes() -> Vec<u8> {
        let mut bytes = vec![0u8; 16];
        SysRng.try_fill_bytes(&mut bytes).unwrap();
        bytes
    }

    fn aes_kw_key(bytes: Vec<u8>) -> Key {
        Key {
            key_type: key::Type::octet_sequence(bytes),
            key_algorithm: Some(KeyAlgorithm::A128KW),
            enc_algorithm: Some(EncAlgorithm::A128GCM),
            operations: Some(HashSet::from([
                Operation::Encrypt,
                Operation::Decrypt,
                Operation::WrapKey,
                Operation::UnwrapKey,
            ])),
            id: Some("ipn:2.1".into()),
            key_use: None,
        }
    }

    // RFC 9172 §5.1.1 removes a non-payload target that fails to decrypt, but
    // RFC 9171 §4.4.2 requires the Bundle Age block of a bundle without a
    // creation time, so the bundle is refused, as the BPA refuses it.
    #[test]
    fn rewrite_refuses_a_required_bundle_age_that_fails_to_decrypt() {
        // Immaterial key values: generated per the no-literal-keys rule.
        let key_bytes = rand_key_bytes();
        let wrong_key_bytes = rand_key_bytes();
        assert_ne!(key_bytes, wrong_key_bytes);
        let (_, data) = Builder::new("ipn:2.1".parse().unwrap(), "ipn:3.1".parse().unwrap())
            .with_payload(b"payload".as_slice().into())
            .build(CreationTimestamp::new_sequential())
            .unwrap();
        let parsed = parse::parse(Bytes::from(data)).unwrap();
        let age_block = *parsed
            .bundle
            .blocks
            .iter()
            .find(|(_, block)| block.block_type == Type::BundleAge)
            .expect("the builder adds a Bundle Age block")
            .0;
        let encrypted = Encryptor::new(&parsed.bundle, &parsed.data)
            .encrypt_block(
                age_block,
                Context::AES_GCM(ScopeFlags::default()),
                "ipn:2.1".parse().unwrap(),
                &aes_kw_key(key_bytes),
            )
            .map_err(|(_, e)| e)
            .unwrap()
            .rebuild()
            .unwrap();

        assert!(matches!(
            full_rewrite(
                Bytes::from(encrypted),
                &KeySet::new(vec![aes_kw_key(wrong_key_bytes)])
            ),
            Err(hardy_bpv7::Error::InvalidBPSec(
                bpsec::Error::DecryptionFailed
            ))
        ));
    }
}
