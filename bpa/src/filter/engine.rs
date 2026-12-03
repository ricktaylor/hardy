//! The chain runner: executes the frozen per-hook chains inline.
//!
//! The reader borrows the caller's decoded bundle, buffer, BCB OperationSets
//! and key source, which cannot cross a spawn boundary, so every chain runs
//! on the calling task. Every runner returns the bundle with its outcome, so
//! the site that claimed the bundle resolves its status. No chain has an
//! error path: an output chain whose bytes do not decode, or a Rewriter
//! whose accepted edit fails to materialise, panics and aborts the process.

use core::{fmt::Debug, mem::take};

use hardy_bpv7::{
    bpsec::{
        DecryptingReader, bcb,
        key::{KeySet, KeySource},
    },
    editor::Chunk,
    eid::Eid,
    extension_editor::ExtensionEditor,
    parse::{Parsed, parse},
    status_report::ReasonCode,
};
use tracing::{debug, error};

use super::{
    Boundary, ClassifyContext, RewriteContext, Verdict, VerifyContext,
    pack::chains::{FilterChains, InputChain, RewriterEntry, VerifierEntry},
};
use crate::{
    Bytes, HashMap,
    bundle::{Bundle, parse::peekable_payload},
    keys::KeyProvider,
};

const INGRESS: &str = "ingress";
const ORIGINATE: &str = "originate";
const EGRESS: &str = "egress";
const DELIVER: &str = "deliver";

/// A hook chain's verdict over a bundle, returned to its claimant with it.
#[derive(Debug)]
pub enum ChainOutcome {
    /// The bundle passed the chain; a Rewriter pass returns the rewritten
    /// bytes and the re-indexed block map.
    Continue(Bundle, Bytes),
    /// A filter dropped the bundle, optionally with a status-report reason.
    Drop(Bundle, Option<ReasonCode>),
}

// Decrypted reads exist only for blocks under a BCB, and a Rewriter cannot
// add one, so a BPSec-free bundle never consults the provider.
fn derive_keys(
    bcbs: &HashMap<u64, bcb::OperationSet>,
    bundle: &Bundle,
    buf: &[u8],
    key_provider: &dyn KeyProvider,
) -> Box<dyn KeySource> {
    if bcbs.is_empty() {
        Box::new(KeySet::EMPTY)
    } else {
        key_provider.key_source(&bundle.bpv7, buf)
    }
}

// The payload's range is wire-derived, so it is compared in u64 first.
fn resident_payload_prefix<'a>(bundle: &Bundle, buf: &'a [u8]) -> Option<&'a [u8]> {
    let block = peekable_payload(&bundle.bpv7)?;
    let body = block.payload_range();
    let resident = buf.len() as u64;
    if body.start > resident {
        return None;
    }
    let start = usize::try_from(body.start).ok()?;
    let end = usize::try_from(body.end.min(resident)).ok()?;
    buf.get(start..end)
}

fn check_verifiers(
    verifiers: &[VerifierEntry],
    hook: &'static str,
    cx: &VerifyContext<'_>,
) -> Option<Option<ReasonCode>> {
    for entry in verifiers {
        if let Verdict::Drop(reason) = entry.verifier.verify(cx) {
            debug!(label = %entry.label, ?reason, "Verifier dropped the bundle");
            metrics::counter!("bpa.filter.filtered", "hook" => hook).increment(1);
            return Some(reason);
        }
    }
    None
}

// Cold, and the only place the message is formatted, so the success path
// pays for no diagnostics.
#[cold]
fn rewriter_failed(label: &str, what: &str, e: impl Debug) -> ! {
    error!(label, error = ?e, "Rewriter {what}");
    panic!("Rewriter '{label}' {what}: {e:?}")
}

#[cold]
fn output_undecodable(hook: &str, e: impl Debug) -> ! {
    error!(hook, error = ?e, "The output chain's bytes do not decode");
    panic!("The {hook} chain's bytes do not decode: {e:?}")
}

struct Rewritten {
    bundle: Bundle,
    buf: Bytes,
    bcbs: HashMap<u64, bcb::OperationSet>,
    keys: Box<dyn KeySource>,
}

impl FilterChains {
    /// Runs the Ingress chain on the resident prefix `data`, with the BCB
    /// OperationSets the gate's header pass decoded.
    pub(crate) fn run_ingress(
        &self,
        bundle: Bundle,
        data: Bytes,
        bcbs: &HashMap<u64, bcb::OperationSet>,
        key_provider: &dyn KeyProvider,
    ) -> ChainOutcome {
        if self.ingress.verifiers.is_empty() && self.ingress.classifiers.is_empty() {
            return ChainOutcome::Continue(bundle, data);
        }
        self.run_input_decoded(&self.ingress, INGRESS, bundle, data, bcbs, key_provider)
    }

    pub(crate) fn has_ingress(&self) -> bool {
        !self.ingress.verifiers.is_empty() || !self.ingress.classifiers.is_empty()
    }

    /// Runs the Originate chain on the resident prefix `data`, with the BCB
    /// OperationSets the door's header pass decoded.
    pub(crate) fn run_originate(
        &self,
        bundle: Bundle,
        data: Bytes,
        bcbs: &HashMap<u64, bcb::OperationSet>,
        key_provider: &dyn KeyProvider,
    ) -> ChainOutcome {
        if self.originate.verifiers.is_empty() && self.originate.classifiers.is_empty() {
            return ChainOutcome::Continue(bundle, data);
        }
        self.run_input_decoded(&self.originate, ORIGINATE, bundle, data, bcbs, key_provider)
    }

    pub(crate) fn has_originate(&self) -> bool {
        !self.originate.verifiers.is_empty() || !self.originate.classifiers.is_empty()
    }

    /// Runs the Egress chain; nothing at Egress drops a bundle, so it
    /// returns the rewritten pair.
    pub(crate) fn run_egress(
        &self,
        bundle: Bundle,
        data: Bytes,
        next_hop: &Eid,
        key_provider: &dyn KeyProvider,
    ) -> (Bundle, Bytes) {
        if self.egress.is_empty() {
            return (bundle, data);
        }
        let Rewritten { bundle, buf, .. } = rewrite(
            &self.egress,
            EGRESS,
            Boundary::Egress { next_hop },
            bundle,
            data,
            key_provider,
        );
        (bundle, buf)
    }

    /// Runs the Deliver chain.
    pub(crate) fn run_deliver(
        &self,
        bundle: Bundle,
        data: Bytes,
        key_provider: &dyn KeyProvider,
    ) -> ChainOutcome {
        let chain = &self.deliver;
        if chain.rewriters.is_empty() && chain.verifiers.is_empty() {
            return ChainOutcome::Continue(bundle, data);
        }
        let Rewritten {
            bundle,
            buf,
            bcbs,
            keys,
        } = rewrite(
            &chain.rewriters,
            DELIVER,
            Boundary::Deliver,
            bundle,
            data,
            key_provider,
        );

        let reader = DecryptingReader::new(&bundle.bpv7.blocks, &buf, &bcbs, &*keys);
        if let Some(reason) = check_verifiers(
            &chain.verifiers,
            DELIVER,
            &VerifyContext::new(
                &bundle.bpv7,
                &reader,
                &bundle.metadata,
                resident_payload_prefix(&bundle, &buf),
            ),
        ) {
            return ChainOutcome::Drop(bundle, reason);
        }

        ChainOutcome::Continue(bundle, buf)
    }

    fn run_input_decoded(
        &self,
        chain: &InputChain,
        hook: &'static str,
        mut bundle: Bundle,
        buf: Bytes,
        bcbs: &HashMap<u64, bcb::OperationSet>,
        key_provider: &dyn KeyProvider,
    ) -> ChainOutcome {
        let keys = derive_keys(bcbs, &bundle, &buf, key_provider);

        // One reader serves the whole pass: it borrows the wire view, and the
        // delta applications below borrow `bundle.metadata`, disjointly.
        let reader = DecryptingReader::new(&bundle.bpv7.blocks, &buf, bcbs, &*keys);
        let peek = resident_payload_prefix(&bundle, &buf);

        if let Some(reason) = check_verifiers(
            &chain.verifiers,
            hook,
            &VerifyContext::new(&bundle.bpv7, &reader, &bundle.metadata, peek),
        ) {
            return ChainOutcome::Drop(bundle, reason);
        }

        for entry in chain.classifiers.iter() {
            let cx = ClassifyContext::new(&bundle.bpv7, &reader, &bundle.metadata, peek);
            match entry.classifier.classify(&cx) {
                Verdict::Continue(delta) => bundle.metadata.apply(delta),
                Verdict::Drop(reason) => {
                    debug!(label = %entry.label, ?reason, "Classifier dropped the bundle");
                    metrics::counter!("bpa.filter.filtered", "hook" => hook).increment(1);
                    return ChainOutcome::Drop(bundle, reason);
                }
            }
        }

        ChainOutcome::Continue(bundle, buf)
    }
}

// The parse and key source are the loop's invariant, re-derived only when an
// edit materialises new bytes.
fn rewrite(
    rewriters: &[RewriterEntry],
    hook: &'static str,
    boundary: Boundary<'_>,
    mut bundle: Bundle,
    data: Bytes,
    key_provider: &dyn KeyProvider,
) -> Rewritten {
    let Parsed {
        data: mut buf,
        mut bcbs,
        ..
    } = parse(data).unwrap_or_else(|e| output_undecodable(hook, e));
    let mut keys = derive_keys(&bcbs, &bundle, &buf, key_provider);

    for entry in rewriters {
        let finished = {
            let reader = DecryptingReader::new(&bundle.bpv7.blocks, &buf, &bcbs, &*keys);
            let mut cx = RewriteContext::new(
                &bundle.bpv7,
                &reader,
                &bundle.metadata,
                boundary,
                ExtensionEditor::new(&bundle.bpv7, &buf),
            );
            entry.rewriter.rewrite(&mut cx);
            cx.into_editor()
                .finish()
                .unwrap_or_else(|e| rewriter_failed(&entry.label, "failed", e))
        };
        if let Some((new_bundle, chunks)) = finished {
            // The record's primary, and with it the bundle id every store
            // operation is keyed on, is never replaced.
            let flat = Chunk::flatten_bytes(chunks, take(&mut buf));
            let Parsed {
                data: new_buf,
                bcbs: new_bcbs,
                ..
            } = parse(flat).unwrap_or_else(|e| {
                rewriter_failed(&entry.label, "produced an unparseable bundle", e)
            });
            (buf, bcbs) = (new_buf, new_bcbs);
            bundle.bpv7.blocks = new_bundle.blocks;
            keys = derive_keys(&bcbs, &bundle, &buf, key_provider);
            metrics::counter!("bpa.filter.modified", "hook" => hook).increment(1);
        }
    }

    Rewritten {
        bundle,
        buf,
        bcbs,
        keys,
    }
}

#[cfg(test)]
mod tests {
    use alloc::borrow::Cow;
    #[cfg(feature = "rfc9173")]
    use core::num::NonZeroU8;
    use core::sync::atomic::{AtomicUsize, Ordering};

    use hardy_async::sync::spin::Mutex;
    // Aliased: the wire bundle, beside the record `Bundle` from `super`.
    use hardy_bpv7::{
        Bundle as Bpv7Bundle, block,
        builder::Builder,
        crc::CrcType,
        creation_timestamp::CreationTimestamp,
        extension_editor::Error,
        reader::{Availability, ReaderExt},
        status_report::ReasonCode,
    };
    #[cfg(feature = "rfc9173")]
    use hardy_bpv7::{
        bpsec::{
            encryptor::{Context, Encryptor},
            key::{EncAlgorithm, Key, Operation, Type},
        },
        hop_info::HopInfo,
    };
    use hardy_cbor::encode::emit;
    #[cfg(feature = "rfc9173")]
    use rand::{TryRng, rngs::SysRng};

    use super::*;
    use crate::{
        Arc,
        bundle::{BundleMetadata, BundleStatus},
        filter::{
            Classifier, Rewriter, Verifier,
            pack::{FilterPack, chains::FilterChains},
            slots::{MetadataDelta, Slot},
        },
        keys::NullKeyProvider,
    };

    fn test_bundle() -> (Bundle, Bytes, HashMap<u64, bcb::OperationSet>) {
        let (_, data) = Builder::new("ipn:1.1".parse().unwrap(), "ipn:99.1".parse().unwrap())
            .with_payload(Cow::Borrowed(b"engine-test"))
            .build(CreationTimestamp::now())
            .unwrap();
        let Parsed {
            bundle, data, bcbs, ..
        } = parse(Bytes::from(data)).unwrap();
        (
            Bundle {
                bpv7: bundle,
                metadata: BundleMetadata::originated(),
                status: BundleStatus::New,
            },
            data,
            bcbs,
        )
    }

    fn freeze(pack: FilterPack) -> FilterChains {
        FilterChains::freeze(vec![pack])
    }

    crate::slot!(static MARK: u32);

    struct SlotWriter(&'static Slot<u32>, u32);

    impl Classifier for SlotWriter {
        fn classify(&self, _cx: &ClassifyContext<'_>) -> Verdict<MetadataDelta> {
            let mut delta = MetadataDelta::default();
            delta.set(self.0, &self.1);
            Verdict::Continue(delta)
        }
    }

    struct SlotExpecter(&'static Slot<u32>, u32);

    impl Classifier for SlotExpecter {
        fn classify(&self, cx: &ClassifyContext<'_>) -> Verdict<MetadataDelta> {
            if cx.metadata().slot(self.0) == Some(self.1) {
                Verdict::Continue(MetadataDelta::default())
            } else {
                Verdict::Drop(Some(ReasonCode::NoAdditionalInformation))
            }
        }
    }

    #[test]
    fn classifier_sees_preceding_deltas_and_result_persists() {
        let mut pack = FilterPack::new("test");
        pack.ingress_classifier("writer", SlotWriter(&MARK, 7));
        pack.ingress_classifier("expecter", SlotExpecter(&MARK, 7));
        let chains = freeze(pack);

        let (bundle, data, bcbs) = test_bundle();
        let ChainOutcome::Continue(bundle, _) =
            chains.run_ingress(bundle, data, &bcbs, &NullKeyProvider)
        else {
            panic!("expecter must have seen the writer's delta");
        };
        assert_eq!(bundle.metadata.slot(&MARK), Some(7));
    }

    struct UnclassifiedVerifier(&'static Slot<u32>);

    impl Verifier for UnclassifiedVerifier {
        fn verify(&self, cx: &VerifyContext<'_>) -> Verdict {
            match cx.metadata().slot(self.0) {
                None => Verdict::Continue(()),
                Some(_) => Verdict::Drop(None),
            }
        }
    }

    #[test]
    fn input_verifiers_run_before_classifiers() {
        let mut pack = FilterPack::new("test");
        // The stage order, not the registration order, keeps the Verifier
        // ahead of the Classifier.
        pack.ingress_classifier("writer", SlotWriter(&MARK, 7));
        pack.ingress_verifier("unclassified", UnclassifiedVerifier(&MARK));
        let chains = freeze(pack);

        let (bundle, data, bcbs) = test_bundle();
        let ChainOutcome::Continue(bundle, _) =
            chains.run_ingress(bundle, data, &bcbs, &NullKeyProvider)
        else {
            panic!("the Verifier must run before the Classifier writes the slot");
        };
        assert_eq!(bundle.metadata.slot(&MARK), Some(7));
    }

    #[test]
    fn chain_order_spans_packs_in_registration_order() {
        let packs = || {
            let mut writer = FilterPack::new("writer");
            writer.ingress_classifier("writer", SlotWriter(&MARK, 7));
            let mut expecter = FilterPack::new("expecter");
            expecter.ingress_classifier("expecter", SlotExpecter(&MARK, 7));
            (writer, expecter)
        };

        let (writer, expecter) = packs();
        let chains = FilterChains::freeze(vec![writer, expecter]);
        let (bundle, data, bcbs) = test_bundle();
        assert!(matches!(
            chains.run_ingress(bundle, data, &bcbs, &NullKeyProvider),
            ChainOutcome::Continue(..)
        ));

        let (writer, expecter) = packs();
        let chains = FilterChains::freeze(vec![expecter, writer]);
        let (bundle, data, bcbs) = test_bundle();
        assert!(matches!(
            chains.run_ingress(bundle, data, &bcbs, &NullKeyProvider),
            ChainOutcome::Drop(_, Some(ReasonCode::NoAdditionalInformation))
        ));
    }

    struct DropVerifier;

    impl Verifier for DropVerifier {
        fn verify(&self, _cx: &VerifyContext<'_>) -> Verdict {
            Verdict::Drop(Some(ReasonCode::BlockUnintelligible))
        }
    }

    #[test]
    fn verifier_drop_carries_its_reason() {
        let mut pack = FilterPack::new("test");
        pack.ingress_verifier("dropper", DropVerifier);
        let chains = freeze(pack);

        let (bundle, data, bcbs) = test_bundle();
        let ChainOutcome::Drop(_, reason) =
            chains.run_ingress(bundle, data, &bcbs, &NullKeyProvider)
        else {
            panic!("verifier must drop the bundle");
        };
        assert_eq!(reason, Some(ReasonCode::BlockUnintelligible));
    }

    struct CountingVerifier(AtomicUsize);

    impl Verifier for CountingVerifier {
        fn verify(&self, _cx: &VerifyContext<'_>) -> Verdict {
            self.0.fetch_add(1, Ordering::Relaxed);
            Verdict::Continue(())
        }
    }

    #[test]
    fn boxed_and_shared_filters_register() {
        let boxed: Box<dyn Verifier> = Box::new(DropVerifier);
        let mut pack = FilterPack::new("test");
        pack.ingress_verifier("boxed", boxed);
        let chains = freeze(pack);

        let (bundle, data, bcbs) = test_bundle();
        let ChainOutcome::Drop(_, reason) =
            chains.run_ingress(bundle, data, &bcbs, &NullKeyProvider)
        else {
            panic!("the boxed Verifier must run");
        };
        assert_eq!(reason, Some(ReasonCode::BlockUnintelligible));

        let shared = Arc::new(CountingVerifier(AtomicUsize::new(0)));
        let mut pack = FilterPack::new("test");
        pack.ingress_verifier("shared", shared.clone());
        pack.deliver_verifier("shared", shared.clone());
        let chains = freeze(pack);

        let (bundle, data, bcbs) = test_bundle();
        let ChainOutcome::Continue(bundle, data) =
            chains.run_ingress(bundle, data, &bcbs, &NullKeyProvider)
        else {
            panic!("the shared Verifier passes at Ingress");
        };
        let ChainOutcome::Continue(..) = chains.run_deliver(bundle, data, &NullKeyProvider) else {
            panic!("the shared Verifier passes at Deliver");
        };
        assert_eq!(shared.0.load(Ordering::Relaxed), 2);
    }

    const CUSTOM_BLOCK: block::Type = block::Type::Unrecognised(192);

    struct BlockInserter;

    impl Rewriter for BlockInserter {
        fn rewrite(&self, cx: &mut RewriteContext<'_>) {
            if let Boundary::Egress { next_hop } = cx.boundary() {
                assert_eq!(next_hop, &"ipn:2.0".parse::<Eid>().unwrap());
            }
            assert!(
                cx.reader()
                    .block_header(1)
                    .is_some_and(|b| b.block_type == block::Type::Payload)
            );
            _ = cx.editor().insert(
                CUSTOM_BLOCK,
                block::Flags::default(),
                CrcType::None,
                emit(&42u64).0.into(),
            );
        }
    }

    struct BlockExpecter;

    impl Verifier for BlockExpecter {
        fn verify(&self, cx: &VerifyContext<'_>) -> Verdict {
            let reader = cx.reader();
            let Some((&number, _)) = cx
                .bundle()
                .blocks
                .iter()
                .find(|(_, b)| b.block_type == CUSTOM_BLOCK)
            else {
                return Verdict::Drop(None);
            };
            if reader.extract::<u64>(number).ok().flatten() != Some(42) {
                return Verdict::Drop(None);
            }
            match reader.block(1) {
                Some((_, Availability::Available(payload)))
                    if payload.as_ref() == b"engine-test" =>
                {
                    Verdict::Continue(())
                }
                _ => Verdict::Drop(None),
            }
        }
    }

    #[test]
    fn rewriter_edit_reaches_the_deliver_verifier_consistently() {
        let mut pack = FilterPack::new("test");
        pack.deliver_rewriter("inserter", BlockInserter);
        pack.deliver_verifier("expecter", BlockExpecter);
        let chains = freeze(pack);

        let (bundle, data, _) = test_bundle();
        let ChainOutcome::Continue(bundle, data) =
            chains.run_deliver(bundle, data, &NullKeyProvider)
        else {
            panic!("the verifier must have seen the inserted block");
        };

        let Parsed { bundle: raw, .. } = parse(data).unwrap();
        assert!(raw.blocks.values().any(|b| b.block_type == CUSTOM_BLOCK));
        assert!(
            bundle
                .bpv7
                .blocks
                .values()
                .any(|b| b.block_type == CUSTOM_BLOCK)
        );
    }

    #[test]
    fn egress_returns_a_consistent_rewritten_pair() {
        let mut pack = FilterPack::new("test");
        pack.egress_rewriter("inserter", BlockInserter);
        let chains = freeze(pack);

        let (bundle, data, _) = test_bundle();
        let next_hop: Eid = "ipn:2.0".parse().unwrap();
        let (bundle, data) = chains.run_egress(bundle, data, &next_hop, &NullKeyProvider);

        let block = bundle
            .bpv7
            .blocks
            .values()
            .find(|b| b.block_type == CUSTOM_BLOCK)
            .expect("the insert is in the returned block map");
        let body = block
            .payload(&data)
            .expect("the inserted block is resident");
        assert_eq!(body, emit(&42u64).0.as_slice());
        let payload = bundle.bpv7.blocks[&1].payload(&data).unwrap();
        assert_eq!(payload, b"engine-test");
    }

    struct PayloadAttacker;

    impl Rewriter for PayloadAttacker {
        fn rewrite(&self, cx: &mut RewriteContext<'_>) {
            let editor = cx.editor();
            assert!(matches!(
                editor.insert(
                    block::Type::BlockIntegrity,
                    block::Flags::default(),
                    CrcType::None,
                    Box::from(&[0u8][..]),
                ),
                Err(Error::ReservedType(_))
            ));
            assert!(matches!(editor.remove(1), Err(Error::ReservedBlock(1))));
            assert!(matches!(
                editor.replace(0, Box::from(&[0u8][..])),
                Err(Error::ReservedBlock(0))
            ));
            assert!(matches!(editor.remove(9), Err(Error::NoSuchBlock(9))));
        }
    }

    #[test]
    fn rewriter_editor_refuses_out_of_scope_edits() {
        let mut pack = FilterPack::new("test");
        pack.deliver_rewriter("attacker", PayloadAttacker);
        let chains = freeze(pack);

        let (bundle, data, _) = test_bundle();
        let ChainOutcome::Continue(_, out) =
            chains.run_deliver(bundle, data.clone(), &NullKeyProvider)
        else {
            panic!("a Rewriter has no verdict, so the chain continues");
        };
        assert_eq!(out, data);
    }

    struct CountingProvider(AtomicUsize);

    impl KeyProvider for CountingProvider {
        fn key_source(&self, _bundle: &Bpv7Bundle, _data: &[u8]) -> Box<dyn KeySource> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Box::new(KeySet::EMPTY)
        }
    }

    struct NoopRewriter;

    impl Rewriter for NoopRewriter {
        fn rewrite(&self, _cx: &mut RewriteContext<'_>) {}
    }

    struct PassVerifier;

    impl Verifier for PassVerifier {
        fn verify(&self, _cx: &VerifyContext<'_>) -> Verdict {
            Verdict::Continue(())
        }
    }

    fn passing_deliver_chain() -> FilterChains {
        let mut pack = FilterPack::new("test");
        pack.deliver_rewriter("noop-a", NoopRewriter);
        pack.deliver_rewriter("noop-b", NoopRewriter);
        pack.deliver_verifier("pass", PassVerifier);
        freeze(pack)
    }

    #[test]
    fn bpsec_free_output_skips_key_derivation() {
        let chains = passing_deliver_chain();
        let (bundle, data, bcbs) = test_bundle();
        assert!(bcbs.is_empty(), "the fixture bundle carries no BCB");
        let provider = CountingProvider(AtomicUsize::new(0));
        let ChainOutcome::Continue(..) = chains.run_deliver(bundle, data, &provider) else {
            panic!("a chain of passing links must continue");
        };
        assert_eq!(
            provider.0.load(Ordering::Relaxed),
            0,
            "a BPSec-free bundle never consults the key provider"
        );
    }

    // A bundle carrying a BCB over its Hop Count block, so a pass over it
    // derives keys.
    #[cfg(feature = "rfc9173")]
    fn bcb_test_bundle() -> (Bundle, Bytes) {
        // Immaterial key material: nothing decrypts.
        let mut material = vec![0u8; 32];
        SysRng.try_fill_bytes(&mut material).unwrap();
        let key = Key {
            key_type: Type::octet_sequence(material),
            key_algorithm: None,
            enc_algorithm: Some(EncAlgorithm::A256GCM),
            operations: Some([Operation::Encrypt].into_iter().collect()),
            id: Some("ipn:1.1".into()),
            key_use: None,
        };
        let (built, data) = Builder::new("ipn:1.1".parse().unwrap(), "ipn:99.1".parse().unwrap())
            .with_hop_count(&HopInfo {
                limit: NonZeroU8::new(64).unwrap(),
                count: 1,
            })
            .with_payload(Cow::Borrowed(b"engine-test"))
            .build(CreationTimestamp::now())
            .unwrap();
        let hop_count = *built
            .blocks
            .iter()
            .find(|(_, b)| b.block_type == block::Type::HopCount)
            .unwrap()
            .0;
        let encrypted = Encryptor::new(&built, &data)
            .encrypt_block(
                hop_count,
                Context::AES_GCM(Default::default()),
                "ipn:1.1".parse().unwrap(),
                &key,
            )
            .map_err(|(_, e)| e)
            .unwrap()
            .rebuild()
            .unwrap();
        let Parsed {
            bundle, data, bcbs, ..
        } = parse(Bytes::from(encrypted)).unwrap();
        assert!(!bcbs.is_empty(), "the bundle carries a BCB");
        (
            Bundle {
                bpv7: bundle,
                metadata: BundleMetadata::originated(),
                status: BundleStatus::New,
            },
            data,
        )
    }

    #[cfg(feature = "rfc9173")]
    #[test]
    fn output_chain_derives_keys_once_per_pass() {
        let chains = passing_deliver_chain();
        let (bundle, data) = bcb_test_bundle();
        let provider = CountingProvider(AtomicUsize::new(0));
        let ChainOutcome::Continue(..) = chains.run_deliver(bundle, data, &provider) else {
            panic!("a chain of passing links must continue");
        };
        assert_eq!(
            provider.0.load(Ordering::Relaxed),
            1,
            "two non-editing Rewriters and a Verifier share one derivation"
        );
    }

    #[cfg(feature = "rfc9173")]
    struct BlockCountProvider(Mutex<Vec<usize>>);

    #[cfg(feature = "rfc9173")]
    impl KeyProvider for BlockCountProvider {
        fn key_source(&self, bundle: &Bpv7Bundle, _data: &[u8]) -> Box<dyn KeySource> {
            self.0.lock().push(bundle.blocks.len());
            Box::new(KeySet::EMPTY)
        }
    }

    #[cfg(feature = "rfc9173")]
    #[test]
    fn keys_rederive_against_the_rewritten_block_map() {
        let mut pack = FilterPack::new("test");
        pack.deliver_rewriter("inserter", BlockInserter);
        pack.deliver_verifier("pass", PassVerifier);
        let chains = freeze(pack);

        let (bundle, data) = bcb_test_bundle();
        let before = bundle.bpv7.blocks.len();
        let provider = BlockCountProvider(Mutex::new(Vec::new()));
        let ChainOutcome::Continue(..) = chains.run_deliver(bundle, data, &provider) else {
            panic!("an inserting Rewriter and a passing Verifier must continue");
        };
        assert_eq!(*provider.0.lock(), [before, before + 1]);
    }

    fn truncated_bundle() -> (Bundle, Bytes) {
        let (bundle, data, _) = test_bundle();
        let data = data.slice(..data.len() - 1);
        (bundle, data)
    }

    #[test]
    #[should_panic(expected = "The egress chain's bytes do not decode")]
    fn undecodable_egress_bytes_are_fatal() {
        let mut pack = FilterPack::new("test");
        pack.egress_rewriter("noop", NoopRewriter);
        let chains = freeze(pack);

        let (bundle, data) = truncated_bundle();
        let next_hop: Eid = "ipn:2.0".parse().unwrap();
        chains.run_egress(bundle, data, &next_hop, &NullKeyProvider);
    }

    #[test]
    #[should_panic(expected = "The deliver chain's bytes do not decode")]
    fn undecodable_deliver_bytes_are_fatal() {
        let mut pack = FilterPack::new("test");
        pack.deliver_verifier("pass", PassVerifier);
        let chains = freeze(pack);

        let (bundle, data) = truncated_bundle();
        chains.run_deliver(bundle, data, &NullKeyProvider);
    }

    #[test]
    fn bpsec_free_input_skips_key_derivation() {
        let mut pack = FilterPack::new("test");
        pack.ingress_verifier("pass", PassVerifier);
        let chains = freeze(pack);

        let (bundle, data, bcbs) = test_bundle();
        assert!(bcbs.is_empty(), "the fixture bundle carries no BCB");
        let provider = CountingProvider(AtomicUsize::new(0));
        let ChainOutcome::Continue(..) = chains.run_ingress(bundle, data, &bcbs, &provider) else {
            panic!("a passing Verifier must continue");
        };
        assert_eq!(
            provider.0.load(Ordering::Relaxed),
            0,
            "a BPSec-free bundle never consults the key provider"
        );
    }
}
