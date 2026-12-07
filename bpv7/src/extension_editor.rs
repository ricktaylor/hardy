//! Scoped extension-block editing: [`ExtensionEditor`] inserts, replaces and
//! removes extension blocks only, refusing the primary and payload blocks,
//! security blocks and any block under BPSec coverage; an edit the parser
//! or a receiver's decoders would reject is refused at call time.

use alloc::{borrow::Cow, boxed::Box, vec::Vec};

use hardy_cbor::decode::parse_exact;
use thiserror::Error;

// Aliased `Error`s: this module's own `Error` is the refusal enum below.
use crate::{
    Error as Bpv7Error,
    block::{BibCoverage, Flags, Type},
    bundle::Bundle,
    bundle_age::BundleAge,
    crc::{CrcType, Error as CrcError},
    editor::{Chunk, Editor, Error as EditorError},
    eid::Eid,
    hop_info::HopInfo,
};

/// Errors from scoped editing, each naming the reason for its refusal.
#[derive(Debug, Error)]
pub enum Error {
    /// The type is outside the extension scope: primary, payload, BIB or BCB.
    #[error("an ExtensionEditor cannot edit {0:?} blocks")]
    ReservedType(Type),

    /// The operation targets the primary (0) or payload (1) block.
    #[error("an ExtensionEditor cannot edit block {0}")]
    ReservedBlock(u64),

    /// The target is not one of the bundle's blocks.
    #[error("no such block number {0}")]
    NoSuchBlock(u64),

    /// The target is, or may be, under BPSec coverage.
    #[error("block {0} is under BPSec coverage and cannot be edited")]
    Covered(u64),

    /// The edit would make a bundle the parser rejects, carrying the parser's
    /// error.
    #[error(transparent)]
    Invalid(#[from] Bpv7Error),

    /// Previous Node, Bundle Age or Hop Count data that does not decode as
    /// its type.
    #[error("{block_type:?} block data does not decode")]
    UndecodableBody {
        /// The well-known type the data was checked as.
        block_type: Type,
        /// The type's decode error, boxed to keep every `Result` small.
        #[source]
        source: Box<Bpv7Error>,
    },

    /// A structural failure from the underlying editor.
    #[error(transparent)]
    Editor(#[from] EditorError),
}

pub type Result<T> = core::result::Result<T, Error>;

/// Edits are in memory until [`finish`](Self::finish).
pub struct ExtensionEditor<'a> {
    /// `None` only transiently inside an operation.
    editor: Option<Editor<'a>>,
    edited: bool,
    /// Fixed at construction, as the primary block is out of scope.
    report_on_failure_forbidden: bool,
}

impl<'a> ExtensionEditor<'a> {
    pub fn new(original: &'a Bundle, source_data: &'a [u8]) -> Self {
        Self {
            editor: Some(Editor::new(original, source_data)),
            edited: false,
            report_on_failure_forbidden: original.primary.forbids_report_on_failure(),
        }
    }

    /// Inserts a new extension block, returning its block number.
    ///
    /// # Errors
    ///
    /// [`Error::ReservedType`] for a primary, payload, BIB or BCB type;
    /// [`Error::Invalid`] for a `report_on_failure` flag the bundle forbids
    /// or an unrecognised CRC type; [`Error::UndecodableBody`] for well-known
    /// data that does not decode; [`Error::Editor`] for a second instance of
    /// a singleton type or exhausted block numbers.
    pub fn insert(
        &mut self,
        block_type: Type,
        flags: Flags,
        crc_type: CrcType,
        data: Box<[u8]>,
    ) -> Result<u64> {
        // Canonicalized so an alias of a reserved code or of the forbidden flag
        // is refused as what it encodes.
        let block_type = block_type.canonicalize();
        let flags = flags.canonicalize();
        if matches!(
            block_type,
            Type::Primary | Type::Payload | Type::BlockIntegrity | Type::BlockSecurity
        ) {
            return Err(Error::ReservedType(block_type));
        }
        if flags.report_on_failure && self.report_on_failure_forbidden {
            return Err(Bpv7Error::InvalidFlags.into());
        }
        if let CrcType::Unrecognised(code) = crc_type {
            return Err(Bpv7Error::InvalidCrc(CrcError::InvalidType(code)).into());
        }
        check_body(block_type, &data)?;

        let editor = self
            .editor
            .take()
            .expect("the editor is present between operations");
        match editor.push_block(block_type) {
            Ok(builder) => {
                let block_number = builder.block_number();
                self.editor = Some(
                    builder
                        .with_flags(flags)
                        .with_crc_type(crc_type)
                        .with_data(Cow::Owned(data.into_vec()))
                        .rebuild(),
                );
                self.edited = true;
                Ok(block_number)
            }
            Err((editor, e)) => {
                self.editor = Some(editor);
                Err(e.into())
            }
        }
    }

    /// Replaces an extension block's data, keeping its flags and CRC type.
    ///
    /// # Errors
    ///
    /// [`Error::ReservedBlock`], [`Error::NoSuchBlock`],
    /// [`Error::ReservedType`] or [`Error::Covered`] for a target outside the
    /// scope; [`Error::UndecodableBody`] for well-known data that does not
    /// decode.
    pub fn replace(&mut self, block_number: u64, data: Box<[u8]>) -> Result<()> {
        let block_type = self.check_target(block_number)?;
        check_body(block_type, &data)?;

        let editor = self
            .editor
            .take()
            .expect("the editor is present between operations");
        match editor.update_block(block_number) {
            Ok(builder) => {
                self.editor = Some(builder.with_data(Cow::Owned(data.into_vec())).rebuild());
                self.edited = true;
                Ok(())
            }
            Err((editor, e)) => {
                self.editor = Some(editor);
                Err(e.into())
            }
        }
    }

    /// # Errors
    ///
    /// [`Error::ReservedBlock`], [`Error::NoSuchBlock`],
    /// [`Error::ReservedType`] or [`Error::Covered`] for a target outside the
    /// scope.
    pub fn remove(&mut self, block_number: u64) -> Result<()> {
        self.check_target(block_number)?;

        let editor = self
            .editor
            .take()
            .expect("the editor is present between operations");
        match editor.remove_block(block_number) {
            Ok(editor) => {
                self.editor = Some(editor);
                self.edited = true;
                Ok(())
            }
            Err((editor, e)) => {
                self.editor = Some(editor);
                Err(e.into())
            }
        }
    }

    /// Judged against the editor's current view, so an inserted block is a
    /// valid target and a removed one is not.
    fn check_target(&self, block_number: u64) -> Result<Type> {
        if block_number <= 1 {
            return Err(Error::ReservedBlock(block_number));
        }
        let editor = self
            .editor
            .as_ref()
            .expect("the editor is present between operations");
        let Some((block, _)) = editor.block(block_number) else {
            return Err(Error::NoSuchBlock(block_number));
        };
        if matches!(block.block_type, Type::BlockIntegrity | Type::BlockSecurity) {
            return Err(Error::ReservedType(block.block_type));
        }
        // `Maybe` refuses: coverage cannot be proven absent.
        if !matches!(block.bib, BibCoverage::None) || block.bcb.is_some() {
            return Err(Error::Covered(block_number));
        }
        Ok(block.block_type)
    }

    /// Returns `true` if an operation has been applied since construction.
    pub fn is_modified(&self) -> bool {
        self.edited
    }

    /// Materialises the edits: `None` when nothing was edited, else the
    /// rebuilt bundle and the chunks of its wire form.
    pub fn finish(self) -> Result<Option<(Bundle, Vec<Chunk>)>> {
        if !self.edited {
            return Ok(None);
        }
        self.editor
            .expect("the editor is present between operations")
            .rebuild_bundle()
            .map(Some)
            .map_err(Error::Editor)
    }
}

/// The parser never looks inside these bodies, so a malformed one would
/// otherwise ship.
fn check_body(block_type: Type, data: &[u8]) -> Result<()> {
    let decoded = match block_type {
        Type::PreviousNode => parse_exact::<Eid>(data).map(drop).map_err(Bpv7Error::from),
        Type::BundleAge => parse_exact::<BundleAge>(data).map(drop),
        Type::HopCount => parse_exact::<HopInfo>(data).map(drop),
        _ => Ok(()),
    };
    decoded.map_err(|source| Error::UndecodableBody {
        block_type,
        source: Box::new(source),
    })
}
