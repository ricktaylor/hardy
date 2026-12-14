use alloc::boxed::Box;
use core::marker::PhantomData;

use hardy_cbor::encode::emit;
use thiserror::Error;

#[cfg(feature = "rfc9173")]
use crate::bpsec::rfc9173;
use crate::{
    HashMap, block,
    bpsec::{self, bcb},
    bundle, crc,
    editor::{self, Chunk, Editor},
    eid,
};
/// Errors that can occur during bundle encryption.
#[derive(Debug, Error)]
pub enum Error {
    /// The target block number is not a valid encryption target (e.g., it is a BPSec block).
    #[error("Invalid block target {0}, BCB block")]
    InvalidTarget(u64),

    /// The target block is already encrypted by another BCB.
    #[error("Block target {0} is already the target of a BCB")]
    AlreadyEncrypted(u64),

    /// The BIB over the target, named here, also signs the primary block.
    /// Encrypting the target encrypts that BIB and every block it covers
    /// (RFC 9172 §3.9), and a BCB cannot target the primary block.
    #[error("BIB {0} over the target also covers the primary block, which a BCB cannot target")]
    BibCoversPrimary(u64),

    /// Encryption of fragmented bundles is not supported (RFC 9172 Section 5).
    #[error("Bundle is a fragment")]
    FragmentedBundle,

    /// An error occurred while editing the bundle.
    #[error(transparent)]
    Editor(#[from] editor::Error),
}

impl From<crate::Error> for Error {
    fn from(e: crate::Error) -> Self {
        Error::Editor(e.into())
    }
}

impl From<bpsec::Error> for Error {
    fn from(e: bpsec::Error) -> Self {
        Error::Editor(e.into())
    }
}

/// Encryption security context to apply when creating a BCB, with its key.
#[allow(clippy::upper_case_acronyms)]
#[allow(non_camel_case_types)]
#[derive(Clone)]
pub enum Context<'k> {
    /// BCB-AES-GCM (RFC 9173 Section 4).
    #[cfg(feature = "rfc9173")]
    AES_GCM(rfc9173::BcbAesGcm<'k>),

    /// Placeholder for future context types
    #[doc(hidden)]
    __Reserved(PhantomData<&'k ()>),
}

impl Context<'_> {
    // Reachable with `Context::__Reserved`, or when no security context
    // feature is enabled: an unsupported context is a typed error rather
    // than a panic.
    fn check(&self) -> Result<(), bpsec::Error> {
        match self {
            #[cfg(feature = "rfc9173")]
            Self::AES_GCM(context) => context.check(),
            Self::__Reserved(_) => Err(bpsec::Error::UnsupportedOperation),
        }
    }

    fn encrypt(
        &self,
        args: bcb::OperationArgs,
    ) -> Result<(bcb::Operation, Box<[u8]>), bpsec::Error> {
        match self {
            #[cfg(feature = "rfc9173")]
            Self::AES_GCM(context) => context
                .encrypt(args)
                .map(|(operation, data)| (bcb::Operation::AES_GCM(operation), data)),
            Self::__Reserved(_) => {
                let _ = args;
                Err(bpsec::Error::UnsupportedOperation)
            }
        }
    }
}

struct BlockTemplate<'a> {
    context: Context<'a>,
    source: eid::Eid,
}

/// Accumulates BCB encryption operations and rebuilds the bundle with encrypted blocks.
pub struct Encryptor<'a> {
    original: &'a bundle::Bundle,
    source_data: &'a [u8],
    templates: HashMap<u64, BlockTemplate<'a>>,
}

impl<'a> Encryptor<'a> {
    /// Creates a new encryptor for the given parsed bundle and its raw wire bytes.
    pub fn new(original: &'a bundle::Bundle, source_data: &'a [u8]) -> Self {
        Self {
            original,
            source_data,
            templates: HashMap::new(),
        }
    }

    /// Encrypt a block in the bundle.
    ///
    /// A BIB over the target is encrypted with it, as RFC 9172 §3.9
    /// requires, together with every other block that BIB covers, each under
    /// its own BCB. The BIB is never split: moved results survive only where
    /// its scope leaves out the security header, and would then have to keep
    /// their original source, which RFC 9172 §3.6 does not let the new BIB
    /// name.
    ///
    /// Every target gets its own BCB: BCB-AES-GCM carries one IV, and under
    /// key wrap one content-encryption key, per BCB (RFC 9173 §4.3).
    ///
    /// # Errors
    ///
    /// Among the target checks, [`Error::BibCoversPrimary`] when the BIB
    /// over the target also covers the primary block, which no BCB can
    /// target, and the context's refusal of its key, as
    /// [`bpsec::Error::InvalidKey`] or, for a variant it does not implement,
    /// [`bpsec::Error::UnsupportedOperation`].
    pub fn encrypt_block(
        &mut self,
        block_number: u64,
        context: Context<'a>,
        source: eid::Eid,
    ) -> Result<(), Error> {
        if self.original.primary.flags.is_fragment {
            return Err(Error::FragmentedBundle);
        }

        context.check()?;

        if block_number == 0 {
            return Err(Error::InvalidTarget(block_number));
        }

        let Some(block) = self.original.blocks.get(&block_number) else {
            return Err(editor::Error::NoSuchBlock(block_number).into());
        };

        if block.bcb.is_some() {
            return Err(Error::AlreadyEncrypted(block_number));
        }

        if let block::Type::BlockIntegrity | block::Type::BlockSecurity = block.block_type {
            return Err(Error::InvalidTarget(block_number));
        }

        // RFC 9172 §3.9: a BCB over a block a BIB covers must encrypt the
        // BIB too, and every other target of it rather than split it, as
        // moved results would keep a source §3.6 does not let a new BIB name.
        match block.bib {
            block::BibCoverage::Maybe => {
                return Err(editor::Error::MaybeHasBib(block_number).into());
            }
            block::BibCoverage::Some(bib_block) => {
                let Some(bib) = self.original.blocks.get(&bib_block) else {
                    return Err(crate::Error::Altered.into());
                };

                // `source_data` is the full in-memory bundle being edited.
                let opset = match bib.extract::<bpsec::bib::OperationSet>(self.source_data) {
                    Ok(Some(opset)) => opset,
                    Ok(None) => {
                        return Err(crate::Error::Altered.into());
                    }
                    Err(e) => {
                        return Err(crate::Error::InvalidField {
                            field: "BIB Abstract Syntax Block",
                            source: e.into(),
                        }
                        .into());
                    }
                };

                if opset.operations.contains_key(&0) {
                    return Err(Error::BibCoversPrimary(bib_block));
                }

                // Encrypt all the BIB targets
                for target in opset.operations.keys() {
                    if *target != block_number {
                        self.templates.insert(
                            *target,
                            BlockTemplate {
                                context: context.clone(),
                                source: source.clone(),
                            },
                        );
                    }
                }

                // Encrypt the BIB itself
                self.templates.insert(
                    bib_block,
                    BlockTemplate {
                        context: context.clone(),
                        source: source.clone(),
                    },
                );
            }
            block::BibCoverage::None => {}
        }

        self.templates
            .insert(block_number, BlockTemplate { context, source });
        Ok(())
    }

    /// Applies all queued encryption operations and rebuilds the bundle as raw bytes.
    pub fn rebuild(self) -> Result<Box<[u8]>, Error> {
        let source_data = self.source_data;
        self.rebuild_editor()?
            .rebuild()
            .map(|c| Chunk::flatten(c, source_data))
            .map_err(Error::from)
    }

    /// Applies all queued encryption operations and rebuilds the bundle,
    /// returning both the updated `Bundle` and the serialized data.
    pub fn rebuild_bundle(self) -> Result<(bundle::Bundle, Box<[u8]>), Error> {
        let source_data = self.source_data;
        self.rebuild_editor()?
            .rebuild_bundle()
            .map(|(b, c)| (b, Chunk::flatten(c, source_data)))
            .map_err(Error::from)
    }

    fn rebuild_editor(self) -> Result<Editor<'a>, Error> {
        if self.templates.is_empty() {
            return Ok(Editor::new(self.original, self.source_data));
        }

        let mut editor = Editor::new(self.original, self.source_data);

        // Every target keeps its CRC type, computed over the ciphertext as the
        // block is emitted: no security operation changes a target's CRC, and
        // the CRC is outside the additional authenticated data (RFC 9173 §4.7).
        for (target, template) in self.templates {
            // Reserve a block number for the BCB block
            let b = editor
                .alloc_block(block::Type::BlockSecurity)?
                .with_crc_type(crc::CrcType::None)
                .with_flags(block::Flags {
                    must_replicate: true,
                    ..Default::default()
                });

            let security_block = b.block_number();
            b.rebuild();

            let (operation, data) = template.context.encrypt(bcb::OperationArgs {
                source: &template.source,
                target,
                security_block,
                blocks: &editor,
            })?;

            // Rewrite the target block
            editor
                .update_block_inner(target)?
                .with_data(data.into_vec().into())
                .rebuild();

            // Rewrite the BCB with the real data
            editor
                .update_block_inner(security_block)?
                .with_data(
                    emit(&bcb::OperationSet {
                        source: template.source,
                        operations: HashMap::from_iter([(target, operation)]),
                    })
                    .0
                    .into(),
                )
                .rebuild();

            editor.set_bcb_target(target, security_block);
        }

        Ok(editor)
    }
}
