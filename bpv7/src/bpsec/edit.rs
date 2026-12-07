//! Key-aware editing over [`crate::editor::Editor`]: the
//! [`BPSecEditor`](crate::bpsec::edit::BPSecEditor) extension trait and
//! [`remove_encryption`](crate::bpsec::edit::remove_encryption).

use alloc::{boxed::Box, vec::Vec};

use hardy_cbor::{decode::parse_exact, encode::emit};
use smallvec::SmallVec;

use crate::{
    HashMap, HashSet, block,
    bpsec::{Error, bcb, bib, key},
    crc,
    editor::{Editor, EditorReader, Error as EditorError},
};

/// BPSec-aware operations on an [`Editor`], implemented on [`Editor<'_>`] here.
pub trait BPSecEditor: Sized {
    /// The primary block, the payload block and a BCB without all its targets
    /// are refused.
    ///
    /// A target is kept, and left out of the returned set, when removing it
    /// would shrink an encrypted BIB no Encrypt key can rewrite, would leave an
    /// undecryptable BIB listing it, or would restore the primary's CRC under
    /// another operation's scope. No CRC is restored on an uncovered target,
    /// except the primary, which RFC 9171 §4.3.1 wants one on.
    #[allow(clippy::result_large_err)]
    fn remove_blocks<K>(
        self,
        blocks: HashSet<u64>,
        key_source: &K,
    ) -> Result<(Self, HashSet<u64>), (Self, EditorError)>
    where
        K: key::KeySource + ?Sized;

    /// Restores a CRC on a target left with neither BIB nor BCB.
    ///
    /// Errors with [`Error::NotSigned`] when no BIB covers the block, when
    /// the covering BIB is itself encrypted (use `remove_blocks`), and with
    /// [`PrimaryInSecurityScope`](EditorError::PrimaryInSecurityScope) when
    /// the primary's restored CRC would break another operation.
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
        // A BCB may only go with all its targets: alone, it strands ciphertext
        // that reparses as plaintext.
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

        let mut staging = CascadeStaging::default();
        let mut decrypted_plaintexts: HashMap<u64, zeroize::Zeroizing<Box<[u8]>>> = HashMap::new();
        let mut resolved_targets: HashSet<u64> = HashSet::new();
        let mut undecrypted_bibs: SmallVec<[u64; 4]> = SmallVec::new();

        for (bib_num, bcb_num) in encrypted_bibs {
            let bcb_opset = match decode_bcb_opset(&self, bcb_num) {
                Ok(Some(opset)) => opset,
                Ok(None) => continue,
                Err(e) => return Err((self, e)),
            };

            let (editor, outcome) =
                decrypt_covered_bib(self, &bcb_opset, bib_num, bcb_num, key_source);
            self = editor;
            let (plaintext, bib_opset) = match outcome {
                CoveredBib::NotCovered => continue,
                // An undecryptable BIB is left encrypted and unstaged; if
                // requested it goes wholesale (RFC 9172 §5.1.1), else its
                // targets are pulled back.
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
                if key_source
                    .key(&bcb_opset.source, &[key::Operation::Encrypt])
                    .is_none()
                {
                    // A dangling BIB reference is worse than an unhonoured
                    // delete.
                    for t in bib_opset.operations.keys() {
                        to_remove.remove(t);
                    }
                    continue;
                }
                staging.reencrypt_bib_nums.push(bib_num);
            }
            // An all-dead shrink empties the set and drops the BIB; the
            // survivors keep `Maybe`, as a keyless reader still sees them.
            for &target in bib_opset.operations.keys() {
                if to_remove.contains(&target) {
                    self.set_bib_target(target, bib_num);
                }
            }
            staging.stage_bib_plaintext.push(bib_num);
            decrypted_plaintexts.insert(bib_num, plaintext);
        }

        // A `Maybe` target removed under a surviving undecrypted BIB would
        // leave that BIB's ciphertext listing a block that is gone.
        if undecrypted_bibs.iter().any(|n| !to_remove.contains(n)) {
            to_remove.retain(|&n| {
                resolved_targets.contains(&n)
                    || !self
                        .block(n)
                        .is_some_and(|(b, _)| matches!(b.bib, block::BibCoverage::Maybe))
            });
        }

        // Removing the primary's BIB restores its CRC (RFC 9171 §4.3.1), which
        // another operation's scope may forbid.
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

        // Staged so `remove_from_bib_targets` reads plaintext.
        for &bib_num in &staging.stage_bib_plaintext {
            let plaintext = decrypted_plaintexts
                .get(&bib_num)
                .expect("staged BIB must be in decrypted_plaintexts");
            self = self
                .update_block_inner(bib_num)?
                .with_data(plaintext.as_ref().to_vec().into())
                .rebuild();
        }

        // The cascade is order-independent, so `HashSet` order is fine; a
        // phantom number must not read as a removal.
        let removed: HashSet<u64> = to_remove
            .iter()
            .copied()
            .filter(|&n| self.block(n).is_some())
            .collect();
        for block_number in to_remove {
            self = self.remove_block_inner(block_number)?;
        }

        for bib_num in staging.reencrypt_bib_nums {
            // An all-dead shrink may have dropped the BIB already.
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

/// Decrypts `block_number` under its BCB, rewrites it in plaintext and drops
/// it from the BCB, removing an emptied BCB.
///
/// RFC 9172 §3.8: a BIB in the same BCB that covers the decrypted block is
/// decrypted and stripped too, a path only a multi-target context reaches.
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

    // An inconsistent bundle may not list the block: nothing to decrypt.
    let Some(op) = opset.operations.get(&block_number) else {
        return Ok(editor);
    };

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

    // Dropping the `Zeroizing` guard is the point: the plaintext goes on the
    // wire.
    let target_payload: Box<[u8]> = core::mem::take(&mut target_payload);

    // RFC 9172 §3.8 and §4.8 forbid a CRC on a BIB or BCB target, and a
    // `Maybe` coverage may be one, so the CRC stays off.
    let mut block = editor
        .update_block_inner(block_number)?
        .with_data(target_payload.into_vec().into());
    if matches!(original_block.bib, block::BibCoverage::None)
        && matches!(original_block.crc_type, crc::CrcType::None)
    {
        block = block.with_crc_type(crc::CrcType::CRC32_CASTAGNOLI);
    }
    editor = block.rebuild();

    // RFC 9172 §3.8: strip any BIB in this BCB that also covers the block.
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
                // Leaving an undecryptable BIB would violate §3.8.
                CoveredBib::DecryptFailed => {
                    return Err((editor, EditorError::CannotDecryptRelatedBib(bib_block_num)));
                }
                CoveredBib::ParseFailed(e) => return Err((editor, e)),
                CoveredBib::Decrypted(plaintext, opset) => (plaintext, opset),
            };

            if bib_opset.operations.contains_key(&block_number) {
                editor = editor
                    .update_block_inner(bib_block_num)?
                    .with_data(plaintext.as_ref().to_vec().into())
                    .rebuild();
                editor = editor.remove_from_bcb_targets(bib_block_num, bcb)?;
                editor = remove_integrity_inner(editor, block_number, bib_block_num)?;
            }
        }
    }

    editor.remove_from_bcb_targets(block_number, bcb)
}

#[derive(Default)]
struct CascadeStaging {
    stage_bib_plaintext: SmallVec<[u64; 4]>,
    reencrypt_bib_nums: SmallVec<[u64; 4]>,
}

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

/// The failure policy is the caller's: `NoKey` is a skip in a bulk delete, an
/// error for delivery.
enum CoveredBib {
    NotCovered,
    DecryptFailed,
    ParseFailed(EditorError),
    Decrypted(zeroize::Zeroizing<Box<[u8]>>, bib::OperationSet),
}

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

/// Re-encrypts a BCB-covered BIB whose plaintext the cascade shrank.
///
/// The AAD inputs are unchanged, so the original scope flags, source and key
/// carry over. The editor must already hold the new plaintext.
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

    // The per-target `Operation` is the template: the AAD inputs are
    // unchanged, so its parameters carry over; `remove_blocks` only
    // re-encrypts a target of this BCB, so the entry exists.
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

    // The staged plaintext never reaches the wire: the plan now ends in
    // ciphertext.
    let editor = editor
        .update_block_inner(bib_block_number)
        .unwrap_or_else(|(_, e)| {
            panic!("update_block on existing BIB {bib_block_number} cannot fail (logic bug): {e}")
        })
        .with_data(ciphertext.into_vec().into())
        .rebuild();

    operations.insert(bib_block_number, new_op);
    let new_bcb_opset = bcb::OperationSet {
        source: bpsec_source,
        operations,
    };
    let editor = editor
        .update_block_inner(bcb_block_number)
        .unwrap_or_else(|(_, e)| {
            panic!("update_block on existing BCB {bcb_block_number} cannot fail (logic bug): {e}")
        })
        .with_data(emit(&new_bcb_opset).0.into())
        .rebuild();

    Ok(editor)
}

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

    // A restored primary CRC changes bytes every operation scoping the
    // primary covers; refused before any edit.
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
