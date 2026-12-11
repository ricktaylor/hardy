/*!
Applies queued rewrites (block removals and non-canonical re-emits) to a
structurally-parsed bundle, returning a fresh [`Bundle`]
and the chunk plan describing the new wire bytes.

This is the apply step that consumers reach for after composing the
classification / decrypt / verify primitives in [`crate::checks`] to decide
*what* to rewrite. The heavy lifting (the BPSec cascade through
BCB-encrypted BIBs) lives in [`crate::editor`] / `bpsec::edit`.
*/

use alloc::vec::Vec;

use crate::{
    Bundle, Error, HashMap, HashSet,
    bpsec::{self, edit::BPSecEditor},
    editor::{Chunk, Editor, Error as EditorError},
};
/// Apply queued rewrites. Bulk-removes via
/// [`BPSecEditor::remove_blocks`] (which handles cascading
/// through BCB-encrypted BIBs internally), then applies non-canonical
/// re-emits.
///
/// Returns `Some((new_bundle, chunks))` when at least one block was
/// removed or re-emitted; returns `None` when the cascade silently
/// pulled all requested targets back (no Encrypt key) and there were
/// no re-emits — caller can return `Valid` instead of `Rewritten`.
///
/// Caller is responsible for the "nothing to do" short-circuit on
/// empty `to_update` + empty `to_remove`: don't call this in that case.
///
/// **Precondition:** the bundle's BCB/BIB OperationSets must already have
/// been validated — every in-tree caller runs [`crate::checks::verify`]
/// first, which parses and accepts those OperationSets and decrypts every
/// covered BIB. The editor operations below only re-parse those same
/// (already-accepted) OperationSets and re-decrypt those same BIBs with the
/// same `key_source`, so on a validated bundle they cannot fail. Apart from
/// the refusal under Errors, an editor error here is an unreachable
/// invariant violation (a logic bug), and is surfaced as a panic carrying
/// the underlying error rather than a recoverable `Err`.
///
/// # Errors
///
/// [`MissingBundleAge`](Error::MissingBundleAge) when `to_remove` names the
/// Bundle Age block of a bundle without a creation time, which RFC 9171
/// §4.4.2 requires: a target that failed to decrypt (RFC 9172 §5.1.1) can
/// be that block, and the bundle cannot then be kept.
#[allow(clippy::result_large_err)]
pub fn apply_rewrites<'a>(
    data: &'a [u8],
    bundle: &'a Bundle,
    key_source: &dyn bpsec::key::KeySource,
    to_update: HashMap<u64, Vec<u8>>,
    to_remove: HashSet<u64>,
) -> Result<Option<(Bundle, Vec<Chunk>)>, Error> {
    let mut editor = Editor::new(bundle, data);

    // Bulk-remove with full BPSec cascade. Lenient: any covered BIB that
    // would be partially shrunk without an available Encrypt key has its
    // targets silently retained.
    let removed_any = if to_remove.is_empty() {
        false
    } else {
        // Unreachable on a validated bundle (see precondition): the cascade
        // only re-parses already-accepted OperationSets and re-decrypts BIBs
        // `checks::verify` already decrypted, so an error is a logic bug.
        let (ed, removed) = editor
            .remove_blocks(to_remove, key_source)
            .unwrap_or_else(|(_, e)| {
                panic!("remove_blocks on a validated bundle cannot fail (logic bug): {e}")
            });
        editor = ed;
        !removed.is_empty()
    };

    if !removed_any && to_update.is_empty() {
        return Ok(None);
    }

    // Non-canonical re-emits. `block_number` comes from `to_update`, which
    // only names existing blocks, so `update_block` cannot fail here.
    for (block_number, payload) in to_update {
        editor = editor
            .update_block_inner(block_number)
            .unwrap_or_else(|(_, e)| {
                panic!("update_block on an existing block cannot fail (logic bug): {e}")
            })
            .with_data(payload.into())
            .rebuild();
    }

    let (new_bundle, chunks) = match editor.rebuild_bundle() {
        Ok(rebuilt) => rebuilt,
        Err(EditorError::MissingBundleAge) => return Err(Error::MissingBundleAge),
        Err(e) => panic!("rebuild of a validated bundle cannot fail (logic bug): {e}"),
    };
    Ok(Some((new_bundle, chunks)))
}
