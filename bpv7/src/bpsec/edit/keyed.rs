//! The BPSec editor's reads through encryption, with the `bpsec`
//! feature: the acceptor's removal of a block's encryption, the reading of
//! the encrypted BIBs a removal cascades through, and the resolution of a
//! `Maybe` coverage, each with the editor's key source and plaintext cache.

use alloc::{borrow::Cow, boxed::Box};
use core::mem::take;

use hardy_cbor::decode::parse_exact;
use smallvec::SmallVec;
use zeroize::Zeroizing;

use super::{decode_bcb_opset, encrypted_bibs};
// Aliased `Error`s: the crate's, BPSec's and the editor's collide.
use crate::{
    Error as Bpv7Error, HashMap, HashSet,
    block::{BibCoverage, Type},
    bpsec::{
        Decrypted, Error as BpsecError, bcb, bib,
        key::{KeySet, KeySource},
    },
    editor::{Editor, Error as EditorError},
};

/// The keys an editor without a key source decrypts with: none.
///
/// An operation then reports its own failure, `NoKey` in a supported context.
static NO_KEYS: KeySet = KeySet::EMPTY;

impl<'a> Editor<'a> {
    /// Sets the key source this editor decrypts with: the one source for
    /// every operation that reads through encryption, the
    /// [`BPSecEditor`](crate::bpsec::edit::BPSecEditor) methods and the
    /// resolution of a block's [`Maybe`](BibCoverage::Maybe)
    /// coverage. An operation that meets such a block decrypts the bundle's
    /// encrypted BIBs until one lists it, and checks that one; supplying
    /// keys says the caller may read the bundle as its destination would.
    /// Without a key source, or where an encrypted BIB that may list the
    /// block cannot be decrypted, the operation refuses with
    /// [`MaybeHasBib`](EditorError::MaybeHasBib), and a decrypt it needs fails
    /// with [`NoKey`](BpsecError::NoKey).
    pub fn with_key_source(mut self, key_source: &'a dyn KeySource) -> Self {
        self.key_source = Some(key_source);
        self
    }

    /// Sets the plaintext cache this editor reads before it decrypts: the
    /// blocks an earlier pass over the same bundle decrypted, as a security
    /// acceptor's header pass leaves them, so that no block is decrypted
    /// twice. A block the cache holds is written from it, borrowed into the
    /// edit rather than copied; any other is decrypted with the key source.
    pub fn with_decrypted(mut self, decrypted: &'a Decrypted) -> Self {
        self.decrypted = Some(decrypted);
        self
    }
}

/// The acceptor's removal of a block's encryption
/// ([`BPSecEditor::remove_encryption`](super::BPSecEditor::remove_encryption)).
pub(super) fn remove_encryption<'a>(
    editor: &mut Editor<'a>,
    block_number: u64,
) -> Result<(), EditorError> {
    let (bcb, opset, block_type) = encryption_of(editor, block_number)?;
    let plaintext = plaintext_of(editor, block_number, bcb, &opset)?;

    let mut writes: SmallVec<[PlaintextWrite<'a>; 4]> = SmallVec::new();
    let coupled_bib = if matches!(block_type, Type::BlockIntegrity) {
        Some(CoupledBib {
            block_number,
            bcb,
            bcb_opset: opset,
            opset: parse_bib_opset(plaintext.as_slice())?,
            plaintext,
        })
    } else {
        writes.push(PlaintextWrite {
            block_number,
            bcb,
            plaintext,
        });
        covering_bib(editor, block_number)?
    };

    if let Some(bib) = &coupled_bib {
        bib.opset
            .check_decrypted(bib.block_number, &bib.bcb_opset, &*editor)?;

        for &target in bib.opset.operations.keys() {
            if target == block_number {
                continue;
            }
            let Some((_, Some(target_bcb))) = editor.current_coverage(target) else {
                continue;
            };
            let target_opset = match decode_bcb_opset(editor, target_bcb)? {
                Some(target_opset) if target_opset.operations.contains_key(&target) => target_opset,
                _ => continue,
            };
            writes.push(PlaintextWrite {
                block_number: target,
                bcb: target_bcb,
                plaintext: plaintext_of(editor, target, target_bcb, &target_opset)?,
            });
        }
    }

    // Record the coverage the decryption reveals: the BIB's targets
    // stay under it, and a block read as `Maybe` that no BIB lists is
    // uncovered.
    match &coupled_bib {
        Some(bib) => {
            for &target in bib.opset.operations.keys() {
                editor.set_bib_target(target, bib.block_number);
            }
        }
        None => {
            if matches!(
                editor.current_coverage(block_number),
                Some((BibCoverage::Maybe, _))
            ) {
                editor.clear_bib_target(block_number);
            }
        }
    }
    writes.extend(coupled_bib.map(|bib| PlaintextWrite {
        block_number: bib.block_number,
        bcb: bib.bcb,
        plaintext: bib.plaintext,
    }));

    // Each block keeps its CRC type, the CRC computed over the plaintext as
    // the block is emitted: no security operation changes a target's CRC.
    for PlaintextWrite {
        block_number: n,
        bcb,
        plaintext,
    } in writes
    {
        let mut block = editor.update_block_inner(n)?;
        if let Some(data) = plaintext.into_data() {
            block = block.with_data(data);
        }
        block.rebuild();
        editor.remove_from_bcb_targets(n, bcb)?;
    }
    Ok(())
}

/// The BCB over `block_number` as the staged edits leave it, its decoded
/// OperationSet, and the block's type: what `remove_encryption` checks
/// first. A BCB that cannot be read or does not list the block is an
/// inconsistent bundle.
fn encryption_of(
    editor: &Editor<'_>,
    block_number: u64,
) -> Result<(u64, bcb::OperationSet, Type), EditorError> {
    if block_number == 0 {
        return Err(EditorError::PrimaryBlock);
    }

    let (Some((target_block, _)), Some((_, bcb))) = (
        editor.block(block_number),
        editor.current_coverage(block_number),
    ) else {
        return Err(EditorError::NoSuchBlock(block_number));
    };
    let Some(bcb) = bcb else {
        return Err(EditorError::NotEncrypted);
    };
    let block_type = target_block.block_type;

    match decode_bcb_opset(editor, bcb)? {
        Some(opset) if opset.operations.contains_key(&block_number) => Ok((bcb, opset, block_type)),
        _ => Err(Bpv7Error::Altered.into()),
    }
}

/// A block's plaintext: borrowed from the editor's cache, decrypted here and
/// held zeroizing until the block is written with it, or, for a payload
/// whose data streams past the editor, the caller's stream's.
enum Plaintext<'a> {
    Cached(&'a [u8]),
    Decrypted(Zeroizing<Box<[u8]>>),
    Streamed,
}

impl<'a> Plaintext<'a> {
    /// Returns a BIB's plaintext.
    ///
    /// A BIB's plaintext is always resident: only the payload streams, and
    /// it is never a BIB.
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Cached(plaintext) => plaintext,
            Self::Decrypted(plaintext) => plaintext,
            Self::Streamed => unreachable!("a streamed payload is never a BIB"),
        }
    }

    /// The block's new data, or `None` for a streamed payload, whose data
    /// the caller supplies as it streams. The plaintext is moved out of its
    /// guard here: removing the encryption puts it in the bundle.
    fn into_data(self) -> Option<Cow<'a, [u8]>> {
        match self {
            Self::Cached(plaintext) => Some(Cow::Borrowed(plaintext)),
            Self::Decrypted(mut plaintext) => Some(Cow::Owned(take(&mut *plaintext).into_vec())),
            Self::Streamed => None,
        }
    }
}

/// A block the removal writes in plaintext and the BCB it leaves.
struct PlaintextWrite<'a> {
    block_number: u64,
    bcb: u64,
    plaintext: Plaintext<'a>,
}

/// The encrypted BIB a removal is coupled to, decrypted.
struct CoupledBib<'a> {
    block_number: u64,
    bcb: u64,
    bcb_opset: bcb::OperationSet,
    plaintext: Plaintext<'a>,
    opset: bib::OperationSet,
}

/// The cascade's findings on the BCB-encrypted BIBs it might touch: the
/// targets whose coverage its reads resolved, the BIBs that stayed opaque,
/// and the BIBs it read and staged in plaintext.
pub(super) struct EncryptedBibs<'a> {
    pub(super) resolved_targets: HashSet<u64>,
    pub(super) undecrypted: SmallVec<[u64; 4]>,
    staged: SmallVec<[u64; 4]>,
    plaintexts: HashMap<u64, Plaintext<'a>>,
}

impl<'a> EncryptedBibs<'a> {
    /// Stages the plaintext of the BIBs the cascade edits into the editor's
    /// templates, so the cascade reads plaintext instead of failing on
    /// ciphertext.
    pub(super) fn stage(self, editor: &mut Editor<'a>) -> Result<(), EditorError> {
        let EncryptedBibs {
            staged,
            mut plaintexts,
            ..
        } = self;
        for bib_num in staged {
            let data = plaintexts
                .remove(&bib_num)
                .expect("staged BIB must be in plaintexts")
                .into_data()
                .expect("a BIB is resident, so its plaintext is data");
            editor
                .update_block_inner(bib_num)?
                .with_data(data)
                .rebuild();
        }
        Ok(())
    }
}

/// Reads each BCB-encrypted BIB the cascade might touch, from the editor's
/// plaintext cache or decrypted with its key source, checks what the
/// decrypt reveals, and stages in plaintext those a removal in `to_remove`
/// edits, or refuses.
pub(super) fn stage_encrypted_bibs<'a>(
    editor: &mut Editor<'a>,
    to_remove: &HashSet<u64>,
) -> Result<EncryptedBibs<'a>, EditorError> {
    let mut learnt = EncryptedBibs {
        resolved_targets: HashSet::new(),
        undecrypted: SmallVec::new(),
        staged: SmallVec::new(),
        plaintexts: HashMap::new(),
    };
    for (bib_num, bcb_num) in encrypted_bibs(editor) {
        let Some(bcb_opset) = decode_bcb_opset(editor, bcb_num)? else {
            continue;
        };

        let (plaintext, bib_opset) = match read_covered_bib(editor, &bcb_opset, bib_num, bcb_num) {
            CoveredBib::NotCovered => continue,
            // A BIB that cannot be decrypted stays encrypted: removed
            // wholesale if `to_remove` names it (RFC 9172 §5.1.1), else a
            // requested target it may cover is refused.
            CoveredBib::DecryptFailed => {
                learnt.undecrypted.push(bib_num);
                continue;
            }
            CoveredBib::ParseFailed(e) => return Err(e),
            CoveredBib::Decrypted(plaintext, opset) => (plaintext, opset),
        };
        // `bib_opset` is checked here, as the cascade is what decrypted it.
        bib_opset.check_decrypted(bib_num, &bcb_opset, &*editor)?;
        learnt
            .resolved_targets
            .extend(bib_opset.operations.keys().copied());

        let dead_count = bib_opset
            .operations
            .keys()
            .filter(|t| to_remove.contains(*t))
            .count();
        if dead_count == 0 {
            continue;
        }

        if dead_count < bib_opset.operations.len() && !to_remove.contains(&bib_num) {
            // A partial shrink would rewrite the BIB's ciphertext, which
            // is its BCB's security source's to write.
            let block = *bib_opset
                .operations
                .keys()
                .find(|t| to_remove.contains(*t))
                .expect("a dead target is requested");
            return Err(EditorError::ShrinksEncryptedBib {
                block,
                bib: bib_num,
            });
        }
        // Only the dead targets' coverage resolves to this BIB, so that the
        // cascade can strip them from it; the survivors keep `Maybe`, as a
        // keyless reader still sees them.
        for &target in bib_opset.operations.keys() {
            if to_remove.contains(&target) {
                editor.set_bib_target(target, bib_num);
            }
        }
        learnt.staged.push(bib_num);
        learnt.plaintexts.insert(bib_num, plaintext);
    }
    Ok(learnt)
}

/// Resolves a `Maybe` coverage of `block_number` with the editor's key
/// source and plaintext cache: the encrypted BIB that lists the block,
/// checked once decrypted, or none. It stays `Maybe` while an encrypted BIB
/// that may list the block cannot be read; one read but malformed, or
/// failing its checks, is the bundle's fault, and the error.
pub(crate) fn resolve_maybe(
    editor: &mut Editor<'_>,
    block_number: u64,
) -> Result<BibCoverage, EditorError> {
    match covering_bib(editor, block_number) {
        Ok(Some(bib)) => {
            bib.opset
                .check_decrypted(bib.block_number, &bib.bcb_opset, &*editor)?;
            for &target in bib.opset.operations.keys() {
                editor.set_bib_target(target, bib.block_number);
            }
            Ok(BibCoverage::Some(bib.block_number))
        }
        Ok(None) => {
            editor.clear_bib_target(block_number);
            Ok(BibCoverage::None)
        }
        Err(EditorError::Bpsec(
            BpsecError::NoKey
            | BpsecError::DecryptionFailed
            | BpsecError::UnrecognisedContext(_)
            | BpsecError::UnsupportedOperation,
        )) => Ok(BibCoverage::Maybe),
        Err(e) => Err(e),
    }
}

/// The encrypted BIB over `block_number`, read, or `None` when none covers
/// it. Coverage that reads `Maybe` is resolved by reading the bundle's
/// encrypted BIBs in turn until one lists the block; one that cannot be
/// decrypted or read leaves the answer open, and its error is returned if no
/// other BIB lists the block.
fn covering_bib<'a>(
    editor: &Editor<'a>,
    block_number: u64,
) -> Result<Option<CoupledBib<'a>>, EditorError> {
    let candidates: SmallVec<[u64; 4]> = match editor.current_coverage(block_number) {
        Some((BibCoverage::Some(bib), _)) => SmallVec::from_slice(&[bib]),
        Some((BibCoverage::Maybe, _)) => editor
            .block_numbers()
            .filter(|&n| {
                editor
                    .block(n)
                    .is_some_and(|(b, _)| matches!(b.block_type, Type::BlockIntegrity))
            })
            .collect(),
        _ => return Ok(None),
    };

    let mut unread = None;
    for bib in candidates {
        let Some((_, Some(bcb))) = editor.current_coverage(bib) else {
            continue;
        };
        let bcb_opset = match decode_bcb_opset(editor, bcb)? {
            Some(bcb_opset) if bcb_opset.operations.contains_key(&bib) => bcb_opset,
            _ => continue,
        };
        let read = plaintext_of(editor, bib, bcb, &bcb_opset).and_then(|plaintext| {
            parse_bib_opset(plaintext.as_slice()).map(|opset| (plaintext, opset))
        });
        match read {
            Ok((plaintext, opset)) if opset.operations.contains_key(&block_number) => {
                return Ok(Some(CoupledBib {
                    block_number: bib,
                    bcb,
                    bcb_opset,
                    plaintext,
                    opset,
                }));
            }
            Ok(_) => {}
            Err(e) => {
                unread.get_or_insert(e);
            }
        }
    }
    unread.map_or(Ok(None), Err)
}

/// A BCB target's plaintext: the caller's stream, for a payload declared to
/// stream past the editor; the editor's cache's, where it holds the block;
/// else a decrypt with the editor's key source, or with no keys where none
/// is set, under the operation `bcb_opset` holds for it.
fn plaintext_of<'a>(
    editor: &Editor<'a>,
    block_number: u64,
    bcb: u64,
    bcb_opset: &bcb::OperationSet,
) -> Result<Plaintext<'a>, EditorError> {
    if block_number == 1 && editor.streamed_payload().is_some() {
        return Ok(Plaintext::Streamed);
    }
    if let Some(plaintext) = editor
        .decrypted
        .and_then(|cache| cache.plaintext.get(&block_number))
    {
        return Ok(Plaintext::Cached(plaintext));
    }
    let key_source = editor.key_source.unwrap_or(&NO_KEYS);
    let op = bcb_opset
        .operations
        .get(&block_number)
        .expect("the BCB's OperationSet lists the block it covers");
    op.decrypt(
        key_source,
        bcb::OperationArgs {
            source: &bcb_opset.source,
            target: block_number,
            security_block: bcb,
            blocks: editor,
        },
    )
    .map(Plaintext::Decrypted)
    .map_err(Into::into)
}

/// Outcome of reading a BCB-covered BIB's OperationSet.
/// The failure policy is left to the caller: `NoKey` is a soft skip during
/// a bulk delete but a hard error when decrypting a block for delivery.
enum CoveredBib<'a> {
    /// The BCB OperationSet has no entry for this BIB — nothing to do.
    NotCovered,
    /// No plaintext: decryption failed (NoKey or DecryptionFailed).
    DecryptFailed,
    /// Decryption succeeded but the plaintext is not a valid BIB OpSet.
    ParseFailed(EditorError),
    /// Decryption and parse succeeded — the plaintext and its OperationSet.
    Decrypted(Plaintext<'a>, bib::OperationSet),
}

/// Reads a BCB-covered BIB body, from the editor's cache or decrypted with
/// its key source under the per-target `Operation` already decoded into
/// `bcb_opset`, and parses its OperationSet.
fn read_covered_bib<'a>(
    editor: &Editor<'a>,
    bcb_opset: &bcb::OperationSet,
    bib_num: u64,
    bcb_num: u64,
) -> CoveredBib<'a> {
    if !bcb_opset.operations.contains_key(&bib_num) {
        return CoveredBib::NotCovered;
    }
    let Ok(plaintext) = plaintext_of(editor, bib_num, bcb_num, bcb_opset) else {
        return CoveredBib::DecryptFailed;
    };
    match parse_bib_opset(plaintext.as_slice()) {
        Ok(opset) => CoveredBib::Decrypted(plaintext, opset),
        Err(e) => CoveredBib::ParseFailed(e),
    }
}

/// Parses a decrypted BIB's OperationSet.
fn parse_bib_opset(plaintext: &[u8]) -> Result<bib::OperationSet, EditorError> {
    parse_exact::<bib::OperationSet>(plaintext).map_err(|e| {
        Bpv7Error::InvalidField {
            field: "BIB Abstract Syntax Block",
            source: Box::new(e.into()),
        }
        .into()
    })
}
