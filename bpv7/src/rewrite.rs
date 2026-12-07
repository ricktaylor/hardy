//! Applies queued block removals and re-emits to a parsed bundle.

use alloc::vec::Vec;

use crate::{
    Bundle, Error, HashMap, HashSet,
    bpsec::{self, edit::BPSecEditor},
    editor::{Chunk, Editor},
};
/// Applies the queued rewrites: removals through
/// [`BPSecEditor::remove_blocks`], then the non-canonical re-emits.
///
/// `None` when nothing changed, as when the cascade pulled every target back.
///
/// The bundle's operation sets must already be validated, as by
/// [`crate::checks::verify`]: the editor re-parses and re-decrypts only what
/// that accepted, so an editor error here is a logic bug and panics.
#[allow(clippy::result_large_err)]
pub fn apply_rewrites<'a>(
    data: &'a [u8],
    bundle: &'a Bundle,
    key_source: &dyn bpsec::key::KeySource,
    to_update: HashMap<u64, Vec<u8>>,
    to_remove: HashSet<u64>,
) -> Result<Option<(Bundle, Vec<Chunk>)>, Error> {
    let mut editor = Editor::new(bundle, data);

    let removed_any = if to_remove.is_empty() {
        false
    } else {
        // Unreachable on a validated bundle: the cascade re-parses only
        // accepted operation sets.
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

    // `to_update` names only existing blocks, so `update_block` cannot fail.
    for (block_number, payload) in to_update {
        editor = editor
            .update_block_inner(block_number)
            .unwrap_or_else(|(_, e)| {
                panic!("update_block on an existing block cannot fail (logic bug): {e}")
            })
            .with_data(payload.into())
            .rebuild();
    }

    // Re-serialising a bundle the editor just assembled cannot fail.
    let (new_bundle, chunks) = editor
        .rebuild_bundle()
        .unwrap_or_else(|e| panic!("rebuild of a validated bundle cannot fail (logic bug): {e}"));
    Ok(Some((new_bundle, chunks)))
}
