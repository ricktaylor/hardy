use crate::{flags, io, keys};
use bytes::Bytes;
use clap::{Parser, ValueEnum};
use hardy_bpv7::{
    Bundle, CaptureFieldErr,
    block::{Block, Type},
    bpsec::{
        self, Role, Roles, SecurityService, SecurityServices, bib,
        checks::{self, Checked},
        edit::BPSecEditor,
        key::KeySet,
    },
    bundle_age::BundleAge,
    editor::{self, Chunk, Editor},
    eid::Eid,
    hop_info::HopInfo,
    parse,
};
use hardy_cbor::{decode::FromCbor, encode::emit};
use std::collections::{HashMap, HashSet};
/// Parses a bundle and runs the keyed BPSec checks in one pass, so each tool
/// gets back a `parse::Parsed` ready to feed to an `Editor`, `Signer` or
/// `Encryptor` without a second `parse::parse` call.
///
/// Stages run:
/// * structural parse (`parse::parse`);
/// * §A — the parser's classification, whose deletion verdict, `Error::Unsupported(n)`
///   (unknown block) or the error of a security block's unsupported
///   operation where a block flagged `delete_bundle_on_failure` can't be
///   processed, is the error;
/// * the receiver's keyed pass (`receive_with_keys`) with the supplied
///   keys: every plaintext BIB, and an encrypted BIB only where a per-hop
///   block needs it. A missing key is a soft skip; a failed decryption or
///   integrity check is rejected (tools are not Verifiers and do not apply
///   the §5.1.1 failure-drop).
///
/// An `Editor` over the result resolves a block whose coverage reads
/// `Maybe` with the same keys (`with_key_source`); the checking commands
/// read the bundle as its destination would through [`accepted_copy`].
pub(crate) fn parse_with_keys(
    data: Bytes,
    keys: &KeySet,
) -> Result<parse::Parsed, hardy_bpv7::Error> {
    let mut parsed = parse::parse(data)?;

    // The parser's classification (§A) makes a block demanding the bundle's
    // deletion the error; its report-flag facts are ignored, as tools emit no
    // status reports.
    if let Some(error) = parsed.classification.delete_bundle.take() {
        return Err(error);
    }

    let facts = receive_with_keys(&mut parsed, keys)?;
    refuse_conflicting(&facts)?;
    if failed(&facts, SecurityService::Confidentiality) {
        return Err(bpsec::Error::DecryptionFailed.into());
    }
    if failed(&facts, SecurityService::Integrity) {
        return Err(bpsec::Error::IntegrityCheckFailed.into());
    }
    assert_nothing_deferred(&facts, &parsed.bundle);

    Ok(parsed)
}

/// Runs the keyed pass a receiving node makes over a bundle, as the tool
/// reads one (`Parsed::check`): the per-hop blocks (every Previous Node,
/// Bundle Age and Hop Count block, RFC 9171 §5.4) are accepted for both
/// services, and every other readable BIB operation is verified.
pub(crate) fn receive_with_keys(
    parsed: &mut parse::Parsed,
    keys: &KeySet,
) -> Result<checks::Facts, hardy_bpv7::Error> {
    let per_hop: HashMap<u64, Roles> = parsed
        .bundle
        .blocks
        .iter()
        .filter(|(_, b)| {
            matches!(
                b.block_type,
                Type::PreviousNode | Type::BundleAge | Type::HopCount
            )
        })
        .map(|(&n, _)| (n, Roles::each(Role::Acceptor, SecurityServices::BOTH)))
        .collect();
    parsed.check(
        keys,
        &per_hop,
        Roles::each(Role::Verifier, SecurityServices::INTEGRITY),
    )
}

/// The tool is strict: an integrity operation on a per-hop block inside an
/// encrypted BIB, proven or possible, is refused.
pub(crate) fn refuse_conflicting(facts: &checks::Facts) -> Result<(), hardy_bpv7::Error> {
    match facts
        .targets(Checked::Conflicting)
        .chain(facts.targets(Checked::PossiblyConflicting))
        .next()
    {
        Some(target) => Err(bpsec::Error::EncryptedBibCoversPerHopBlock(target).into()),
        None => Ok(()),
    }
}

/// Whether any operation of `service` failed its check.
pub(crate) fn failed(facts: &checks::Facts, service: SecurityService) -> bool {
    facts.targets_of(service, Checked::Failed).next().is_some()
}

/// Hard assert: this is shipped code, and a silently dropped deferral is an
/// unverified integrity statement. The tool parses complete buffers, so a
/// check defers nothing but the operations on an encrypted payload, which
/// [`accepted_copy`] decrypts for the checking commands to verify.
pub(crate) fn assert_nothing_deferred(facts: &checks::Facts, bundle: &Bundle) {
    let encrypted_payload = bundle.blocks.get(&1).is_some_and(|b| b.bcb.is_some());
    assert!(
        encrypted_payload || !facts.any(Checked::Deferred),
        "a complete buffer defers nothing"
    );
}

/// Returns the bundle as its destination reads it: a copy with the encryption
/// of every block the keys can decrypt removed, as
/// `BPSecEditor::remove_encryption` removes it (with the encrypted BIB
/// coupled to the block), re-parsed so every BIB it decrypted is plaintext.
///
/// The encrypted BIBs go first, each with the targets coupled to it, since
/// the parse reads a Previous Node or Bundle Age block, which no valid
/// bundle has under an encrypted BIB, as covered by none. A block whose
/// encryption needs a key the set lacks stays encrypted; any other failure
/// is an error. The copy keeps the original's block numbers,
/// so its coverage and BIB OperationSets describe the original's blocks.
pub(crate) fn accepted_copy(
    parsed: &parse::Parsed,
    keys: &KeySet,
) -> anyhow::Result<parse::Parsed> {
    // The encrypted BIBs first, each taking the targets coupled to it.
    let (bibs, targets): (Vec<u64>, Vec<u64>) = parsed
        .bundle
        .blocks
        .iter()
        .filter(|(_, block)| block.bcb.is_some())
        .map(|(&n, _)| n)
        .partition(|n| parsed.bundle.blocks[n].block_type == Type::BlockIntegrity);
    let mut editor = Editor::new(&parsed.bundle, &parsed.data).with_key_source(keys);
    for block_number in bibs.into_iter().chain(targets) {
        editor = match editor.remove_encryption(block_number) {
            Ok(editor) => editor,
            // Taken with an earlier block's coupled BIB, or kept for lack of
            // a key.
            Err((
                editor,
                editor::Error::NotEncrypted | editor::Error::Bpsec(bpsec::Error::NoKey),
            )) => editor,
            Err((_, e)) => return Err(e.into()),
        };
    }
    let chunks = editor.rebuild()?;
    Ok(parse::parse(Chunk::flatten_bytes(
        chunks,
        parsed.data.clone(),
    ))?)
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
/// OperationSets of an [`accepted_copy`], in which every BIB the keys
/// decrypt is plaintext. Returns `Ok(true)`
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
        // Every BIB the keys decrypt is plaintext in an accepted copy, so a
        // coverage still unresolved is a BIB the keys cannot decrypt.
        hardy_bpv7::block::BibCoverage::Maybe => {
            return Err(hardy_bpv7::Error::InvalidBPSec(
                hardy_bpv7::bpsec::Error::NoKey,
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
/// A `HopCount` under a BCB without its key refuses the bundle, and the
/// keyed check enforces a `BundleAge` block the bundle must carry (RFC 9171
/// §4.4.2): one left encrypted, for want of a key or under a BCB in an
/// unsupported security context, fails it with `MissingBundleAge`. A
/// `PreviousNode`, or any other `BundleAge`, without its key is soft. A
/// target that fails to decrypt is removed (RFC 9172 §5.1.1), except that
/// the payload, or a `BundleAge` block the bundle must carry, refuses the
/// bundle with `DecryptionFailed`.
pub(crate) fn full_rewrite(data: Bytes, keys: &KeySet) -> anyhow::Result<Option<Vec<Chunk>>> {
    let mut parsed = parse::parse(data)?;

    // The parser's classification (§A) decides the deletions.
    if let Some(error) = parsed.classification.delete_bundle.take() {
        return Err(error.into());
    }
    let mut to_remove: HashSet<u64> = HashSet::new();
    to_remove.extend(parsed.classification.unrecognised_deletable.iter().copied());
    to_remove.extend(parsed.classification.bib_deletable.iter().copied());

    // The tool rejects a failed integrity check and a Hop Count it has no key
    // for; the removal cascade decrypts and checks the encrypted BIBs it
    // passes through.
    let mut to_update: HashMap<u64, Vec<u8>> = HashMap::new();
    let facts = receive_with_keys(&mut parsed, keys)?;
    let parse::Parsed { data, bundle, .. } = parsed;
    refuse_conflicting(&facts)?;
    // RFC 9172 §5.1.1: a corrupt target is removed. The editor cascade
    // strips it from its covering BCB and drops the BCB once it empties;
    // naming the BCB here would leave a surviving co-target's ciphertext
    // without its BCB. A Bundle Age block that RFC 9171 §4.4.2 requires cannot
    // go, so its bundle is refused, as the BPA refuses it.
    if bundle.primary.requires_bundle_age()
        && facts
            .targets_of(SecurityService::Confidentiality, Checked::Failed)
            .any(|target| {
                bundle
                    .blocks
                    .get(&target)
                    .is_some_and(|block| block.block_type == Type::BundleAge)
            })
    {
        return Err(hardy_bpv7::bpsec::Error::DecryptionFailed.into());
    }
    to_remove.extend(facts.targets_of(SecurityService::Confidentiality, Checked::Failed));
    if failed(&facts, SecurityService::Integrity) {
        return Err(hardy_bpv7::bpsec::Error::IntegrityCheckFailed.into());
    }
    if facts.outcomes.iter().any(|o| {
        o.checked == Checked::NoKey
            && o.service == SecurityService::Confidentiality
            && bundle
                .blocks
                .get(&o.target)
                .is_some_and(|b| b.block_type == Type::HopCount)
    }) {
        return Err(hardy_bpv7::bpsec::Error::NoKey.into());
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
    Ok(hardy_bpv7::rewrite::apply_rewrites(
        Editor::new(&bundle, &data).with_key_source(keys),
        to_update,
        to_remove,
    )?
    .map(|(_, chunks)| chunks))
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

        let error = full_rewrite(
            Bytes::from(encrypted),
            &KeySet::new(vec![aes_kw_key(wrong_key_bytes)]),
        )
        .expect_err("the bundle is refused");
        assert!(matches!(
            error.downcast_ref::<bpsec::Error>(),
            Some(bpsec::Error::DecryptionFailed)
        ));
    }
}
