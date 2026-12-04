//! The filter subsystem: the embedder's extension seam on the bundle
//! pipeline.
//!
//! Three kinds: read-only [`Verifier`]s (Ingress, Originate and Deliver),
//! annotating [`Classifier`]s (input hooks, contributing a
//! [`slots::MetadataDelta`]), and extension-block [`Rewriter`]s (output
//! hooks, editing through bpv7's scoped [`ExtensionEditor`]). Filters are
//! registered in [`pack::FilterPack`]s, frozen at
//! [`build()`](crate::builder::BpaBuilder::build), and run inline at the
//! pipeline's hook positions. A registered filter is trusted code: it reads
//! block plaintext, BCB-decrypted with the node's keys on request, and only
//! a Rewriter's edits are scoped, to extension blocks. The design is
//! `bpa/docs/filter_subsystem_design.md`.
//!
//! # Failure and Drop contract
//!
//! A [`Verdict::Drop`] is policy, never a failure; only Verifiers and
//! Classifiers return one, so nothing at Egress drops a bundle. Its
//! disposition per hook, and what a chain failure means there:
//!
//! | Hook | `Drop(Some(reason))` | `Drop(None)` | chain failure |
//! |---|---|---|---|
//! | Originate | the reason returns to the caller as `services::Error::Dropped`; no report is sent | same, with `None` | none: the chain runs on the door's own header decode |
//! | Ingress | dropped before anything is stored, with one reception and deletion report per the bundle's request flags | the same, without the deletion report | none: the chain runs on the gate's header decode |
//! | Deliver | dropped with a flag-gated deletion report | deleted silently | fatal |
//!
//! The output chains' bytes were validated at ingress and are read back
//! from storage, so an Egress or Deliver chain that cannot decode them, or a
//! [`Rewriter`] whose accepted edit fails to materialise, has met a BPA bug
//! or storage corruption: the engine panics and the process aborts. The
//! bundle stays stored and restart recovery re-queues it. `bpa.filter.filtered`
//! counts every Drop and `bpa.filter.modified` every applied rewrite, both
//! by hook.

use alloc::sync::Arc;
use core::fmt::{self, Debug, Formatter};

use hardy_bpv7::{
    Bundle, eid::Eid, extension_editor::ExtensionEditor, reader::Reader, status_report::ReasonCode,
};

use crate::bundle::BundleMetadata;

mod engine;

pub(crate) use self::engine::ChainOutcome;

pub mod pack;
pub mod slots;

/// The outcome of a [`Verifier`] or [`Classifier`] invocation. `Continue`
/// carries the kind's contribution: a [`slots::MetadataDelta`] for a
/// Classifier, `()` for a Verifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Verdict<T = ()> {
    /// Accepts the bundle, carrying the kind's contribution.
    Continue(T),
    /// Drops the bundle, optionally with a status-report reason code.
    ///
    /// With `Some(reason)`, the Ingress and Deliver hooks generate an
    /// [RFC 9171 Section 5.10] deletion status report per the bundle's
    /// report-request flags; at Originate the reason returns to the caller
    /// in [`services::Error::Dropped`](crate::services::Error). With `None`
    /// the drop is silent even when the bundle's flags request reporting.
    ///
    /// [RFC 9171 Section 5.10]: https://datatracker.ietf.org/doc/html/rfc9171#section-5.10
    Drop(Option<ReasonCode>),
}

/// The view a [`Verifier`] reads: the wire bundle, a [`Reader`] over its block
/// bodies, and the BPA-local record state.
#[derive(Clone, Copy)]
pub struct VerifyContext<'a> {
    bundle: &'a Bundle,
    reader: &'a dyn Reader<'a>,
    metadata: &'a BundleMetadata,
    peek: Option<&'a [u8]>,
}

impl<'a> VerifyContext<'a> {
    pub(crate) fn new(
        bundle: &'a Bundle,
        reader: &'a dyn Reader<'a>,
        metadata: &'a BundleMetadata,
        peek: Option<&'a [u8]>,
    ) -> Self {
        Self {
            bundle,
            reader,
            metadata,
            peek,
        }
    }

    /// The wire bundle: the primary block and the per-block headers, not
    /// the BPA's stored [`Bundle`](crate::bundle::Bundle) record.
    #[must_use]
    pub fn bundle(&self) -> &'a Bundle {
        self.bundle
    }

    /// The reader over the block bodies: plaintext, or BCB-decrypted with
    /// the node's keys.
    #[must_use]
    pub fn reader(&self) -> &'a dyn Reader<'a> {
        self.reader
    }

    /// The payload's resident prefix: every byte of the payload block's data
    /// that has arrived, at least the largest peek declared at the hook.
    ///
    /// `None` for a payload a BCB covers and for a fragment past the
    /// payload's start. At the input hooks the bytes may precede the
    /// payload's CRC and BIB checks: classify or drop on them, but do not
    /// let them drive durable or attributable effects.
    #[must_use]
    pub fn payload_peek(&self) -> Option<&'a [u8]> {
        self.peek
    }

    /// The BPA-local record state: provenance, the extension-field cache as
    /// received, and the annotation slots.
    #[must_use]
    pub fn metadata(&self) -> &'a BundleMetadata {
        self.metadata
    }
}

impl Debug for VerifyContext<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("VerifyContext")
            .field("bundle", &self.bundle.primary.id)
            .finish_non_exhaustive()
    }
}

/// The view a [`Classifier`] reads: the wire bundle, a [`Reader`] over its block
/// bodies, and the BPA-local record state as the preceding links of the pass
/// left it.
#[derive(Clone, Copy)]
pub struct ClassifyContext<'a> {
    bundle: &'a Bundle,
    reader: &'a dyn Reader<'a>,
    metadata: &'a BundleMetadata,
    peek: Option<&'a [u8]>,
}

impl<'a> ClassifyContext<'a> {
    pub(crate) fn new(
        bundle: &'a Bundle,
        reader: &'a dyn Reader<'a>,
        metadata: &'a BundleMetadata,
        peek: Option<&'a [u8]>,
    ) -> Self {
        Self {
            bundle,
            reader,
            metadata,
            peek,
        }
    }

    /// The wire bundle: the primary block and the per-block headers, not
    /// the BPA's stored [`Bundle`](crate::bundle::Bundle) record.
    #[must_use]
    pub fn bundle(&self) -> &'a Bundle {
        self.bundle
    }

    /// The reader over the block bodies: plaintext, or BCB-decrypted with
    /// the node's keys.
    #[must_use]
    pub fn reader(&self) -> &'a dyn Reader<'a> {
        self.reader
    }

    /// The payload's resident prefix, as [`VerifyContext::payload_peek`]
    /// lends it.
    #[must_use]
    pub fn payload_peek(&self) -> Option<&'a [u8]> {
        self.peek
    }

    /// The BPA-local record state, including the deltas the preceding
    /// Classifiers of this pass applied.
    #[must_use]
    pub fn metadata(&self) -> &'a BundleMetadata {
        self.metadata
    }
}

impl Debug for ClassifyContext<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClassifyContext")
            .field("bundle", &self.bundle.primary.id)
            .finish_non_exhaustive()
    }
}

/// The view a [`Rewriter`] works with: the wire bundle, a [`Reader`] over its
/// block bodies, the BPA-local record state, the [`Boundary`] it runs at,
/// and the scoped [`ExtensionEditor`] its edits go through.
pub struct RewriteContext<'a> {
    bundle: &'a Bundle,
    reader: &'a dyn Reader<'a>,
    metadata: &'a BundleMetadata,
    boundary: Boundary<'a>,
    editor: ExtensionEditor<'a>,
}

impl<'a> RewriteContext<'a> {
    pub(crate) fn new(
        bundle: &'a Bundle,
        reader: &'a dyn Reader<'a>,
        metadata: &'a BundleMetadata,
        boundary: Boundary<'a>,
        editor: ExtensionEditor<'a>,
    ) -> Self {
        Self {
            bundle,
            reader,
            metadata,
            boundary,
            editor,
        }
    }

    /// The wire bundle as this invocation received it. Edits made through
    /// [`editor`](Self::editor) do not show here; the next link sees them.
    #[must_use]
    pub fn bundle(&self) -> &'a Bundle {
        self.bundle
    }

    /// The reader over the block bodies as this invocation received them.
    #[must_use]
    pub fn reader(&self) -> &'a dyn Reader<'a> {
        self.reader
    }

    /// The BPA-local record state: provenance, the extension-field cache as
    /// received, and the annotation slots.
    #[must_use]
    pub fn metadata(&self) -> &'a BundleMetadata {
        self.metadata
    }

    /// The boundary this invocation runs at.
    #[must_use]
    pub fn boundary(&self) -> Boundary<'a> {
        self.boundary
    }

    /// The scoped editor: insert, replace and remove extension blocks only.
    #[must_use]
    pub fn editor(&mut self) -> &mut ExtensionEditor<'a> {
        &mut self.editor
    }

    pub(crate) fn into_editor(self) -> ExtensionEditor<'a> {
        self.editor
    }
}

impl Debug for RewriteContext<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("RewriteContext")
            .field("bundle", &self.bundle.primary.id)
            .field("boundary", &self.boundary)
            .finish_non_exhaustive()
    }
}

/// A read-only admission check, registrable at the Ingress, Originate and
/// Deliver hooks.
///
/// Verifiers at a hook are order-independent: a Verifier must not depend
/// on another filter having run. There is no Egress Verifier: per-adjacency
/// policy belongs to routing, content policy to an Ingress Verifier.
pub trait Verifier: Send + Sync {
    /// Inspects the bundle and returns [`Verdict::Continue`] to accept it
    /// or [`Verdict::Drop`] to reject it.
    fn verify(&self, cx: &VerifyContext<'_>) -> Verdict;
}

/// An annotating input filter for the Ingress and Originate hooks.
///
/// Classifiers run in sequence; each sees the deltas the preceding links of
/// the pass applied, and the record changes only through the returned
/// delta.
pub trait Classifier: Send + Sync {
    /// Inspects the bundle and returns the metadata changes to apply
    /// ([`Verdict::Continue`]) or drops the bundle ([`Verdict::Drop`]).
    fn classify(&self, cx: &ClassifyContext<'_>) -> Verdict<slots::MetadataDelta>;
}

/// An extension-block rewriter, run in sequence and in memory per attempt
/// at one of two boundaries: Egress prepares the wire form for the resolved
/// next hop, and Deliver strips transport-scoped blocks before a bundle is
/// handed to a local raw-bundle [`Service`](crate::services::Service).
///
/// A Rewriter has no verdict; an [`ExtensionEditor`] refusal is its
/// no-match path. Each Rewriter sees its predecessors' edits. At Egress the
/// BPA's per-hop writes ([RFC 9171 Section 5.4]) run after the chain and
/// supersede its edits to the blocks they cover.
///
/// [RFC 9171 Section 5.4]: https://datatracker.ietf.org/doc/html/rfc9171#section-5.4
pub trait Rewriter: Send + Sync {
    /// Edits extension blocks through the context's
    /// [`editor`](RewriteContext::editor); the engine materialises the
    /// accepted edits when it returns.
    fn rewrite(&self, cx: &mut RewriteContext<'_>);
}

// A filter built from configuration is held as a boxed trait object, and one
// instance can serve several hooks through an `Arc`.
impl<T: Verifier + ?Sized> Verifier for Box<T> {
    fn verify(&self, cx: &VerifyContext<'_>) -> Verdict {
        (**self).verify(cx)
    }
}

impl<T: Verifier + ?Sized> Verifier for Arc<T> {
    fn verify(&self, cx: &VerifyContext<'_>) -> Verdict {
        (**self).verify(cx)
    }
}

impl<T: Classifier + ?Sized> Classifier for Box<T> {
    fn classify(&self, cx: &ClassifyContext<'_>) -> Verdict<slots::MetadataDelta> {
        (**self).classify(cx)
    }
}

impl<T: Classifier + ?Sized> Classifier for Arc<T> {
    fn classify(&self, cx: &ClassifyContext<'_>) -> Verdict<slots::MetadataDelta> {
        (**self).classify(cx)
    }
}

impl<T: Rewriter + ?Sized> Rewriter for Box<T> {
    fn rewrite(&self, cx: &mut RewriteContext<'_>) {
        (**self).rewrite(cx)
    }
}

impl<T: Rewriter + ?Sized> Rewriter for Arc<T> {
    fn rewrite(&self, cx: &mut RewriteContext<'_>) {
        (**self).rewrite(cx)
    }
}

/// The boundary a [`Rewriter`] is invoked at.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Boundary<'a> {
    /// Preparing the wire form for the resolved `next_hop`, per transmission
    /// attempt.
    Egress {
        /// The adjacency this attempt transmits to.
        next_hop: &'a Eid,
    },
    /// Stripping transport-scoped extension blocks before local delivery.
    Deliver,
}
