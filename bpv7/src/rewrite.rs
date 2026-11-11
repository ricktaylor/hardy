/*!
Applies queued rewrites (block removals and non-canonical re-emits) to a
structurally-parsed bundle, returning a fresh [`Bundle`]
and the chunk plan describing the new wire bytes.

*/
#![cfg_attr(
    feature = "bpsec",
    doc = "This is the apply step that consumers reach for after composing the parser's \
           classification and the keyed check in [`bpsec::checks`](crate::bpsec::checks) to decide \
           *what* to rewrite."
)]
/*!
The heavy lifting (the BPSec cascade through
BCB-encrypted BIBs) lives in [`crate::editor`] / `bpsec::edit`.
*/

use alloc::vec::Vec;

use crate::{
    Bundle, HashMap, HashSet,
    bpsec::edit::BPSecEditor,
    editor::{Chunk, Editor, Error},
};

/// Applies queued rewrites through `editor`. Bulk-removes via
/// [`BPSecEditor::remove_blocks`] (which handles cascading
/// through BCB-encrypted BIBs internally, with the editor's key source and
/// plaintext cache), then applies non-canonical re-emits.
///
/// Returns `Some((new_bundle, chunks))` when at least one block was
/// removed or re-emitted; returns `None` when the bundle holds none of the
/// requested blocks and there are no re-emits — caller can return `Valid`
/// instead of `Rewritten`.
///
/// Caller is responsible for the "nothing to do" short-circuit on
/// empty `to_update` + empty `to_remove`: don't call this in that case.
///
/// # Errors
///
/// The removal cascade's: a BCB-encrypted BIB it decrypts that does not
/// parse or fails its checks, or one whose targets it must strip but
/// cannot read, and its refusal of a request it cannot honour whole without
/// encrypting a BIB again or orphaning a block an unreadable BIB may list
/// ([`BPSecEditor::remove_blocks`]).
///
/// [`MissingBundleAge`](Error::MissingBundleAge) when `to_remove` names the
/// Bundle Age block of a bundle without a creation time, which RFC 9171
/// §4.4.2 requires: a target that failed to decrypt (RFC 9172 §5.1.1) can
/// be that block, and the bundle cannot then be kept.
///
/// # Panics
///
/// Panics if `to_update` names a block the bundle does not hold, or if
/// `editor` arrives with an edit its rebuild refuses other than with
/// `MissingBundleAge`: an update staged without data, or a block carrying
/// `report_on_failure` that the final primary forbids.
#[allow(clippy::result_large_err)]
pub fn apply_rewrites(
    mut editor: Editor<'_>,
    to_update: HashMap<u64, Vec<u8>>,
    to_remove: HashSet<u64>,
) -> Result<Option<(Bundle, Vec<Chunk>)>, Error> {
    let removed_any = if to_remove.is_empty() {
        false
    } else {
        let (ed, removed) = editor.remove_blocks(&to_remove).map_err(|(_, e)| e)?;
        editor = ed;
        !removed.is_empty()
    };

    if !removed_any && to_update.is_empty() {
        return Ok(None);
    }

    for (block_number, payload) in to_update {
        editor = editor
            .update_block_inner(block_number)
            .map_err(|(_, e)| e)
            .expect("to_update names blocks the bundle holds")
            .with_data(payload.into())
            .rebuild();
    }

    let (new_bundle, chunks) = match editor.rebuild_bundle() {
        Err(Error::MissingBundleAge) => return Err(Error::MissingBundleAge),
        rebuilt => rebuilt.expect("the editor rebuilds the bundle it assembled"),
    };
    Ok(Some((new_bundle, chunks)))
}
