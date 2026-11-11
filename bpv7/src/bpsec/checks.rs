/*!
The keyed BPSec check over a parsed bundle, a method on [`Parsed`]: the
security operations in this node's roles on each block, the acceptor's
decryption, the verifier's decryption of its own block and the integrity
checks in one pass ([`Parsed::check`]), with what it reports ([`Facts`]).
The keyless classification of the blocks this node cannot process is the
parser's ([`Classification`](crate::parse::Classification)).

The check is policy-free: it produces facts (decrypt/verify outcomes,
coverage stamps) and applies no policy of its own. Consumers — the BPA
ingress pipeline, the bpv7 CLI tools — name their roles and layer their own
policy on top. The structural parser lives in [`parse`](crate::parse);
rewrite application in [`rewrite`](crate::rewrite).

The §A–§E pipeline the parser and this check implement — what each `A1` /
`A2` / `A3` / `B` / `B6` / `C7` / `C8` / `D` / `E` label means — is
documented in `bpv7/docs/parser_design.md`.
*/

use alloc::boxed::Box;

// Aliased: the codec's `Error` and `parse_exact` collide with the crate's
// `Error` and the local `parse_exact`.
use hardy_cbor::decode::{Error as CborError, FromCbor, parse_exact as cbor_parse_exact};
use smallvec::SmallVec;
use zeroize::Zeroizing;

use crate::{
    Error, HashMap, HashSet,
    block::{BibCoverage, Block, ExtensionBlock, Payload, Type},
    bpsec::{self, Decrypted, Role, Roles, SecurityService, bcb, bib, key::KeySource},
    eid::Eid,
    error::CaptureFieldErr,
    parse::Parsed,
    reader::{Availability, PlainReader, Reader},
};

/// Returns `true` if `block` is one every forwarder replaces (RFC 9171
/// §5.4), a Previous Node or Bundle Age block, which no valid bundle has
/// under an encrypted BIB. Compared by encoding, so an alias of either type
/// counts.
fn always_replaced(block: &Block) -> bool {
    block.block_type == Type::PreviousNode || block.block_type == Type::BundleAge
}

/// A reader over the bundle's resident bytes that serves a BCB-covered
/// block's plaintext from the arrival's cache, where an earlier pass
/// decrypted it.
struct CachedReader<'a> {
    blocks: &'a HashMap<u64, Block>,
    source_data: &'a [u8],
    decrypted: &'a HashMap<u64, Zeroizing<Box<[u8]>>>,
}

impl<'a> Reader<'a> for CachedReader<'a> {
    fn block(&'a self, block_number: u64) -> Option<(&'a Block, Availability<'a>)> {
        let block = self.blocks.get(&block_number)?;
        let payload = match self.decrypted.get(&block_number) {
            Some(plaintext) => Some(plaintext.as_ref()),
            None => block.payload(self.source_data),
        };
        Some((
            block,
            payload
                .map(Payload::Borrowed)
                .map_or(Availability::NotResident, Availability::Available),
        ))
    }

    fn block_header(&'a self, block_number: u64) -> Option<&'a Block> {
        self.blocks.get(&block_number)
    }
}

fn parse_exact<T>(data: &[u8], field: &'static str) -> Result<T, Error>
where
    T: FromCbor,
    T::Error: From<CborError>,
    Error: From<T::Error>,
{
    cbor_parse_exact::<T>(data).map_field_err(field)
}

/// The keyed checks' findings, for the caller's policy: one [`Outcome`]
/// per security operation they met, and the blocks whose acceptance could
/// not be completed.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Facts {
    /// One entry per security operation met: the operation's security block
    /// and target, its service, and the check's finding on it.
    pub outcomes: SmallVec<[Outcome; 8]>,
    /// Blocks whose acceptance [`Parsed::check`] could not complete: coupled,
    /// through an encrypted BIB, to a block this node does not accept, or
    /// whose BCB operation it could not process (no key, ciphertext that did
    /// not authenticate, an unsupported context); or under an encrypted BIB
    /// this node cannot read that may cover the block
    /// ([`Maybe`](BibCoverage::Maybe)). Nothing coupled to such a
    /// block is decrypted on its account.
    pub incomplete: SmallVec<[u64; 4]>,
}

/// The outcome of a check on one security operation (RFC 9172 §1.1: a
/// security service applied to a target), named by the security block that
/// carries it, its target and its service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Outcome {
    /// The BIB or BCB that carries the operation.
    pub security_block: u64,
    /// The block the operation protects.
    pub target: u64,
    /// The service the operation applies.
    pub service: SecurityService,
    /// The check's finding on the operation.
    pub checked: Checked,
}

/// The finding of a check on a security operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Checked {
    /// The integrity check passed over the target's plaintext, or the
    /// ciphertext authenticated and its plaintext is cached.
    Verified,
    /// The integrity check failed, or the ciphertext did not authenticate
    /// (RFC 9172 §5.1.1, §5.1.2).
    Failed,
    /// This node holds no key for the operation.
    NoKey,
    /// A security context this node does not support: the operation was not
    /// processed.
    Unsupported,
    /// The payload's operation, not checked here, its key held: the
    /// payload's acceptor checks it as the payload streams, or, under a
    /// BCB, once it has decrypted it (RFC 9172 §3.9). Or an operation on a
    /// fragment, other than a per-hop block's, checked once the bundle is
    /// reassembled (RFC 9172 §5.2).
    Deferred,
    /// An integrity operation on a Previous Node or Bundle Age block inside
    /// an encrypted BIB [`Parsed::check`] read: a combination no valid bundle
    /// carries, since only the forwarder that inserted the block could have
    /// sourced an operation on it, and RFC 9172 §3.9 forbids it to sign and
    /// then encrypt one target. The block's acceptor, the next node, cannot
    /// accept it.
    Conflicting,
    /// An encrypted BIB this node cannot read that the bundle's structure
    /// proves covers this Previous Node or Bundle Age block: an operation
    /// no valid bundle carries, which the block's acceptor cannot accept
    /// without the BIB's key.
    PossiblyConflicting,
}

impl Facts {
    /// Returns `true` if any operation met was `checked`.
    pub fn any(&self, checked: Checked) -> bool {
        self.outcomes.iter().any(|o| o.checked == checked)
    }

    /// The targets of the operations `checked`, of either service, a target
    /// once for each of its operations.
    pub fn targets(&self, checked: Checked) -> impl Iterator<Item = u64> + '_ {
        self.outcomes
            .iter()
            .filter(move |o| o.checked == checked)
            .map(|o| o.target)
    }

    /// The targets of the operations of `service` that were `checked`, a
    /// target once for each of its operations.
    pub fn targets_of(
        &self,
        service: SecurityService,
        checked: Checked,
    ) -> impl Iterator<Item = u64> + '_ {
        self.outcomes
            .iter()
            .filter(move |o| o.service == service && o.checked == checked)
            .map(|o| o.target)
    }
}

/// The [`Facts`] [`Parsed::check`] gathers, with the operations and the
/// incomplete blocks recorded so far, so that recording one checks it was
/// not recorded before in constant time, however many operations the
/// sender put in the bundle.
#[derive(Default)]
struct Recorder {
    facts: Facts,
    operations: HashSet<(u64, u64, SecurityService)>,
    incomplete: HashSet<u64>,
}

impl Recorder {
    /// Records a check's finding on one operation. An operation with an
    /// outcome already keeps it: the first finding stands.
    fn record(
        &mut self,
        security_block: u64,
        target: u64,
        service: SecurityService,
        checked: Checked,
    ) {
        if self.operations.insert((security_block, target, service)) {
            self.facts.outcomes.push(Outcome {
                security_block,
                target,
                service,
                checked,
            });
        }
    }

    /// Records a block whose acceptance cannot be completed, once.
    fn incomplete(&mut self, block_number: u64) {
        if self.incomplete.insert(block_number) {
            self.facts.incomplete.push(block_number);
        }
    }
}

impl Parsed {
    /// The keyed BPSec checks, in this node's roles on each block (RFC 9172
    /// §1.4): `roles` names its roles by block number, and `others` is its
    /// roles on every block the map does not name, [`Roles::default`] for
    /// none. One pass, in the one order that works, since the integrity
    /// checks read the plaintext the decryptions cache, each security
    /// operation met recorded as one [`Outcome`]:
    ///
    /// 1. The acceptor's confidentiality processing of each block whose
    ///    confidentiality role is [`Acceptor`](Role::Acceptor) (RFC 9172
    ///    §5.1.1), short of removing the operations: its BCB operation is
    ///    decrypted into the cache ([`decrypted`](Self::decrypted)).
    ///    Accepting a block's BCB operation takes with it the BCB operations
    ///    on the encrypted BIB that covers the block and on that BIB's other
    ///    targets, in whichever BCBs hold them, all or none (RFC 9172 §3.9),
    ///    and accepting an encrypted BIB's BCB operation takes its targets'.
    ///    Each of those targets must be one this node accepts too, and each
    ///    of those operations one it can process: a block coupled to one it
    ///    does not accept, or whose operation finds no key, fails to
    ///    authenticate or is in an unsupported context, is `incomplete`,
    ///    that operation's own outcome recorded, and nothing coupled to it
    ///    is decrypted on its account. So is a block under an encrypted BIB
    ///    this node cannot read that may cover it
    ///    ([`Maybe`](BibCoverage::Maybe)). An encrypted BIB is decrypted by
    ///    necessity, when a block BCB-covered beside one that may cover it is
    ///    accepted, or is verified for confidentiality with an integrity role
    ///    that step 3 checks over the plaintext step 2 caches: one under a
    ///    BCB from the same security source as the block's own, since the
    ///    node that encrypts a signed block encrypts its BIB too (RFC 9172
    ///    §3.9), so no BIB under another source's BCB covers it in a valid
    ///    bundle. The coverage it reveals is stamped on
    ///    the parse's blocks, and one whose ciphertext does not authenticate
    ///    is recorded `Failed`. For the same reason, once every encrypted BIB
    ///    under a BCB from that source is read, a block under a BCB from it
    ///    that none of them covers is covered by none, whatever another
    ///    source's encrypted BIBs hold. None is read on a Previous Node's or
    ///    Bundle Age's account, since no valid bundle has an encrypted BIB
    ///    over a block every forwarder replaces (RFC 9171 §5.4); the Hop
    ///    Count, which may validly be under one, reads its own source's. A
    ///    verifier reads none on the payload's account, since it holds no
    ///    plaintext of the payload here, nor on a BIB's, since no BIB covers
    ///    a BIB.
    ///    An integrity operation on a Previous Node or Bundle Age block among
    ///    them inside an encrypted BIB is a combination no valid bundle
    ///    carries, which the block's acceptor cannot accept: one this pass
    ///    decrypted is recorded `Conflicting`, and one the bundle's structure
    ///    proves an unread BIB to carry, `PossiblyConflicting` ([`Checked`]).
    ///    The Hop Count is exempt, its increment being a SHOULD (RFC 9171
    ///    §4.4.3), and one whose acceptance cannot be completed is read all
    ///    the same, as a verifier reads it below, so the caller can enforce
    ///    the hop limit.
    /// 2. The verifier's check of the ciphertext of each BCB-covered block
    ///    whose confidentiality role is [`Verifier`](Role::Verifier): the
    ///    block is decrypted under `key_source`, which checks the
    ///    ciphertext's tag, and its plaintext goes into the cache and
    ///    nowhere else, the block travelling as received.
    /// 3. The verifier's integrity checks: every BIB operation on a block
    ///    with an integrity role, either role, since the acceptor and the
    ///    verifier compute the same check and the role decides the removal,
    ///    the caller's. A target is checked where it is resident and in
    ///    plaintext, or where the cache holds its plaintext; one under a BCB
    ///    the cache does not hold is passed over, since RFC 9172 §3.9
    ///    forbids checking a BIB against ciphertext and the BCB's acceptor,
    ///    which decrypts it, is the one to check it. An operation in a
    ///    security context this node does not support is recorded
    ///    `Unsupported`, never checked.
    ///
    /// The payload's data need not be resident, so its own operations are
    /// not processed here: its acceptor decrypts it as it streams
    /// ([`bcb::Operation::begin_decrypt`](bcb::Operation::begin_decrypt))
    /// and checks a BIB over it against the plaintext
    /// ([`bib::Operation::begin_verify`](bib::Operation::begin_verify)).
    /// With the payload's confidentiality accepted, the key that decrypt
    /// needs is required now, and the operation recorded `Deferred` or
    /// `NoKey`, or `Unsupported` where its context is; the blocks whose BCB
    /// operations go with the payload's, the encrypted BIB over it and that
    /// BIB's other targets, are decrypted like any accepted block's coupled
    /// blocks. A BIB operation on the payload is `Deferred` or `NoKey` the
    /// same way where this node accepts the payload's confidentiality, or
    /// where no BCB covers the payload and it is not resident; under a BCB
    /// this node does not accept, it is checked as step 3 checks any other
    /// target. A verifier of the payload's confidentiality is passed over,
    /// its ciphertext streaming past the caller that checks it as it
    /// arrives. A block already in the cache is not decrypted again, an
    /// encrypted BIB among them read from its plaintext where an earlier
    /// pass did not read it, and one the cache records as failed counts as
    /// failed.
    ///
    /// On a fragment, the per-hop blocks' operations are checked as on any
    /// bundle, the blocks being written at every hop (the Previous Node and
    /// the Bundle Age, RFC 9171 §5.4; the Hop Count, RFC 9171 §4.4.3), and
    /// every other operation is deferred. No BIB or BCB is added to a
    /// fragment (RFC 9172 §5.2), so every operation on one was applied before
    /// fragmentation: a per-hop block's computed with the primary block in
    /// its scope cannot verify on the fragment, and with its key held is
    /// recorded `Failed`. Every other operation covers the primary block as
    /// it was before fragmentation, or a part of the payload, and is
    /// checkable only once the bundle is reassembled: each in this node's
    /// roles is recorded `Deferred`, and no block but a per-hop one is
    /// decrypted or checked as a target of its own, though an encrypted BIB
    /// may be read on a Hop Count's account.
    ///
    /// Each per-hop block it decrypts is decoded into
    /// [`per_hop`](Self::per_hop), as the parse decodes one no BCB covers.
    ///
    /// Returns [`Facts`], to which the caller applies its failure policy,
    /// before removing the operations it accepted
    /// ([`remove_encryption`](crate::bpsec::edit::BPSecEditor::remove_encryption)
    /// with the plaintext). Returns `Err` for an encrypted BIB whose
    /// plaintext does not decode or breaks RFC 9172's structural rules, for
    /// a decrypted per-hop block whose data does not decode
    /// ([`Error::MalformedBlock`]), for a bundle without a creation time
    /// whose Bundle Age block stays encrypted, for lack of a key or because
    /// its BCB is in a security context this node does not support
    /// ([`Error::MissingBundleAge`]), and for any error an operation returns
    /// but a missing key, a failed integrity check or ciphertext that does
    /// not authenticate. Such a bundle breaks RFC 9171 at this node: it must
    /// carry a Bundle Age block (§4.4.2), which a node without a clock reads
    /// for the bundle's expiry (§5.5) and every forwarder increases (§5.4).
    /// A Previous Node block, which §4.4.1 only recommends, is the caller's
    /// policy instead, a `NoKey` outcome.
    pub fn check(
        &mut self,
        key_source: &dyn KeySource,
        roles: &HashMap<u64, Roles>,
        others: Roles,
    ) -> Result<Facts, Error> {
        let Parsed {
            data,
            bundle,
            bcbs: bcb_ops,
            bibs: bib_ops,
            decrypted,
            per_hop: per_hop_values,
            ..
        } = self;
        let data: &[u8] = data;
        let blocks = &mut bundle.blocks;
        let mut recorder = Recorder::default();
        let roles_of = |n: u64| roles.get(&n).copied().unwrap_or(others);

        // On a fragment, every operation but a per-hop block's is checked
        // after reassembly (RFC 9172 §5.2): it is recorded `Deferred`, and
        // `roles_on` gives roles on the per-hop blocks only.
        let fragment = bundle.primary.id.fragment_info.is_some();
        let per_hop: HashSet<u64> = blocks
            .iter()
            .filter(|(_, b)| {
                // Compared by encoding, so an alias of a type counts.
                b.block_type == Type::PreviousNode
                    || b.block_type == Type::BundleAge
                    || b.block_type == Type::HopCount
            })
            .map(|(&n, _)| n)
            .collect();
        if fragment {
            for (&bcb, ops) in bcb_ops.iter() {
                for &target in ops.operations().keys() {
                    if !per_hop.contains(&target) && roles_of(target).confidentiality.is_some() {
                        recorder.record(
                            bcb,
                            target,
                            SecurityService::Confidentiality,
                            Checked::Deferred,
                        );
                    }
                }
            }
            for (&bib, ops) in bib_ops.iter() {
                for &target in ops.operations().keys() {
                    if !per_hop.contains(&target) && roles_of(target).integrity.is_some() {
                        recorder.record(bib, target, SecurityService::Integrity, Checked::Deferred);
                    }
                }
            }
        }
        let roles_on = |n: u64| {
            if fragment && !per_hop.contains(&n) {
                Roles::default()
            } else {
                roles_of(n)
            }
        };

        let mut acceptors: HashSet<u64> = HashSet::new();
        let mut verifiers: HashSet<u64> = HashSet::new();
        for &n in blocks.keys() {
            match roles_on(n).confidentiality {
                Some(Role::Acceptor) => {
                    acceptors.insert(n);
                }
                Some(Role::Verifier) => {
                    verifiers.insert(n);
                }
                None => {}
            }
        }

        // 1. The acceptors' decryption, with the encrypted BIBs that may cover
        // a block this node accepts, or verifies for confidentiality and
        // checks for integrity over the plaintext step 2 caches. Only a BIB
        // under a BCB from a block's own security source covers it (RFC 9172
        // §3.9), and none in a valid bundle covers a block every forwarder
        // replaces. The payload's verifier holds no plaintext here, and no
        // BIB covers a BIB.
        let integrity_verifiers = verifiers.iter().filter(|&&n| {
            n != 1
                && roles_on(n).integrity.is_some()
                && blocks
                    .get(&n)
                    .is_some_and(|b| b.block_type != Type::BlockIntegrity)
        });
        let sources: HashSet<&Eid> = acceptors
            .iter()
            .chain(integrity_verifiers)
            .filter_map(|n| blocks.get(n))
            .filter(|b| !always_replaced(b))
            .filter_map(|b| b.bcb)
            .filter_map(|bcb| bcb_ops.get(&bcb).map(|ops| &ops.source))
            .collect();
        if !sources.is_empty() {
            let failures = decrypt_and_validate_covered_bibs(
                data, key_source, blocks, bcb_ops, bib_ops, &sources, decrypted,
            )?;
            for (bcb, bib) in failures {
                recorder.record(bcb, bib, SecurityService::Confidentiality, Checked::Failed);
                decrypted.failed.insert(bib);
            }
        }
        let blocks = &*blocks;
        let bib_ops = &*bib_ops;
        per_hop_integrity_in_encrypted_bibs(
            blocks,
            &acceptors,
            &decrypted.plaintext,
            &mut recorder,
        );
        let has_bcb = |n: u64| blocks.get(&n).is_some_and(|b| b.bcb.is_some());

        // The payload's BCB: its key is resolved as its decryptor will resolve
        // it, without decrypting.
        if acceptors.contains(&1)
            && let Some(bcb) = blocks.get(&1).and_then(|payload| payload.bcb)
        {
            let checked = if unsupported_bcb_operation(blocks, bcb_ops, 1) {
                Checked::Unsupported
            } else {
                let ops = bcb_ops
                    .get(&bcb)
                    .expect("BCB referenced by encrypted block must be in bcb_ops");
                match ops
                    .operations
                    .get(&1)
                    .expect("BCB protects this target")
                    .require_key(key_source, &ops.source)
                {
                    Ok(()) => Checked::Deferred,
                    Err(bpsec::Error::NoKey) => Checked::NoKey,
                    Err(e) => return Err(e.into()),
                }
            };
            recorder.record(bcb, 1, SecurityService::Confidentiality, checked);
        }

        for &number in &acceptors {
            let Some(block) = blocks.get(&number) else {
                continue;
            };

            // The blocks whose BCB operations go with this one's: itself, the
            // encrypted BIB over it, and the targets of an encrypted BIB among
            // them.
            let mut coupled: SmallVec<[u64; 4]> = SmallVec::new();
            if block.bcb.is_some() {
                coupled.push(number);
            }
            match block.bib {
                BibCoverage::Maybe => {
                    recorder.incomplete(number);
                    continue;
                }
                BibCoverage::Some(bib) if has_bcb(bib) => coupled.push(bib),
                _ => {}
            }
            let bibs: SmallVec<[u64; 2]> = coupled
                .iter()
                .copied()
                .filter(|n| {
                    blocks
                        .get(n)
                        .is_some_and(|b| b.block_type == Type::BlockIntegrity)
                })
                .collect();
            for bib in bibs {
                for &target in bib_ops
                    .get(&bib)
                    .into_iter()
                    .flat_map(|ops| ops.operations.keys())
                {
                    if has_bcb(target) && !coupled.contains(&target) {
                        coupled.push(target);
                    }
                }
            }
            // The coupled BCB operations are removed all or none (RFC 9172
            // §3.9), so no block coupled to one this node does not accept is
            // accepted; an encrypted BIB's operations go with its targets'.
            if coupled.iter().any(|&n| {
                n != number
                    && !acceptors.contains(&n)
                    && blocks
                        .get(&n)
                        .is_some_and(|b| b.block_type != Type::BlockIntegrity)
            }) {
                recorder.incomplete(number);
                continue;
            }

            for &target in &coupled {
                // The payload's own BCB is its decryptor's: its ciphertext
                // streams.
                if target == 1 {
                    continue;
                }
                let bcb = blocks
                    .get(&target)
                    .and_then(|b| b.bcb)
                    .expect("a coupled block is BCB-covered");
                let checked =
                    decrypt_into_cache(blocks, data, key_source, bcb_ops, decrypted, target, bcb)?;
                recorder.record(bcb, target, SecurityService::Confidentiality, checked);
                // A coupled operation this node could not process leaves
                // the acceptance incomplete; the block's own failure is its
                // outcome.
                if checked != Checked::Verified && target != number {
                    recorder.incomplete(number);
                }
            }
        }

        // A Hop Count whose acceptance could not be completed is read as a
        // verifier reads it, its increment being a SHOULD.
        for &n in &recorder.facts.incomplete {
            if blocks
                .get(&n)
                .is_some_and(|b| b.block_type == Type::HopCount && b.bcb.is_some())
            {
                verifiers.insert(n);
            }
        }

        // 2. The verifiers' decryption, the payload passed over for the
        // caller that checks its ciphertext as it streams.
        for &target in &verifiers {
            if target == 1 {
                continue;
            }
            let Some(bcb) = blocks.get(&target).and_then(|b| b.bcb) else {
                continue;
            };
            let checked =
                decrypt_into_cache(blocks, data, key_source, bcb_ops, decrypted, target, bcb)?;
            recorder.record(bcb, target, SecurityService::Confidentiality, checked);
        }

        // 3. The integrity checks, over the plaintext just cached.
        let reader = CachedReader {
            blocks,
            source_data: data,
            decrypted: &decrypted.plaintext,
        };
        for (&bib_block_number, ops) in bib_ops {
            for (&target_number, op) in &ops.operations {
                if roles_on(target_number).integrity.is_none() {
                    continue;
                }
                let target_block = blocks
                    .get(&target_number)
                    .expect("OperationSet::check verified targets exist");
                let in_cache = decrypted.plaintext.contains_key(&target_number);
                let checked = if op.unsupported_error().is_some() {
                    Checked::Unsupported
                } else if target_number == 1
                    && match target_block.bcb {
                        Some(_) => acceptors.contains(&1),
                        None => target_block.payload(data).is_none(),
                    }
                {
                    match op.require_key(key_source, &ops.source) {
                        Ok(()) => Checked::Deferred,
                        Err(bpsec::Error::NoKey) => Checked::NoKey,
                        Err(e) => return Err(e.into()),
                    }
                } else if target_block.bcb.is_some() && !in_cache {
                    continue;
                } else {
                    match op.verify(
                        key_source,
                        bib::OperationArgs {
                            source: &ops.source,
                            target: target_number,
                            security_block: bib_block_number,
                            blocks: &reader,
                        },
                    ) {
                        Ok(()) => Checked::Verified,
                        Err(bpsec::Error::NoKey) => Checked::NoKey,
                        Err(bpsec::Error::IntegrityCheckFailed) => Checked::Failed,
                        Err(e) => return Err(e.into()),
                    }
                };
                recorder.record(
                    bib_block_number,
                    target_number,
                    SecurityService::Integrity,
                    checked,
                );
            }
        }

        for (&number, plaintext) in &decrypted.plaintext {
            if let Some(block) = blocks.get(&number) {
                per_hop_values.decode_block(number, block, plaintext)?;
            }
        }
        // The Bundle Age block RFC 9171 §4.4.2 requires stays unread.
        if bundle.primary.requires_bundle_age()
            && let ExtensionBlock::Encrypted { bcb } = per_hop_values.bundle_age
            && recorder.facts.outcomes.iter().any(|o| {
                o.security_block == bcb
                    && o.service == SecurityService::Confidentiality
                    && matches!(o.checked, Checked::NoKey | Checked::Unsupported)
                    && blocks
                        .get(&o.target)
                        .is_some_and(|b| b.block_type == Type::BundleAge)
            })
        {
            return Err(Error::MissingBundleAge);
        }
        Ok(recorder.facts)
    }
}

/// Decrypts and validates each BCB-encrypted BIB under a BCB from one of
/// `sources`, the security sources of the BCBs over the accepted blocks (§B).
///
/// Each BIB's plaintext is parsed as a `bib::OperationSet` and held to the
/// RFC 9172 §3.8 and §3.9 structural rules; its coverage is stamped on every
/// target, its plaintext stored in `decrypted`, and its operations inserted
/// into `bib_ops`.
///
/// Returns the BIBs whose ciphertext did not authenticate
/// (`DecryptionFailed`, RFC 9172 §5.1.1), each with the BCB over it.
///
/// A BIB whose operations are in `bib_ops` (read by an earlier pass over the
/// same parse) is not read again. One whose plaintext is in `decrypted`
/// (decrypted by an earlier pass that did not read it, as one that verified
/// the BIB's own confidentiality) is read from that plaintext, and one
/// `decrypted` records as failed is
/// returned as failed, not decrypted again. One under a BCB from a source
/// not in `sources` is left unread, since the BIB that covers a block lies
/// under a BCB from the same security source as the block's own (RFC 9172
/// §3.9). For the same reason, once every encrypted BIB under a BCB from a
/// source in `sources` was read and authenticated, a residual
/// `BibCoverage::Maybe` marker on a block under a BCB from that source is
/// collapsed to `None`, and once every encrypted BIB was, every residual
/// marker is. `NoKey` on any individual BIB is a soft skip that leaves that
/// BIB's `BibCoverage::Maybe` markers in place, as is an unsupported BCB
/// operation over it, which the parser's classification has recorded
/// ([`Classification`](crate::parse::Classification)). Any other BPSec error
/// but `DecryptionFailed` fails the whole call.
fn decrypt_and_validate_covered_bibs(
    data: &[u8],
    key_source: &dyn KeySource,
    blocks: &mut HashMap<u64, Block>,
    bcb_ops: &HashMap<u64, bcb::OperationSet>,
    bib_ops: &mut HashMap<u64, bib::OperationSet>,
    sources: &HashSet<&Eid>,
    decrypted: &mut Decrypted,
) -> Result<SmallVec<[(u64, u64); 4]>, Error> {
    // The sources of the BCBs over the encrypted BIBs left unread or failed.
    let mut unresolved: HashSet<&Eid> = HashSet::new();
    let mut failures: SmallVec<[(u64, u64); 4]> = SmallVec::new();

    // The list is collected first, since the loop stamps coverage on `blocks`.
    let encrypted_bibs: SmallVec<[u64; 4]> = blocks
        .iter()
        .filter_map(|(&n, b)| {
            (matches!(b.block_type, Type::BlockIntegrity) && b.bcb.is_some()).then_some(n)
        })
        .collect();

    for bib_block_number in encrypted_bibs {
        if bib_ops.contains_key(&bib_block_number) {
            continue;
        }
        let bcb_block_number = blocks
            .get(&bib_block_number)
            .expect("each encrypted BIB is in `blocks`")
            .bcb
            .expect("each encrypted BIB is BCB-covered");

        let bcb_op_set = bcb_ops
            .get(&bcb_block_number)
            .expect("BCB referenced by an encrypted BIB must be in bcb_ops");
        // A BIB under another source's BCB covers no accepted block in a
        // valid bundle: left unread, as one this node holds no key for is.
        if !sources.contains(&bcb_op_set.source) {
            unresolved.insert(&bcb_op_set.source);
            continue;
        }
        if decrypted.failed.contains(&bib_block_number) {
            unresolved.insert(&bcb_op_set.source);
            failures.push((bcb_block_number, bib_block_number));
            continue;
        }

        let new_plaintext = if decrypted.plaintext.contains_key(&bib_block_number) {
            None
        } else {
            let bcb_op = bcb_op_set
                .operations
                .get(&bib_block_number)
                .expect("BCB-protected BIB must have a BCB op for itself");
            // An unsupported security context leaves the BIB opaque, as a
            // missing key does: the BCB is the classification's.
            if bcb_op.is_unsupported() {
                unresolved.insert(&bcb_op_set.source);
                continue;
            }
            match bcb_op.decrypt(
                key_source,
                bcb::OperationArgs {
                    source: &bcb_op_set.source,
                    target: bib_block_number,
                    security_block: bcb_block_number,
                    blocks: &CachedReader {
                        blocks,
                        source_data: data,
                        decrypted: &decrypted.plaintext,
                    },
                },
            ) {
                Ok(plaintext) => Some(plaintext),
                Err(bpsec::Error::NoKey) => {
                    unresolved.insert(&bcb_op_set.source);
                    continue;
                }
                Err(bpsec::Error::DecryptionFailed) => {
                    // RFC 9172 §5.1.1: the caller applies its failure
                    // policy, and the BIB's targets keep their `Maybe`
                    // coverage.
                    unresolved.insert(&bcb_op_set.source);
                    failures.push((bcb_block_number, bib_block_number));
                    continue;
                }
                Err(e) => return Err(e.into()),
            }
        };
        let plaintext = new_plaintext
            .as_ref()
            .or_else(|| decrypted.plaintext.get(&bib_block_number))
            .expect("a BIB not decrypted here is in the cache");

        // `bib::OperationSet` is strict-canonical end-to-end, so the
        // shortest flag is always true and `parse_exact` handles the
        // trailing-garbage check.
        let bib_op_set =
            parse_exact::<bib::OperationSet>(plaintext, "BPSec integrity extension block")?;

        // The keyless parser shares these structural rules; among them,
        // RFC 9172 §3.9's rule that a BIB over an encrypted target is
        // encrypted too holds trivially for this BIB.
        bib_op_set.check_decrypted(
            bib_block_number,
            bcb_op_set,
            &PlainReader {
                blocks: &*blocks,
                source_data: data,
            },
        )?;

        // The parser stamped these targets `Maybe` for lack of this BIB's
        // plaintext.
        for &target_number in bib_op_set.operations.keys() {
            blocks
                .get_mut(&target_number)
                .expect("OperationSet::check verified every target exists")
                .bib = BibCoverage::Some(bib_block_number);
        }

        if let Some(plaintext) = new_plaintext {
            decrypted.plaintext.insert(bib_block_number, plaintext);
        }
        bib_ops.insert(bib_block_number, bib_op_set);
    }

    // Only a BIB under a BCB from a block's own source covers it (RFC 9172
    // §3.9): a block under a BCB from a source in `sources` is covered by
    // none once every encrypted BIB under that source's BCBs is read without
    // covering it, and any other `Maybe` block once every encrypted BIB is.
    for block in blocks.values_mut() {
        if !matches!(block.bib, BibCoverage::Maybe) {
            continue;
        }
        let source = block
            .bcb
            .and_then(|bcb| bcb_ops.get(&bcb))
            .map(|ops| &ops.source);
        if unresolved.is_empty()
            || source.is_some_and(|source| sources.contains(source) && !unresolved.contains(source))
        {
            block.bib = BibCoverage::None;
        }
    }

    Ok(failures)
}

/// Returns `true` if the BCB operation on `target` is in a security context
/// this node does not support, so is never processed.
fn unsupported_bcb_operation(
    blocks: &HashMap<u64, Block>,
    bcb_ops: &HashMap<u64, bcb::OperationSet>,
    target: u64,
) -> bool {
    blocks
        .get(&target)
        .and_then(|b| b.bcb)
        .and_then(|bcb| bcb_ops.get(&bcb))
        .and_then(|ops| ops.operations.get(&target))
        .is_some_and(|op| op.unsupported_error().is_some())
}

/// Decrypts `target` over what `reader` reads.
///
/// The BCB `bcb` covers `target`.
fn decrypt_target(
    reader: &CachedReader<'_>,
    key_source: &dyn KeySource,
    bcb_ops: &HashMap<u64, bcb::OperationSet>,
    target: u64,
    bcb: u64,
) -> Result<Zeroizing<Box<[u8]>>, bpsec::Error> {
    let ops = bcb_ops
        .get(&bcb)
        .expect("BCB referenced by encrypted block must be in bcb_ops");
    ops.operations
        .get(&target)
        .expect("BCB protects this target")
        .decrypt(
            key_source,
            bcb::OperationArgs {
                source: &ops.source,
                target,
                security_block: bcb,
                blocks: reader,
            },
        )
}

/// Returns the check's finding on the BCB operation on `target`.
///
/// The BCB `bcb` covers `target`, which is decrypted into the cache unless
/// its plaintext or its failure is there already.
///
/// An operation in an unsupported context is never processed, a cached
/// plaintext stands as verified, and a recorded failure as failed.
fn decrypt_into_cache(
    blocks: &HashMap<u64, Block>,
    data: &[u8],
    key_source: &dyn KeySource,
    bcb_ops: &HashMap<u64, bcb::OperationSet>,
    decrypted: &mut Decrypted,
    target: u64,
    bcb: u64,
) -> Result<Checked, Error> {
    if unsupported_bcb_operation(blocks, bcb_ops, target) {
        return Ok(Checked::Unsupported);
    }
    if decrypted.plaintext.contains_key(&target) {
        return Ok(Checked::Verified);
    }
    if decrypted.failed.contains(&target) {
        return Ok(Checked::Failed);
    }
    let result = decrypt_target(
        &CachedReader {
            blocks,
            source_data: data,
            decrypted: &decrypted.plaintext,
        },
        key_source,
        bcb_ops,
        target,
        bcb,
    );
    match result {
        Ok(plaintext) => {
            decrypted.plaintext.insert(target, plaintext);
            Ok(Checked::Verified)
        }
        Err(bpsec::Error::NoKey) => Ok(Checked::NoKey),
        Err(bpsec::Error::DecryptionFailed) => {
            decrypted.failed.insert(target);
            Ok(Checked::Failed)
        }
        Err(e) => Err(e.into()),
    }
}

/// Records the integrity operations on the Previous Node and Bundle Age
/// blocks among `acceptors` inside an encrypted BIB, which no valid bundle
/// carries ([`Checked::Conflicting`]), in block-number order.
///
/// The Hop Count is exempt, since its increment is a SHOULD (RFC 9171
/// §4.4.3). A BIB already read stamps the block's coverage with itself: each
/// such (BIB, target) is recorded `Conflicting`. Without the BIB read, the
/// structure proves the operation when every BCB-covered block other than a
/// BIB is a Previous Node or Bundle Age block, since an encrypted BIB must
/// target a BCB-covered block (RFC 9172 §3.8) and cannot target a BIB or a
/// BCB (§3.7): each encrypted BIB not in `decrypted` and each such block it
/// may cover is recorded `PossiblyConflicting`. Anything short of proof
/// records nothing, as a keyless node treats a per-hop block in a valid
/// bundle as covered by no encrypted BIB.
fn per_hop_integrity_in_encrypted_bibs(
    blocks: &HashMap<u64, Block>,
    acceptors: &HashSet<u64>,
    decrypted: &HashMap<u64, Zeroizing<Box<[u8]>>>,
    recorder: &mut Recorder,
) {
    let encrypted_bib = |b: &Block| b.block_type == Type::BlockIntegrity && b.bcb.is_some();

    let mut conflicting: SmallVec<[(u64, u64); 2]> = blocks
        .iter()
        .filter(|(n, b)| acceptors.contains(*n) && always_replaced(b))
        .filter_map(|(&n, b)| match b.bib {
            BibCoverage::Some(bib) if blocks.get(&bib).is_some_and(encrypted_bib) => Some((bib, n)),
            _ => None,
        })
        .collect();
    conflicting.sort_unstable();
    for (bib, target) in conflicting {
        recorder.record(
            bib,
            target,
            SecurityService::Integrity,
            Checked::Conflicting,
        );
    }

    let bcb_targets: SmallVec<[u64; 4]> = blocks
        .iter()
        .filter(|(_, b)| b.bcb.is_some() && b.block_type != Type::BlockIntegrity)
        .map(|(&n, _)| n)
        .collect();
    let mut possibly: SmallVec<[(u64, u64); 4]> = SmallVec::new();
    if !bcb_targets.is_empty()
        && bcb_targets
            .iter()
            .all(|n| blocks.get(n).is_some_and(always_replaced))
    {
        for (&bib, _) in blocks
            .iter()
            .filter(|(n, b)| encrypted_bib(b) && !decrypted.contains_key(*n))
        {
            possibly.extend(
                bcb_targets
                    .iter()
                    .filter(|n| acceptors.contains(*n))
                    .map(|&n| (bib, n)),
            );
        }
    }
    possibly.sort_unstable();
    for (bib, target) in possibly {
        recorder.record(
            bib,
            target,
            SecurityService::Integrity,
            Checked::PossiblyConflicting,
        );
    }
}
