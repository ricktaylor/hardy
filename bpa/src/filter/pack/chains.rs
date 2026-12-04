//! The frozen registration state: the per-hook filter chains the engine
//! executes.

use super::{FilterPack, Pending};
use crate::filter::{Classifier, Rewriter, Verifier};
use alloc::sync::Arc;

/// One frozen [`Verifier`] registration: the pack-prefixed diagnostic
/// label and the filter.
pub struct VerifierEntry {
    pub label: Arc<str>,
    pub verifier: Box<dyn Verifier>,
}

/// One frozen [`Classifier`] registration.
pub struct ClassifierEntry {
    pub label: Arc<str>,
    pub classifier: Box<dyn Classifier>,
}

/// One frozen [`Rewriter`] registration.
pub struct RewriterEntry {
    pub label: Arc<str>,
    pub rewriter: Box<dyn Rewriter>,
}

/// An input hook's frozen chain: Verifiers, then Classifiers in sequence.
pub struct InputChain {
    pub verifiers: Box<[VerifierEntry]>,
    pub classifiers: Box<[ClassifierEntry]>,
    /// The largest payload peek the chain's registrations declare, which the
    /// hook's door holds before the chain runs. An empty chain declares 0.
    pub peek: usize,
}

/// The Deliver hook's frozen chain: Rewriters in sequence, then Verifiers.
pub struct DeliverChain {
    pub rewriters: Box<[RewriterEntry]>,
    pub verifiers: Box<[VerifierEntry]>,
}

/// The four per-hook chains frozen by
/// [`build()`](crate::builder::BpaBuilder::build).
pub struct FilterChains {
    pub ingress: InputChain,
    pub originate: InputChain,
    /// The Egress hook's frozen chain: Rewriters in sequence.
    pub egress: Box<[RewriterEntry]>,
    pub deliver: DeliverChain,
}

impl FilterChains {
    /// Splices the per-hook chains in registration order and folds each
    /// input chain's peek.
    pub fn freeze(packs: Vec<FilterPack>) -> Self {
        let mut ingress_peek = 0;
        let mut originate_peek = 0;
        let mut ingress_verifiers = Vec::new();
        let mut originate_verifiers = Vec::new();
        let mut deliver_verifiers = Vec::new();
        let mut ingress_classifiers = Vec::new();
        let mut originate_classifiers = Vec::new();
        let mut egress_rewriters = Vec::new();
        let mut deliver_rewriters = Vec::new();

        for pack in packs {
            drain_pending(
                pack.ingress_verifiers,
                &mut ingress_verifiers,
                &mut ingress_peek,
            );
            drain_pending(
                pack.originate_verifiers,
                &mut originate_verifiers,
                &mut originate_peek,
            );
            drain_pending(
                pack.ingress_classifiers,
                &mut ingress_classifiers,
                &mut ingress_peek,
            );
            drain_pending(
                pack.originate_classifiers,
                &mut originate_classifiers,
                &mut originate_peek,
            );
            deliver_verifiers.extend(pack.deliver_verifiers);
            egress_rewriters.extend(pack.egress_rewriters);
            deliver_rewriters.extend(pack.deliver_rewriters);
        }

        Self {
            ingress: InputChain {
                verifiers: ingress_verifiers.into_boxed_slice(),
                classifiers: ingress_classifiers.into_boxed_slice(),
                peek: ingress_peek,
            },
            originate: InputChain {
                verifiers: originate_verifiers.into_boxed_slice(),
                classifiers: originate_classifiers.into_boxed_slice(),
                peek: originate_peek,
            },
            egress: egress_rewriters.into_boxed_slice(),
            deliver: DeliverChain {
                rewriters: deliver_rewriters.into_boxed_slice(),
                verifiers: deliver_verifiers.into_boxed_slice(),
            },
        }
    }
}

// Every input-hook list drains through here, so a hook that skips the fold
// is a missing call, not a silently dropped peek declaration.
fn drain_pending<E>(pending: Vec<Pending<E>>, out: &mut Vec<E>, chain_peek: &mut usize) {
    for entry in pending {
        let (peek, entry) = entry.into_parts();
        *chain_peek = (*chain_peek).max(peek);
        out.push(entry);
    }
}
