//! Policy-free BPSec validation primitives over a parsed bundle; the §A–§E
//! labels follow `bpv7/docs/parser_design.md`.

use alloc::{boxed::Box, vec::Vec};

use hardy_cbor::decode::FromCbor;
use smallvec::SmallVec;

use crate::{
    Error, HashMap, block, bpsec,
    error::CaptureFieldErr,
    reader::{Availability, PlainReader, Reader},
};
/// A reader over each block's current best payload: decrypted, rewritten or
/// original.
struct OverlayReader<'a> {
    blocks: &'a HashMap<u64, block::Block>,
    source_data: &'a [u8],
    decrypted_data: &'a HashMap<u64, zeroize::Zeroizing<Box<[u8]>>>,
    to_update: &'a HashMap<u64, Vec<u8>>,
}

impl<'a> Reader<'a> for OverlayReader<'a> {
    fn block(&'a self, block_number: u64) -> Option<(&'a block::Block, Availability<'a>)> {
        let block = self.blocks.get(&block_number)?;
        let payload = if let Some(b) = self.decrypted_data.get(&block_number) {
            Some(b.as_ref())
        } else if let Some(b) = self.to_update.get(&block_number) {
            Some(b.as_slice())
        } else {
            block.payload(self.source_data)
        };
        Some((
            block,
            payload
                .map(block::Payload::Borrowed)
                .map_or(Availability::NotResident, Availability::Available),
        ))
    }

    fn block_header(&'a self, block_number: u64) -> Option<&'a block::Block> {
        self.blocks.get(&block_number)
    }
}

fn parse_exact<T>(data: &[u8], field: &'static str) -> Result<T, Error>
where
    T: FromCbor,
    T::Error: From<hardy_cbor::decode::Error>,
    Error: From<T::Error>,
{
    hardy_cbor::decode::parse_exact::<T>(data).map_field_err(field)
}

/// The blocks this node cannot process, from [`classify_unsupported`], by
/// what the caller may do about them.
#[derive(Debug, Default)]
pub struct Classification {
    /// Unrecognised blocks flagged `delete_block_on_failure`.
    pub unrecognised_deletable: SmallVec<[u64; 4]>,
    /// Plaintext BIBs with an unrecognised context, flagged
    /// `delete_block_on_failure`.
    pub bib_deletable: SmallVec<[u64; 4]>,
    /// An unrecognised block set `report_on_failure`.
    pub report_unsupported_block: bool,
    /// A security block with an unsupported operation set `report_on_failure`.
    pub report_unsupported_security: bool,
}

/// §A: classifies the blocks this node cannot process into [`Classification`]
/// facts.
///
/// A block that sets `delete_bundle_on_failure` returns `Err` instead,
/// `Error::Unsupported` for an unrecognised block and the security block's own
/// error otherwise.
///
/// A `Type::Unrecognised(t)` block with `t` in `supported` counts as
/// recognised. BCB-encrypted BIBs surface in §B, after decryption.
///
/// # Panics
///
/// Panics if `bcb_ops` or `bib_ops` name a block absent from `blocks`: the
/// three are companion outputs of one [`parse`](crate::parse::parse).
pub fn classify_unsupported(
    blocks: &HashMap<u64, block::Block>,
    bcb_ops: &HashMap<u64, bpsec::bcb::OperationSet>,
    bib_ops: &HashMap<u64, bpsec::bib::OperationSet>,
    supported: &[u64],
) -> Result<Classification, Error> {
    match classify_unsupported_and_verdict(blocks, bcb_ops, bib_ops, supported) {
        (classification, None) => Ok(classification),
        (_, Some(verdict)) => Err(verdict),
    }
}

/// [`classify_unsupported`]'s facts together with its verdict, complete even
/// when a block demands the bundle's deletion: RFC 9171 §5.6 Step 4 reports,
/// then deletes.
///
/// # Panics
///
/// As [`classify_unsupported`].
pub fn classify_unsupported_and_verdict(
    blocks: &HashMap<u64, block::Block>,
    bcb_ops: &HashMap<u64, bpsec::bcb::OperationSet>,
    bib_ops: &HashMap<u64, bpsec::bib::OperationSet>,
    supported: &[u64],
) -> (Classification, Option<Error>) {
    let mut out = Classification::default();
    let mut verdict = None;

    for (&block_number, block) in blocks {
        let block::Type::Unrecognised(block_type) = block.block_type else {
            continue;
        };
        if supported.contains(&block_type) {
            continue;
        }
        if block.flags.report_on_failure {
            out.report_unsupported_block = true;
        }
        if block.flags.delete_bundle_on_failure {
            if verdict.is_none() {
                verdict = Some(Error::Unsupported(block_number));
            }
        } else if block.flags.delete_block_on_failure {
            out.unrecognised_deletable.push(block_number);
        }
    }

    for (&bcb_block_number, ops) in bcb_ops {
        let Some(error) = ops.unsupported_error() else {
            continue;
        };
        let flags = &blocks
            .get(&bcb_block_number)
            .expect("BCB number from bcb_ops must exist in blocks")
            .flags;
        if flags.report_on_failure {
            out.report_unsupported_security = true;
        }
        if flags.delete_bundle_on_failure && verdict.is_none() {
            verdict = Some(error.into());
        }
    }

    for (&bib_block_number, ops) in bib_ops {
        let Some(error) = ops.unsupported_error() else {
            continue;
        };
        let flags = &blocks
            .get(&bib_block_number)
            .expect("BIB number from bib_ops must exist in blocks")
            .flags;
        if flags.report_on_failure {
            out.report_unsupported_security = true;
        }
        if flags.delete_bundle_on_failure {
            if verdict.is_none() {
                verdict = Some(error.into());
            }
        } else if flags.delete_block_on_failure {
            out.bib_deletable.push(bib_block_number);
        }
    }

    (out, verdict)
}

/// §B: decrypts every BCB-encrypted BIB, checks it, stamps its coverage and
/// adds its operation set to `bib_ops`.
///
/// Returns the BIBs whose ciphertext did not authenticate (RFC 9172 §5.1.1),
/// for the caller's failure policy.
///
/// `NoKey` on a BIB is a skip that leaves its `Maybe` markers in place. Any
/// other BPSec error fails the call. With every covered BIB decrypted and
/// none failed, the residual `Maybe` markers collapse to `None`.
pub fn decrypt_and_validate_covered_bibs(
    data: &[u8],
    key_source: &dyn bpsec::key::KeySource,
    blocks: &mut HashMap<u64, block::Block>,
    bcb_ops: &HashMap<u64, bpsec::bcb::OperationSet>,
    bib_ops: &mut HashMap<u64, bpsec::bib::OperationSet>,
    decrypted_data: &mut HashMap<u64, zeroize::Zeroizing<Box<[u8]>>>,
    to_update: &HashMap<u64, Vec<u8>>,
) -> Result<SmallVec<[u64; 4]>, Error> {
    let mut had_nokey = false;
    let mut failed: SmallVec<[u64; 4]> = SmallVec::new();

    // Snapshotted so the loop can stamp coverage on `blocks`.
    let encrypted_bibs: SmallVec<[u64; 4]> = blocks
        .iter()
        .filter_map(|(&n, b)| {
            (matches!(b.block_type, block::Type::BlockIntegrity) && b.bcb.is_some()).then_some(n)
        })
        .collect();

    for bib_block_number in encrypted_bibs {
        let bcb_block_number = blocks
            .get(&bib_block_number)
            .expect("encrypted BIB filtered above")
            .bcb
            .expect("encrypted BIB filtered above");

        let bcb_op_set = bcb_ops
            .get(&bcb_block_number)
            .expect("BCB referenced by an encrypted BIB must be in bcb_ops");

        // The reader's borrow of `blocks` ends before the stamping.
        let plaintext = {
            let block_set = OverlayReader {
                blocks,
                source_data: data,
                decrypted_data,
                to_update,
            };
            let bcb_op = bcb_op_set
                .operations
                .get(&bib_block_number)
                .expect("BCB-protected BIB must have a BCB op for itself");
            match bcb_op.decrypt(
                key_source,
                bpsec::bcb::OperationArgs {
                    bpsec_source: &bcb_op_set.source,
                    target: bib_block_number,
                    source: bcb_block_number,
                    blocks: &block_set,
                },
            ) {
                Ok(p) => p,
                Err(bpsec::Error::NoKey) => {
                    had_nokey = true;
                    continue;
                }
                Err(bpsec::Error::DecryptionFailed) => {
                    // RFC 9172 §5.1.1: a failed fact; the targets stay `Maybe`.
                    failed.push(bib_block_number);
                    continue;
                }
                Err(e) => return Err(e.into()),
            }
        };

        // `bib::OperationSet` is strict-canonical, so `parse_exact` covers the
        // trailing-garbage check.
        let bib_op_set =
            parse_exact::<bpsec::bib::OperationSet>(&plaintext, "BPSec integrity extension block")?;

        bib_op_set.check(
            bib_block_number,
            &PlainReader {
                blocks: &*blocks,
                source_data: data,
            },
        )?;

        // RFC 9172 §3.8; BCB-AES-GCM cannot share a BCB, as its IV must be
        // unique.
        if bcb_op_set.can_share()
            && !bib_op_set
                .operations
                .keys()
                .any(|t| bcb_op_set.operations.contains_key(t))
        {
            return Err(bpsec::Error::BCBMustShareTarget.into());
        }

        // The parser stamped these `Maybe` for this BIB; the targets are now
        // known.
        for &target_number in bib_op_set.operations.keys() {
            blocks
                .get_mut(&target_number)
                .expect("OperationSet::check verified every target exists")
                .bib = block::BibCoverage::Some(bib_block_number);
        }

        decrypted_data.insert(bib_block_number, plaintext);
        bib_ops.insert(bib_block_number, bib_op_set);
    }

    // A `NoKey` BIB may still claim any `Maybe` target, and a failed one
    // leaves its targets unknown until dropped.
    if !had_nokey && failed.is_empty() {
        for block in blocks.values_mut() {
            if matches!(block.bib, block::BibCoverage::Maybe) {
                block.bib = block::BibCoverage::None;
            }
        }
    }

    Ok(failed)
}

/// The BIBs whose payload (block 1) target is still unchecked.
///
/// `#[must_use]`, as dropping it skips a verification.
#[must_use = "an unchecked payload target is an unverified integrity statement — defer to begin_payload_verification or assert empty"]
#[derive(Debug, Default)]
pub struct DeferredBibs(SmallVec<[u64; 4]>);

impl DeferredBibs {
    /// Returns `true` if every target was resident and checked.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = u64> + '_ {
        self.0.iter().copied()
    }
}

/// §C7: verifies every BIB operation set against its targets, returning the
/// [`DeferredBibs`] whose payload target was not resident, as on the
/// headers-only buffer of the streaming ingress gate.
///
/// [`begin_payload_verification`] re-checks those as the payload streams.
///
/// `bib_ops` is borrowed, not drained. `NoKey` is a skip, and a BCB-encrypted
/// target absent from `decrypted_data` is skipped and not deferred, as it is
/// re-verified at delivery.
pub fn verify_all_bibs(
    data: &[u8],
    key_source: &dyn bpsec::key::KeySource,
    blocks: &HashMap<u64, block::Block>,
    bib_ops: &HashMap<u64, bpsec::bib::OperationSet>,
    decrypted_data: &HashMap<u64, zeroize::Zeroizing<Box<[u8]>>>,
    to_update: &HashMap<u64, Vec<u8>>,
) -> Result<DeferredBibs, Error> {
    let mut deferred = SmallVec::new();
    for (&bib_block_number, ops) in bib_ops {
        let mut defer = false;
        for (&target_number, op) in &ops.operations {
            let target_block = blocks
                .get(&target_number)
                .expect("OperationSet::check verified targets exist");
            if target_block.bcb.is_some() && !decrypted_data.contains_key(&target_number) {
                continue;
            }
            // The payload's over-claiming extent is not in a headers-only
            // buffer.
            if !decrypted_data.contains_key(&target_number)
                && !to_update.contains_key(&target_number)
                && target_block.payload(data).is_none()
            {
                defer = true;
                continue;
            }
            let block_set = OverlayReader {
                blocks,
                source_data: data,
                decrypted_data,
                to_update,
            };
            match op.verify(
                key_source,
                bpsec::bib::OperationArgs {
                    bpsec_source: &ops.source,
                    target: target_number,
                    source: bib_block_number,
                    blocks: &block_set,
                },
            ) {
                Ok(()) => {}
                Err(bpsec::Error::NoKey) => {}
                Err(e) => return Err(e.into()),
            }
        }
        if defer {
            deferred.push(bib_block_number);
        }
    }
    Ok(DeferredBibs(deferred))
}

/// The streaming companion to [`verify_all_bibs`]: starts a verifier for the
/// payload target of every BIB in `bib_ops`, paired with the BIB's block
/// number.
///
/// The caller feeds it the payload as it streams and settles it with
/// [`bpsec::bib::Verifier::finish`]. A BCB-encrypted payload is left for
/// delivery, and `NoKey` is a skip.
pub fn begin_payload_verification(
    data: &[u8],
    key_source: &dyn bpsec::key::KeySource,
    blocks: &HashMap<u64, block::Block>,
    bib_ops: &HashMap<u64, bpsec::bib::OperationSet>,
) -> Result<Vec<(u64, bpsec::bib::Verifier)>, Error> {
    let empty_decrypted = HashMap::default();
    let empty_updates = HashMap::default();

    let mut verifiers = Vec::new();
    for (&bib_block_number, ops) in bib_ops {
        let Some(op) = ops.operations.get(&1) else {
            continue;
        };
        let target_block = blocks.get(&1).expect("payload block exists");
        if target_block.bcb.is_some() {
            continue;
        }
        let block_set = OverlayReader {
            blocks,
            source_data: data,
            decrypted_data: &empty_decrypted,
            to_update: &empty_updates,
        };
        match op.begin_verify(
            key_source,
            &bpsec::bib::OperationArgs {
                bpsec_source: &ops.source,
                target: 1,
                source: bib_block_number,
                blocks: &block_set,
            },
        ) {
            Ok(verifier) => verifiers.push((bib_block_number, verifier)),
            Err(bpsec::Error::NoKey) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(verifiers)
}

/// The outcomes of [`verify`] that still need a policy decision.
#[derive(Debug, Default)]
pub struct VerifyFacts {
    /// BCB-protected extension blocks whose ciphertext did not authenticate
    /// (RFC 9172 §5.1.1).
    pub failed: SmallVec<[u64; 4]>,
    /// BCB-protected extension blocks with no key available, with their type.
    pub nokey_ext: SmallVec<[(u64, block::Type); 4]>,
    /// The BIB operation sets with an unchecked payload target, drained out of
    /// `bib_ops` for [`begin_payload_verification`].
    pub deferred_bibs: HashMap<u64, bpsec::bib::OperationSet>,
}

/// The composed keyed pass: §B [`decrypt_and_validate_covered_bibs`], §C8
/// decrypts of BCB-protected per-hop blocks, then §C7 [`verify_all_bibs`].
///
/// Decrypts land in `decrypted` and BIB coverage on `blocks`. The
/// [`VerifyFacts`] carry what still needs policy. Any other BPSec error, or a
/// BIB that fails to verify, is an `Err`.
pub fn verify(
    data: &[u8],
    key_source: &dyn bpsec::key::KeySource,
    blocks: &mut HashMap<u64, block::Block>,
    bcb_ops: &HashMap<u64, bpsec::bcb::OperationSet>,
    bib_ops: &mut HashMap<u64, bpsec::bib::OperationSet>,
    decrypted: &mut HashMap<u64, zeroize::Zeroizing<Box<[u8]>>>,
    to_update: &HashMap<u64, Vec<u8>>,
) -> Result<VerifyFacts, Error> {
    let mut facts = VerifyFacts::default();

    let failed_bibs = decrypt_and_validate_covered_bibs(
        data, key_source, blocks, bcb_ops, bib_ops, decrypted, to_update,
    )?;
    facts.failed.extend(failed_bibs);

    let to_decrypt: SmallVec<[(u64, block::Type, u64); 4]> = blocks
        .iter()
        .filter_map(|(&n, b)| {
            matches!(
                b.block_type,
                block::Type::PreviousNode | block::Type::BundleAge | block::Type::HopCount
            )
            .then(|| b.bcb.map(|bcb_n| (n, b.block_type, bcb_n)))
            .flatten()
        })
        .collect();
    for (target_number, target_type, bcb_block_number) in to_decrypt {
        let bcb_op_set = bcb_ops
            .get(&bcb_block_number)
            .expect("BCB referenced by encrypted block must be in bcb_ops");
        let result = {
            let block_set = OverlayReader {
                blocks,
                source_data: data,
                decrypted_data: decrypted,
                to_update,
            };
            let bcb_op = bcb_op_set
                .operations
                .get(&target_number)
                .expect("BCB protects this target");
            bcb_op.decrypt(
                key_source,
                bpsec::bcb::OperationArgs {
                    bpsec_source: &bcb_op_set.source,
                    target: target_number,
                    source: bcb_block_number,
                    blocks: &block_set,
                },
            )
        };
        match result {
            Ok(p) => {
                decrypted.insert(target_number, p);
            }
            Err(bpsec::Error::NoKey) => facts.nokey_ext.push((target_number, target_type)),
            Err(bpsec::Error::DecryptionFailed) => facts.failed.push(target_number),
            Err(e) => return Err(e.into()),
        }
    }

    // The deferred op-sets are drained out of `bib_ops`, as
    // `begin_payload_verification` takes them owned.
    for n in verify_all_bibs(data, key_source, blocks, bib_ops, decrypted, to_update)?.iter() {
        let ops = bib_ops
            .remove(&n)
            .expect("deferred BIB numbers come from bib_ops keys");
        facts.deferred_bibs.insert(n, ops);
    }

    Ok(facts)
}
