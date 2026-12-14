/*!
BPSec-aware editing primitives.

Layer 2 of bpv7's editing stack — adds key-aware operations to the
BPSec-agnostic [`crate::editor::Editor`]. The [`BPSecEditor`] extension
trait provides:

- [`BPSecEditor::remove_blocks`](crate::bpsec::edit::BPSecEditor::remove_blocks) — bulk
  cascade-through-encrypted-BIB block removal. Lenient: silently
  retains the covered targets of any BIB that would be partially shrunk
  without an available Encrypt key, and returns the actually-removed
  set. For naive single-block removal that errors on any BPSec
  involvement, use [`Editor::remove_block`](crate::editor::Editor::remove_block) instead.
- [`BPSecEditor::remove_integrity`](crate::bpsec::edit::BPSecEditor::remove_integrity) — strip a target block's BIB
  signature, restoring CRC if necessary. Keyless.

and the free function [`remove_encryption`](crate::bpsec::edit::remove_encryption) decrypts a target block and
rewrites it in plaintext, including the §3.8 share-target handshake with
any BIB that covers the decrypted block.

The bare [`crate::editor::Editor`] stays key-free and refuses cascades
through encrypted BIBs with [`crate::editor::Error::BibIsEncrypted`].
The capability is opt-in: callers that want it pull
`use hardy_bpv7::bpsec::edit::BPSecEditor;` into scope; callers that
don't, don't see the methods.

Both the BPA's output doors (applying the RFC 9172 §5.1.1 removals its
ingress scheduled) and external tools / third-party callers (including
`rewrite::apply_rewrites`) go through this trait for anything that
needs a [`key::KeySource`].
*/

use alloc::{boxed::Box, vec::Vec};

use hardy_cbor::{decode::parse_exact, encode::emit};
use smallvec::SmallVec;

use crate::{
    HashMap, HashSet, block,
    bpsec::{Error, bcb, bib, key},
    crc,
    editor::{Editor, EditorReader, Error as EditorError},
};

/// BPSec-aware operations on an [`Editor`]. See module docs for the
/// capability list. Implemented on [`Editor<'_>`] in this module.
pub trait BPSecEditor: Sized {
    /// Bulk-remove blocks with full BPSec cascade handling. Returns the
    /// editor and the set of block numbers actually removed.
    ///
    /// For naive single-block removal that errors on any BPSec
    /// involvement, use [`Editor::remove_block`](crate::editor::Editor::remove_block) (the inherent method).
    /// For cascade-aware single-block removal, call this with a
    /// 1-element set and inspect the returned set.
    ///
    /// Lenient on four fronts: (a) when the cascade would partially shrink
    /// a BCB-encrypted BIB and no Encrypt-capable key is available, the
    /// affected BIB's covered targets are silently retained — a dangling
    /// BIB reference would be worse; (b) a BCB-encrypted BIB that cannot
    /// be decrypted at all (NoKey or DecryptionFailed) is left encrypted
    /// and skipped during staging. If such a BIB is in `blocks` it is
    /// removed wholesale in the cascade step via `remove_block_inner`,
    /// which strips it from its BCB's plaintext OperationSet without
    /// needing to read the BIB body; (c) a target whose encrypted-BIB
    /// coverage is unresolved ([`block::BibCoverage::Maybe`]) is silently
    /// retained while any undecryptable BIB survives — removing it would
    /// leave that BIB's ciphertext OperationSet listing a nonexistent
    /// block for downstream key-holders; (d) the BIB that targets the
    /// primary block is retained while another operation's scope includes
    /// the primary ([`Editor`]'s rule), since removing it would restore the
    /// primary's CRC and break that operation. An encrypted BIB counts as
    /// such an operation whether or not a key is supplied: the rule judges
    /// the bundle before the cascade stages any decrypted BIB.
    ///
    /// Strict on the rest: requests naming the primary block, the payload
    /// block, or a BCB whose targets are not all also in `blocks` (which
    /// would strand ciphertext that reparses as plaintext) are errors.
    ///
    /// The returned set contains the requested blocks that were actually
    /// removed: never phantom numbers the bundle doesn't hold, and not the
    /// blocks the leniency rules above pulled back — so an entirely
    /// pulled-back request reports an empty set, which
    /// [`rewrite::apply_rewrites`](crate::rewrite::apply_rewrites) maps to
    /// "no rewrite".
    ///
    /// All-dead shrinks (every target of a covering BIB is in `blocks`)
    /// need no Encrypt key: the cascade empties the OperationSet and
    /// recursively drops the BIB.
    ///
    /// Targets uncovered by a removed BIB keep their original CRC type —
    /// see [`remove_integrity`] for why no CRC is restored on this path —
    /// except the primary block, which must carry a CRC once no BIB
    /// targets it (RFC 9171 §4.3.1): a primary without one gains CRC32.
    ///
    /// [`remove_integrity`]: BPSecEditor::remove_integrity
    #[allow(clippy::result_large_err)]
    fn remove_blocks<K>(
        self,
        blocks: HashSet<u64>,
        key_source: &K,
    ) -> Result<(Self, HashSet<u64>), (Self, EditorError)>
    where
        K: key::KeySource + ?Sized;

    /// Strip the integrity check (BIB) covering a target block. Restores
    /// a CRC on the target if it had none and is no longer BCB-protected.
    ///
    /// The CRC restoration is deliberately unique to this path. It edits
    /// a *processable* BIB — a checkable integrity statement — so the CRC
    /// preserves the continuity of protection the caller is knowingly
    /// downgrading. Removing a BIB wholesale (via [`remove_blocks`])
    /// restores nothing: that path exists for BIBs that cannot be
    /// processed here (unknown context, malformed — the RFC 9172 §5.1.1
    /// failure-drop), which never made a checkable integrity statement
    /// this node could transcribe into a CRC it vouches for.
    ///
    /// Errors with [`Error::NotSigned`] if the target has no covering
    /// BIB. Errors if the covering BIB is itself BCB-encrypted (the BIB
    /// OpSet parse on ciphertext fails) — use [`remove_blocks`] for
    /// that case. On the primary block, the restored CRC changes its
    /// bytes, so it errors with
    /// [`PrimaryInSecurityScope`](EditorError::PrimaryInSecurityScope)
    /// while another operation's scope includes the primary, before any
    /// edit.
    ///
    /// [`remove_blocks`]: crate::bpsec::edit::BPSecEditor::remove_blocks
    #[allow(clippy::result_large_err)]
    fn remove_integrity(self, block_number: u64) -> Result<Self, (Self, EditorError)>;
}

impl<'a> BPSecEditor for Editor<'a> {
    fn remove_blocks<K>(
        mut self,
        mut to_remove: HashSet<u64>,
        key_source: &K,
    ) -> Result<(Self, HashSet<u64>), (Self, EditorError)>
    where
        K: key::KeySource + ?Sized,
    {
        // 0. Screen the request. The primary and payload blocks are never
        //    removable, and a BCB may only be removed together with all of
        //    its targets — removing it alone would strand ciphertext that
        //    reparses as plaintext downstream. (BIBs in the request are
        //    fine: removing a BIB wholesale is the RFC 9172 §5.1.1
        //    failure-drop.)
        if to_remove.contains(&0) {
            return Err((self, EditorError::PrimaryBlock));
        }
        if to_remove.contains(&1) {
            return Err((self, EditorError::PayloadBlock));
        }
        for &n in &to_remove {
            if !self
                .block(n)
                .is_some_and(|(b, _)| matches!(b.block_type, block::Type::BlockSecurity))
            {
                continue;
            }
            let strands = match decode_bcb_opset(&self, n) {
                Ok(Some(opset)) => opset.operations.keys().any(|t| !to_remove.contains(t)),
                Ok(None) => false,
                Err(e) => return Err((self, e)),
            };
            if strands {
                return Err((self, Error::StrandsCiphertext(n).into()));
            }
        }

        // 1. Enumerate the BCB-encrypted BIBs the cascade might touch.
        let encrypted_bibs: Vec<(u64, u64)> = self
            .block_numbers()
            .filter_map(|n| {
                let (block, _) = self.block(n)?;
                if matches!(block.block_type, block::Type::BlockIntegrity) {
                    block.bcb.map(|bcb_n| (n, bcb_n))
                } else {
                    None
                }
            })
            .collect();

        // 2. For each, decrypt the body, decide stage / reencrypt / pull-back.
        let mut staging = CascadeStaging::default();
        let mut decrypted_plaintexts: HashMap<u64, zeroize::Zeroizing<Box<[u8]>>> = HashMap::new();
        // Targets whose encrypted-BIB coverage got resolved by a successful
        // decrypt, and the BIBs that stayed opaque — both feed the
        // `Maybe`-target pull-back below.
        let mut resolved_targets: HashSet<u64> = HashSet::new();
        let mut undecrypted_bibs: SmallVec<[u64; 4]> = SmallVec::new();

        for (bib_num, bcb_num) in encrypted_bibs {
            let bcb_opset = match decode_bcb_opset(&self, bcb_num) {
                Ok(Some(opset)) => opset,
                Ok(None) => continue,
                Err(e) => return Err((self, e)),
            };

            // Decrypt + parse the BIB body.
            let (editor, outcome) =
                decrypt_covered_bib(self, &bcb_opset, bib_num, bcb_num, key_source);
            self = editor;
            let (plaintext, bib_opset) = match outcome {
                CoveredBib::NotCovered => continue,
                // NoKey or DecryptionFailed: leave the BIB encrypted and
                // skip staging. A corrupt (undecryptable) BIB is handled
                // the same as NoKey — it is leniently retained here and
                // removed wholesale in step 4 if the caller included it
                // in `to_remove` (RFC 9172 §5.1.1 failure-drop). Its
                // targets, if requested, are pulled back below unless the
                // BIB itself is going too.
                CoveredBib::DecryptFailed => {
                    undecrypted_bibs.push(bib_num);
                    continue;
                }
                CoveredBib::ParseFailed(e) => return Err((self, e)),
                CoveredBib::Decrypted(plaintext, opset) => (plaintext, opset),
            };
            resolved_targets.extend(bib_opset.operations.keys().copied());

            let dead_count = bib_opset
                .operations
                .keys()
                .filter(|t| to_remove.contains(*t))
                .count();
            if dead_count == 0 {
                continue;
            }

            if dead_count < bib_opset.operations.len() {
                // Partial shrink — needs Encrypt-capable key.
                if key_source
                    .key(&bcb_opset.source, &[key::Operation::Encrypt])
                    .is_none()
                {
                    // Pull the BIB's targets back out of to_remove.
                    // Keeping the BIB intact wins over honouring delete
                    // flags on its surviving targets — the alternative
                    // is dangling BIB references.
                    for t in bib_opset.operations.keys() {
                        to_remove.remove(t);
                    }
                    continue;
                }
                staging.reencrypt_bib_nums.push(bib_num);
            }
            // All-dead shrinks fall through here too — the cascade will
            // empty the OpSet and recursively drop the BIB; no
            // re-encryption needed. The decrypt resolves the dead targets'
            // `Maybe` coverage to this BIB, which is what lets the cascade
            // strip them from it; the survivors keep `Maybe`, as a keyless
            // reader still sees them.
            for &target in bib_opset.operations.keys() {
                if to_remove.contains(&target) {
                    self.set_bib_target(target, bib_num);
                }
            }
            staging.stage_bib_plaintext.push(bib_num);
            decrypted_plaintexts.insert(bib_num, plaintext);
        }

        // 2b. A `Maybe`-covered target must not be removed before its
        //     coverage is resolved: if an encrypted BIB survives
        //     undecrypted, dropping the target could leave that BIB's
        //     ciphertext OperationSet listing a nonexistent block for
        //     downstream key-holders. Pull such targets back out of
        //     `to_remove` — the same trade as the partial-shrink rule
        //     above, consistency over delete flags. When every
        //     undecryptable BIB is itself being removed, no stale listing
        //     can survive and the targets may go.
        if undecrypted_bibs.iter().any(|n| !to_remove.contains(n)) {
            to_remove.retain(|&n| {
                resolved_targets.contains(&n)
                    || !self
                        .block(n)
                        .is_some_and(|(b, _)| matches!(b.bib, block::BibCoverage::Maybe))
            });
        }

        // 2c. Removing the BIB that targets the primary restores the
        //     primary's CRC (RFC 9171 §4.3.1), changing its bytes, so while
        //     another operation's scope includes the primary that BIB is
        //     retained, as the rules above retain what cannot go safely.
        let mut restore_primary_crc = false;
        if let Some(bib) = self.primary_bib()
            && to_remove.contains(&bib)
            && self
                .block(0)
                .is_some_and(|(b, _)| matches!(b.crc_type, crc::CrcType::None))
        {
            if self.primary_scoped_operation(&to_remove).is_some() {
                to_remove.remove(&bib);
            } else {
                restore_primary_crc = true;
            }
        }

        // 3. Stage plaintext into Editor templates so
        //    remove_from_bib_targets reads plaintext instead of tripping
        //    on ciphertext.
        for &bib_num in &staging.stage_bib_plaintext {
            let plaintext = decrypted_plaintexts
                .get(&bib_num)
                .expect("staged BIB must be in decrypted_plaintexts");
            self = self
                .update_block_inner(bib_num)?
                .with_data(plaintext.as_ref().to_vec().into())
                .rebuild();
        }

        // 4. Cascade. HashSet iteration order is non-deterministic but
        //    the cascade is order-independent: BIB/BCB shrinkage commutes.
        //    Report only the requested blocks the bundle actually holds:
        //    phantom numbers must not read as removals (a caller like
        //    `apply_rewrites` treats a non-empty set as "rewritten").
        let removed: HashSet<u64> = to_remove
            .iter()
            .copied()
            .filter(|&n| self.block(n).is_some())
            .collect();
        for block_number in to_remove {
            self = self.remove_block_inner(block_number)?;
        }

        // 5. Re-encrypt the partial-shrink BIBs that survived.
        for bib_num in staging.reencrypt_bib_nums {
            // The BIB may have been all-dead-shrunk away if its plaintext
            // OpSet was emptied — check before re-encrypting.
            let Some(bcb_num) = self.block(bib_num).and_then(|(b, _)| b.bcb) else {
                continue;
            };
            let bcb_opset = match decode_bcb_opset(&self, bcb_num) {
                Ok(Some(opset)) => opset,
                Ok(None) => continue,
                Err(e) => return Err((self, e)),
            };
            self = match reencrypt_covered_bib(self, bib_num, bcb_num, bcb_opset, key_source) {
                Ok(e) => e,
                Err((ed, e)) => return Err((ed, e.into())),
            };
        }

        // 6. The primary lost its BIB: restore its CRC.
        if restore_primary_crc {
            self = self.with_bundle_crc_type(crc::CrcType::CRC32_CASTAGNOLI)?;
        }

        Ok((self, removed))
    }

    fn remove_integrity(self, block_number: u64) -> Result<Self, (Self, EditorError)> {
        let Some((target_block, _)) = self.block(block_number) else {
            return Err((self, EditorError::NoSuchBlock(block_number)));
        };
        let block::BibCoverage::Some(bib) = target_block.bib else {
            return Err((self, Error::NotSigned.into()));
        };
        remove_integrity_inner(self, block_number, bib)
    }
}

/// Remove the encryption from a block in the bundle: decrypt the target
/// under its BCB, rewrite it in plaintext, and drop the target from the
/// BCB (removing the BCB entirely if it has no remaining targets).
///
/// Per RFC 9172 Section 3.8 ("A BCB MUST NOT target a BIB unless it shares
/// a security target with that BIB"), any BIB *in the same BCB* that also
/// covers the decrypted block must itself be decrypted and stripped. That
/// path is reached only by future multi-target security contexts:
/// BCB-AES-GCM (RFC 9173) keeps its IV in the context parameters and so
/// cannot share a BCB across targets ([`bcb::Operation::can_share`] is
/// false).
///
/// On error, returns the editor along with the error so it can be reused
/// for recovery.
#[allow(clippy::result_large_err)]
pub fn remove_encryption<'a, K>(
    mut editor: Editor<'a>,
    block_number: u64,
    key_source: &K,
) -> Result<Editor<'a>, (Editor<'a>, EditorError)>
where
    K: key::KeySource + ?Sized,
{
    if block_number == 0 {
        return Err((editor, EditorError::PrimaryBlock));
    }

    let Some((target_block, _)) = editor.block(block_number) else {
        return Err((editor, EditorError::NoSuchBlock(block_number)));
    };
    let Some(bcb) = target_block.bcb else {
        return Err((editor, Error::NotEncrypted.into()));
    };
    let original_block = target_block.clone();

    let opset = match decode_bcb_opset(&editor, bcb) {
        Ok(Some(opset)) => opset,
        Ok(None) => return Ok(editor),
        Err(e) => return Err((editor, e)),
    };

    // The BCB might not actually list this block (inconsistent bundle):
    // nothing to decrypt, leave it untouched.
    let Some(op) = opset.operations.get(&block_number) else {
        return Ok(editor);
    };

    // Decrypt the target payload.
    let block_set = EditorReader { editor };
    let mut target_payload = match op.decrypt(
        key_source,
        bcb::OperationArgs {
            bpsec_source: &opset.source,
            target: block_number,
            source: bcb,
            blocks: &block_set,
        },
    ) {
        Ok(t) => t,
        Err(e) => return Err((block_set.editor, e.into())),
    };
    editor = block_set.editor;

    // Steal the plaintext out of the Zeroizing guard — this is an explicit
    // 'remove the encryption', so dropping the guard is intended.
    let target_payload: Box<[u8]> = core::mem::take(&mut target_payload);

    // The block is rewritten in plaintext, with a CRC-32C added where it
    // has none and no BIB covers it. A block a BIB may cover gets none: RFC
    // 9173 §3.8.1 has a BIB's security source remove a target's CRC before
    // signing, and `BibCoverage::Maybe` marks an encrypted BIB, its targets
    // unread, that may cover the block.
    let mut block = editor
        .update_block_inner(block_number)?
        .with_data(target_payload.into_vec().into());
    if matches!(original_block.bib, block::BibCoverage::None)
        && matches!(original_block.crc_type, crc::CrcType::None)
    {
        block = block.with_crc_type(crc::CrcType::CRC32_CASTAGNOLI);
    }
    editor = block.rebuild();

    // §3.8 share-target handshake (multi-target contexts only — see the
    // doc comment): strip any BIB in this BCB that also covers the
    // now-decrypted block.
    if opset.can_share() {
        let bib_targets: SmallVec<[u64; 4]> = opset
            .operations
            .keys()
            .copied()
            .filter(|&target| {
                editor
                    .block(target)
                    .is_some_and(|(blk, _)| matches!(blk.block_type, block::Type::BlockIntegrity))
            })
            .collect();

        for bib_block_num in bib_targets {
            let (ed, outcome) = decrypt_covered_bib(editor, &opset, bib_block_num, bcb, key_source);
            editor = ed;
            let (plaintext, bib_opset) = match outcome {
                CoveredBib::NotCovered => continue,
                // Can't decrypt the BIB — leaving it would violate §3.8.
                CoveredBib::DecryptFailed => {
                    return Err((editor, EditorError::CannotDecryptRelatedBib(bib_block_num)));
                }
                CoveredBib::ParseFailed(e) => return Err((editor, e)),
                CoveredBib::Decrypted(plaintext, opset) => (plaintext, opset),
            };

            // Only act on BIBs that actually cover the decrypted block;
            // others stay encrypted.
            if bib_opset.operations.contains_key(&block_number) {
                // Stage the plaintext so remove_integrity_inner reads it,
                // drop the BIB's now-redundant BCB protection, then strip
                // its signature over the decrypted block.
                editor = editor
                    .update_block_inner(bib_block_num)?
                    .with_data(plaintext.as_ref().to_vec().into())
                    .rebuild();
                editor = editor.remove_from_bcb_targets(bib_block_num, bcb)?;
                editor = remove_integrity_inner(editor, block_number, bib_block_num)?;
            }
        }
    }

    // Drop the decrypted block from the BCB (removing the BCB entirely if
    // it now has no targets).
    editor.remove_from_bcb_targets(block_number, bcb)
}

// ===========================================================================
// Private — cascade staging + post-cascade re-encryption
// ===========================================================================

/// Internal record of which BCB-encrypted BIBs the cascade will touch
/// (`stage_bib_plaintext`) and the subset that survive a partial shrink
/// and therefore need re-encryption (`reencrypt_bib_nums`).
#[derive(Default)]
struct CascadeStaging {
    stage_bib_plaintext: SmallVec<[u64; 4]>,
    reencrypt_bib_nums: SmallVec<[u64; 4]>,
}

/// Decode the BCB's plaintext OperationSet from the editor's current
/// view of the BCB block. Returns `Ok(None)` if the block is missing or
/// has no payload (defensive); `Err` only if the CBOR parse fails.
fn decode_bcb_opset(
    editor: &Editor<'_>,
    bcb_num: u64,
) -> Result<Option<bcb::OperationSet>, EditorError> {
    let Some((_, Some(bcb_payload))) = editor.block(bcb_num) else {
        return Ok(None);
    };
    match parse_exact::<bcb::OperationSet>(bcb_payload) {
        Ok(opset) => Ok(Some(opset)),
        Err(e) => Err(crate::error::Error::InvalidField {
            field: "BCB Abstract Syntax Block",
            source: Box::new(e.into()),
        }
        .into()),
    }
}

/// Outcome of decrypting and parsing a BCB-covered BIB's OperationSet.
/// The failure policy is left to the caller: `NoKey` is a soft skip during
/// a bulk delete but a hard error when decrypting a block for delivery.
enum CoveredBib {
    /// The BCB OperationSet has no entry for this BIB — nothing to do.
    NotCovered,
    /// Decryption failed (NoKey or DecryptionFailed).
    DecryptFailed,
    /// Decryption succeeded but the plaintext is not a valid BIB OpSet.
    ParseFailed(EditorError),
    /// Decryption and parse succeeded — the plaintext and its OperationSet.
    Decrypted(zeroize::Zeroizing<Box<[u8]>>, bib::OperationSet),
}

/// Decrypt a BCB-covered BIB body and parse its OperationSet, using the
/// per-target `Operation` already decoded into `bcb_opset`. Threads the
/// editor through (the [`EditorReader`] borrows it for the AAD lookup)
/// and returns it alongside the [`CoveredBib`] outcome.
fn decrypt_covered_bib<'a, K>(
    editor: Editor<'a>,
    bcb_opset: &bcb::OperationSet,
    bib_num: u64,
    bcb_num: u64,
    key_source: &K,
) -> (Editor<'a>, CoveredBib)
where
    K: key::KeySource + ?Sized,
{
    let Some(bcb_op) = bcb_opset.operations.get(&bib_num) else {
        return (editor, CoveredBib::NotCovered);
    };
    let block_set = EditorReader { editor };
    let result = bcb_op.decrypt(
        key_source,
        bcb::OperationArgs {
            bpsec_source: &bcb_opset.source,
            target: bib_num,
            source: bcb_num,
            blocks: &block_set,
        },
    );
    let editor = block_set.editor;
    let plaintext = match result {
        Ok(p) => p,
        Err(_) => return (editor, CoveredBib::DecryptFailed),
    };
    match parse_exact::<bib::OperationSet>(&plaintext) {
        Ok(opset) => (editor, CoveredBib::Decrypted(plaintext, opset)),
        Err(e) => (
            editor,
            CoveredBib::ParseFailed(
                crate::error::Error::InvalidField {
                    field: "BIB Abstract Syntax Block",
                    source: Box::new(e.into()),
                }
                .into(),
            ),
        ),
    }
}

/// Re-encrypt a BCB-covered BIB whose plaintext OperationSet has changed
/// during the cascading block-delete in
/// [`BPSecEditor::remove_blocks`](crate::bpsec::edit::BPSecEditor::remove_blocks).
///
/// When the cascade drops a non-security block, any BIB referencing it
/// has its OperationSet shrunk. A shrunk BIB that (a) survives the empty
/// check and (b) is itself covered by a BCB has stale ciphertext under
/// that BCB and must be re-encrypted before the bundle is re-serialised.
///
/// Bypasses the [`encryptor::Encryptor`] orchestrator and calls
/// [`rfc9173::bcb_aes_gcm::Operation::encrypt`] directly. AAD inputs
/// (primary block bytes, target/source block headers) are unchanged
/// across the cascade — only the BIB's BTSD differs — so reusing the
/// original `scope_flags`, BCB source EID, and key is sound. The
/// primitive generates a fresh 12-byte IV internally.
///
/// **Caller contract:** the BIB block must have already been updated in
/// `editor` to carry the new plaintext OperationSet bytes.
///
/// Returns `(editor, error)` on encryption failure so the caller can
/// preserve the editor for cleanup.
#[allow(clippy::result_large_err)]
fn reencrypt_covered_bib<'a, K>(
    editor: Editor<'a>,
    bib_block_number: u64,
    bcb_block_number: u64,
    bcb_opset: bcb::OperationSet,
    key_source: &K,
) -> Result<Editor<'a>, (Editor<'a>, Error)>
where
    K: key::KeySource + ?Sized,
{
    let bcb::OperationSet {
        source: bpsec_source,
        mut operations,
    } = bcb_opset;

    // Reuse the existing per-target Operation as a template — block
    // numbers (and therefore AAD inputs) are unchanged across the cascade,
    // so the existing context parameters carry over and `encrypt` produces
    // a fresh entry with rotated per-context state (e.g. AES-GCM IV) plus
    // the ciphertext. The caller must have staged the new BIB plaintext
    // into the editor already, so `EditorReader` surfaces it via
    // `args.blocks.block(target)`.
    // Invariant: `remove_blocks` only re-encrypts a BIB that is a target of
    // this BCB, so the OperationSet always has an entry for it.
    let template_op = operations.get(&bib_block_number).unwrap_or_else(|| {
        panic!(
            "BCB OperationSet must contain the target BIB {bib_block_number} being re-encrypted (logic bug)"
        )
    });
    let editor_bs = EditorReader { editor };
    let result = template_op.encrypt(
        key_source,
        bcb::OperationArgs {
            bpsec_source: &bpsec_source,
            target: bib_block_number,
            source: bcb_block_number,
            blocks: &editor_bs,
        },
    );
    let editor = editor_bs.editor;
    let (new_op, ciphertext) = match result {
        Ok(t) => t,
        Err(e) => return Err((editor, e)),
    };

    // Overwrite the BIB block with ciphertext. The plaintext staged by
    // the caller never reaches wire output — the editor's plan for this
    // block now ends in the ciphertext state.
    //
    // The BIB keeps its CRC: the CRC field is in neither the ciphertext nor
    // the AAD (RFC 9173 §4.7.1, §4.7.2), so keeping it changes no result,
    // and it is the one check a node without the key can make on the block.
    let editor = editor
        .update_block_inner(bib_block_number)
        .unwrap_or_else(|(_, e)| {
            // Unreachable: BIB {bib_block_number} is an existing block.
            panic!("update_block on existing BIB {bib_block_number} cannot fail (logic bug): {e}")
        })
        .with_data(ciphertext.into_vec().into())
        .rebuild();

    // Replace the BCB's per-target entry with the fresh Operation and
    // re-emit the OperationSet for the BCB block. `HashMap::insert`
    // overwrites on existing key.
    operations.insert(bib_block_number, new_op);
    let new_bcb_opset = bcb::OperationSet {
        source: bpsec_source,
        operations,
    };
    let editor = editor
        .update_block_inner(bcb_block_number)
        .unwrap_or_else(|(_, e)| {
            // Unreachable: BCB {bcb_block_number} is an existing block.
            panic!("update_block on existing BCB {bcb_block_number} cannot fail (logic bug): {e}")
        })
        .with_data(emit(&new_bcb_opset).0.into())
        .rebuild();

    Ok(editor)
}

/// Remove integrity from a block when the BIB block number is already known.
/// Removes the target from the BIB and restores the CRC if needed.
#[allow(clippy::result_large_err)]
fn remove_integrity_inner<'a>(
    mut editor: Editor<'a>,
    block_number: u64,
    bib_block_num: u64,
) -> Result<Editor<'a>, (Editor<'a>, EditorError)> {
    let (has_bcb, needs_crc) = editor
        .block(block_number)
        .map(|(b, _)| (b.bcb.is_some(), matches!(b.crc_type, crc::CrcType::None)))
        .unwrap_or((false, false));

    // Restoring the primary's CRC changes its bytes, which would break
    // every other operation whose scope includes the primary: refused
    // before any edit.
    if block_number == 0
        && !has_bcb
        && needs_crc
        && let Some(security_block) = editor.primary_scoped_operation(&HashSet::new())
    {
        return Err((editor, EditorError::PrimaryInSecurityScope(security_block)));
    }

    editor = editor.remove_from_bib_targets(block_number, bib_block_num)?;

    if !has_bcb && needs_crc {
        if block_number == 0 {
            editor = editor.with_bundle_crc_type(crc::CrcType::CRC32_CASTAGNOLI)?;
        } else {
            editor = editor
                .update_block_inner(block_number)?
                .with_crc_type(crc::CrcType::CRC32_CASTAGNOLI)
                .rebuild();
        }
    }

    Ok(editor)
}
