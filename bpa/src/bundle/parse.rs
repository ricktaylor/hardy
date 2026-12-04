//! The BPA's keyed bundle parse pipelines over [`hardy_bpv7::checks`]:
//! [`parse_validate_with_provider`], the one-shot validation of a complete
//! buffer, and [`parse_headers`], the streaming ingress header pass the gate
//! early-rejects on before the payload is spooled. Neither canonicalises:
//! non-canonical CBOR is rejected at parse (RFC 9171 Section 4.1).

use core::mem::take;

use bytes::{Bytes, BytesMut};
// Aliased: `hardy_cbor::decode::Error` is the other error met here.
use hardy_bpv7::{
    Bundle as Bpv7Bundle, Error as Bpv7Error,
    block::{self, Block},
    bpsec::{
        self, bcb, bib,
        key::{KeySet, KeySource},
    },
    bundle_age::BundleAge,
    checks::{
        Classification, begin_payload_verification, classify_unsupported,
        classify_unsupported_and_verdict, verify,
    },
    parse::{self, BundleParser, Parsed, ParserProgress, PayloadTail},
    status_report::ReasonCode,
};
use hardy_cbor::decode::{Error as CborError, FromCbor, parse_exact};
use time::OffsetDateTime;
use tracing::debug;

use super::{ExtensionFields, expiry};
use crate::{HashMap, HashSet, cla::Segment, stream::Receiver};

/// Extracts the well-known extension-block fields from a freshly built
/// bundle, which needs no keyed validation.
pub fn extract_from_built(bundle: &Bpv7Bundle, data: &[u8]) -> Result<ExtensionFields, Bpv7Error> {
    extract_extension_block_fields(data, &bundle.blocks, &HashMap::<u64, &[u8]>::new())
}

/// Maps a keyed-validation error to the deletion reason the BPA reports.
///
/// Only the RFC 9172 codes detectable without security policy are selected:
/// `Missing` and `Unexpected` need a verifier or acceptor role, and
/// `Conflicting` is rejected by the structural parser before any
/// reportable bundle exists.
pub fn status_report_reason_for(error: &Bpv7Error) -> ReasonCode {
    match error {
        Bpv7Error::Unsupported(_) => ReasonCode::BlockUnsupported,
        Bpv7Error::InvalidBPSec(
            bpsec::Error::UnrecognisedContext(_) | bpsec::Error::UnsupportedOperation,
        ) => ReasonCode::UnknownSecurityOperation,
        Bpv7Error::InvalidBPSec(
            bpsec::Error::DecryptionFailed | bpsec::Error::IntegrityCheckFailed,
        ) => ReasonCode::FailedSecurityOperation,
        _ => ReasonCode::BlockUnintelligible,
    }
}

/// The reception-reporting facts the header verification established
/// (RFC 9171 Section 5.6): the reason the reception assertion carries, and
/// whether a block's `report_on_failure` flag demands the report regardless
/// of the bundle-level receipt flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceptionReport {
    /// Reason "No additional information", emitted only when the bundle
    /// requests reception reports.
    Requested,
    /// An RFC 9172 Section 5.1.1 failure-drop was scheduled: reason "Failed
    /// security operation", still bundle-flag-gated.
    FailureDropped,
    /// A block's `report_on_failure` flag demands the report, with the
    /// carried reason.
    Demanded(ReasonCode),
}

impl ReceptionReport {
    /// The reason code the reception assertion carries.
    pub fn reason(&self) -> ReasonCode {
        match self {
            Self::Requested => ReasonCode::NoAdditionalInformation,
            Self::FailureDropped => ReasonCode::FailedSecurityOperation,
            Self::Demanded(reason) => *reason,
        }
    }

    /// Returns `true` if the report is emitted even when the bundle-level
    /// receipt flag is clear (RFC 9171 Section 5.6 Step 4).
    pub fn demanded(&self) -> bool {
        matches!(self, Self::Demanded(_))
    }
}

/// The reception report for a classification and the failure-drop outcome.
/// A failed security operation outranks an unknown one, which outranks an
/// unsupported block, in the report's one reason slot.
pub fn reception_report_for(
    classification: &Classification,
    failure_dropped: bool,
) -> ReceptionReport {
    let demanded =
        classification.report_unsupported_security || classification.report_unsupported_block;
    match (demanded, failure_dropped) {
        (false, false) => ReceptionReport::Requested,
        (false, true) => ReceptionReport::FailureDropped,
        (true, _) => ReceptionReport::Demanded(if failure_dropped {
            ReasonCode::FailedSecurityOperation
        } else if classification.report_unsupported_security {
            ReasonCode::UnknownSecurityOperation
        } else {
            ReasonCode::BlockUnsupported
        }),
    }
}

fn reported_drop(parsed: Parsed, error: &Bpv7Error) -> (Bpv7Bundle, ReceptionReport, ReasonCode) {
    let (classification, _) =
        classify_unsupported_and_verdict(&parsed.bundle.blocks, &parsed.bcbs, &parsed.bibs, &[]);
    (
        parsed.bundle,
        reception_report_for(&classification, false),
        status_report_reason_for(error),
    )
}

/// Validates a complete in-memory bundle under the provider's keys and
/// returns it. The decoded extension fields and the no-key facts are
/// discarded: the one caller, restart's stored-data re-check, tolerates a
/// key that has since rotated away.
pub fn parse_validate_with_provider<F>(
    data: Bytes,
    key_provider: F,
) -> Result<Bpv7Bundle, Bpv7Error>
where
    F: FnOnce(&Bpv7Bundle, &[u8]) -> Box<dyn KeySource>,
{
    let Parsed {
        data,
        mut bundle,
        bcbs: bcb_ops,
        bibs: mut bib_ops,
    } = parse::parse(data)?;
    let key_source = keys_for(&bcb_ops, &bib_ops, key_provider, &bundle, &data);

    classify_unsupported(&bundle.blocks, &bcb_ops, &bib_ops, &[])?;

    let mut decrypted = HashMap::new();
    let no_updates = HashMap::new();
    let facts = verify(
        &data,
        &*key_source,
        &mut bundle.blocks,
        &bcb_ops,
        &mut bib_ops,
        &mut decrypted,
        &no_updates,
    )?;
    if !facts.failed.is_empty() {
        return Err(bpsec::Error::DecryptionFailed.into());
    }

    extract_extension_block_fields(&data, &bundle.blocks, &decrypted).map(|_| bundle)
}

// A Bundle Age on an unclocked bundle is its only expiry signal, which
// every forwarder must increase (RFC 9171 Sections 4.4.2 and 5.4); a Hop
// Count's increment is a SHOULD (Section 4.4.3), so an unreadable one is
// forwarded unchanged.
fn is_liveness_critical(block_type: block::Type, is_clocked: bool) -> bool {
    !is_clocked && matches!(block_type, block::Type::BundleAge)
}

/// Rejects a bundle whose liveness-critical extension block could not be
/// decrypted for want of a key; `nokey` is `VerifyFacts::nokey_ext`.
pub fn reject_undecryptable_liveness(
    nokey: &[(u64, block::Type)],
    is_clocked: bool,
) -> Result<(), Bpv7Error> {
    if nokey
        .iter()
        .any(|(_, block_type)| is_liveness_critical(*block_type, is_clocked))
    {
        return Err(bpsec::Error::NoKey.into());
    }
    Ok(())
}

/// The result of the header pass: what the gate decides on, and what the
/// payload drain needs to finish.
pub struct HeaderVerify {
    /// The structural bundle, with BIB coverage stamped.
    pub bundle: Bpv7Bundle,
    /// The decoded extension fields.
    pub extensions: ExtensionFields,
    /// The blocks scheduled for removal at the output doors.
    pub to_remove: HashSet<u64>,
    /// The reception-reporting facts.
    pub report: ReceptionReport,
    /// One incremental verifier per BIB left targeting the not-yet-resident
    /// payload, with its BIB's block number. Begun here, where the `!Send`
    /// key source exists; only these `Send` verifiers cross the drain's
    /// awaits.
    pub deferred_verifiers: Vec<(u64, bib::Verifier)>,
}

impl HeaderVerify {
    /// The header-only early-reject reason: the lifetime has passed, or a
    /// Hop Count has reached its limit.
    pub fn gate_reason(&self, received_at: OffsetDateTime) -> Option<ReasonCode> {
        if expiry(&self.bundle.primary, self.extensions.age, received_at)
            <= OffsetDateTime::now_utc()
        {
            Some(ReasonCode::LifetimeExpired)
        } else if self
            .extensions
            .hop_count
            .as_ref()
            .is_some_and(|h| h.count > u64::from(h.limit.get()))
        {
            Some(ReasonCode::HopLimitExceeded)
        } else {
            None
        }
    }
}

// A bundle with no BCB or BIB consults no keys.
fn keys_for<F>(
    bcb_ops: &HashMap<u64, bcb::OperationSet>,
    bib_ops: &HashMap<u64, bib::OperationSet>,
    key_provider: F,
    bundle: &Bpv7Bundle,
    data: &[u8],
) -> Box<dyn KeySource>
where
    F: FnOnce(&Bpv7Bundle, &[u8]) -> Box<dyn KeySource>,
{
    if bcb_ops.is_empty() && bib_ops.is_empty() {
        Box::new(KeySet::EMPTY)
    } else {
        key_provider(bundle, data)
    }
}

/// An error from [`parse_headers`]. [`Cancelled`](Self::Cancelled) and
/// [`TooLarge`](Self::TooLarge) are the CLA's business: the transfer is not
/// acknowledged, or is refused. [`Invalid`](Self::Invalid) is an internal
/// drop of a completed transfer.
#[expect(
    clippy::large_enum_variant,
    reason = "the error carries the bundle back on the cold path"
)]
pub enum HeaderFailure {
    /// The producer went away before the bundle completed.
    Cancelled,
    /// The caller's size bound was crossed, by the accumulated stream or
    /// by the whole-bundle size the header chain declares.
    TooLarge {
        /// The accumulated or declared size.
        size: u64,
        /// The caller's bound.
        max: u64,
    },
    /// A structural or keyed-validation failure; `report` carries the
    /// recoverable bundle, the reception facts established before the
    /// failure, and the deletion reason, when the bundle ID survived.
    Invalid {
        /// The parse or verification failure.
        error: Bpv7Error,
        /// The report the CLA ingress door emits for the drop.
        report: Option<(Bpv7Bundle, ReceptionReport, ReasonCode)>,
    },
}

/// Drives the structural parser off the segment stream up to the parsed
/// header chain, holds the payload's first `peek` bytes, and runs the keyed
/// header verification over the resident bytes.
///
/// Returns the verified headers, the resident bytes, the payload tail the
/// caller drains (`None` when the bundle completed here), and the
/// header-region BCB operation sets for the ingress gate chain. `max_size`
/// bounds the resident bytes and, once the header chain parses, the
/// declared whole-bundle size.
#[expect(
    clippy::result_large_err,
    reason = "the error carries the bundle back on the cold path"
)]
pub async fn parse_headers<F>(
    stream: &mut dyn Receiver<Segment>,
    max_size: u64,
    peek: usize,
    key_provider: F,
) -> Result<
    (
        HeaderVerify,
        Bytes,
        Option<PayloadTail>,
        HashMap<u64, bcb::OperationSet>,
    ),
    HeaderFailure,
>
where
    F: FnOnce(&Bpv7Bundle, &[u8]) -> Box<dyn KeySource>,
{
    let mut parser = BundleParser::default();
    let mut arrival = Arrival {
        stream,
        total: 0,
        max: max_size,
    };
    let (parsed, headers, tail) = loop {
        let (bytes, last) = arrival.next().await?;
        match parser.push(bytes) {
            // No parsed headers, so no bundle ID to report: the RFC 9171
            // Section 4.1 discard.
            Ok(ParserProgress::NeedMore(n)) if last => {
                debug!("Truncated bundle: the stream ended inside its headers");
                return Err(HeaderFailure::Invalid {
                    error: CborError::NeedMoreData(n).into(),
                    report: None,
                });
            }
            Ok(ParserProgress::NeedMore(_)) => {}
            Ok(ParserProgress::Ready(whole)) => match parser.finish(whole.clone()) {
                Ok(parsed) => {
                    break (
                        await_final(&mut *arrival.stream, parsed, last).await?,
                        whole,
                        None,
                    );
                }
                Err(e) => {
                    debug!("Bundle BPSec structural validation failed: {e}");
                    return Err(HeaderFailure::Invalid {
                        error: e,
                        report: None,
                    });
                }
            },
            Ok(ParserProgress::Partial { consumed, tail }) if last => {
                let parsed = match parser.finish(consumed) {
                    Ok(parsed) => parsed,
                    Err(e) => {
                        debug!("Bundle BPSec structural validation failed: {e}");
                        return Err(HeaderFailure::Invalid {
                            error: e,
                            report: None,
                        });
                    }
                };
                return Err(tail_rejected_at_final(tail, parsed));
            }
            Ok(ParserProgress::Partial { consumed, tail }) => match parser.finish(consumed.clone())
            {
                Ok(parsed) => break (parsed, consumed, Some(tail)),
                Err(e) => {
                    debug!("Bundle BPSec structural validation failed: {e}");
                    return Err(HeaderFailure::Invalid {
                        error: e,
                        report: None,
                    });
                }
            },
            Err(e) => {
                debug!("Bundle structural parse failed: {e}");
                return Err(HeaderFailure::Invalid {
                    error: e,
                    report: None,
                });
            }
        }
    };

    // The header chain declares the whole wire size, so an over-size bundle
    // is refused before a payload byte is drained or keyed work is spent.
    let declared = parsed.bundle.encoded_len();
    if declared > max_size {
        return Err(HeaderFailure::TooLarge {
            size: declared,
            max: max_size,
        });
    }

    let (parsed, headers, tail) = match tail {
        Some(tail) => hold_peek(&mut arrival, parsed, headers, tail, peek).await?,
        None => (parsed, headers, None),
    };

    let Parsed {
        bundle,
        bcbs: bcb_ops,
        bibs: mut bib_ops,
        ..
    } = parsed;
    let key_source = keys_for(&bcb_ops, &bib_ops, key_provider, &bundle, &headers);
    match verify_headers(&headers, &*key_source, bundle, &bcb_ops, &mut bib_ops) {
        Ok(hv) => Ok((hv, headers, tail, bcb_ops)),
        Err((bundle, error, reception)) => {
            debug!("Invalid bundle received: {error}");
            let reason = status_report_reason_for(&error);
            Err(HeaderFailure::Invalid {
                error,
                report: Some((bundle, reception, reason)),
            })
        }
    }
}

// A bundle complete before the stream's `Final` commits only once the
// stream confirms the end: until then the producer can still abandon the
// transfer.
#[expect(
    clippy::result_large_err,
    reason = "the error carries the bundle back on the cold path"
)]
async fn await_final(
    stream: &mut dyn Receiver<Segment>,
    parsed: Parsed,
    mut ended: bool,
) -> Result<Parsed, HeaderFailure> {
    while !ended {
        match stream.recv().await {
            Ok(Segment::Next(b)) if b.is_empty() => {}
            Ok(Segment::Final(b)) if b.is_empty() => ended = true,
            Ok(_) => {
                debug!("Bytes follow a complete bundle");
                let error = Bpv7Error::AdditionalData;
                let report = Some(reported_drop(parsed, &error));
                return Err(HeaderFailure::Invalid { error, report });
            }
            Err(_) => {
                debug!("Bundle stream cancelled after a complete bundle");
                return Err(HeaderFailure::Cancelled);
            }
        }
    }
    Ok(parsed)
}

// The arrival as the header pass pulls it. Every return from the pass
// leaves exactly `total` bytes resident, so the payload drain continues the
// count from the resident bytes.
struct Arrival<'s> {
    stream: &'s mut dyn Receiver<Segment>,
    total: u64,
    max: u64,
}

impl Arrival<'_> {
    #[expect(
        clippy::result_large_err,
        reason = "the error carries the bundle back on the cold path"
    )]
    async fn next(&mut self) -> Result<(Bytes, bool), HeaderFailure> {
        let (bytes, last) = match self.stream.recv().await {
            Ok(Segment::Next(b)) => (b, false),
            Ok(Segment::Final(b)) => (b, true),
            Err(_) => {
                debug!("Bundle stream cancelled");
                return Err(HeaderFailure::Cancelled);
            }
        };
        self.total = self.total.saturating_add(bytes.len() as u64);
        if self.total > self.max {
            return Err(HeaderFailure::TooLarge {
                size: self.total,
                max: self.max,
            });
        }
        Ok((bytes, last))
    }
}

fn tail_rejected_at_final(tail: PayloadTail, parsed: Parsed) -> HeaderFailure {
    let error = tail
        .finish()
        .expect_err("a tail incomplete at `Final` is unfinished or failed");
    debug!("Payload block rejected at the stream's Final: {error}");
    let report = Some(reported_drop(parsed, &error));
    HeaderFailure::Invalid { error, report }
}

/// The payload block when its resident bytes are the payload's own prefix:
/// `None` for a payload a BCB covers, and for a fragment past the payload's
/// start.
pub fn peekable_payload(bundle: &Bpv7Bundle) -> Option<&Block> {
    let later_fragment = bundle
        .primary
        .id
        .fragment_info
        .as_ref()
        .is_some_and(|fragment| fragment.offset > 0);
    if later_fragment {
        return None;
    }
    bundle
        .blocks
        .get(&1)
        .filter(|payload| payload.bcb.is_none())
}

type Resident = (Parsed, Bytes, Option<PayloadTail>);

// Pulls segments until the payload's first `peek` bytes are resident, each
// fed to `tail` so a trailer failure is reported at once.
#[expect(
    clippy::result_large_err,
    reason = "the error carries the bundle back on the cold path"
)]
async fn hold_peek(
    arrival: &mut Arrival<'_>,
    mut parsed: Parsed,
    consumed: Bytes,
    mut tail: PayloadTail,
    peek: usize,
) -> Result<Resident, HeaderFailure> {
    // Compared in u64: the range is wire-derived.
    let held_to = peekable_payload(&parsed.bundle).map_or(0, |payload| {
        let body = payload.payload_range();
        body.start + (peek as u64).min(body.end - body.start)
    });
    if consumed.len() as u64 >= held_to {
        return Ok((parsed, consumed, Some(tail)));
    }
    // Dropping the parse's view of the buffer leaves `consumed` uniquely
    // held when the parser owned it, so the hold extends it in place.
    drop(take(&mut parsed.data));
    let mut held = consumed
        .try_into_mut()
        .unwrap_or_else(|consumed| BytesMut::from(&consumed[..]));
    loop {
        let (bytes, last) = arrival.next().await?;
        held.extend_from_slice(&bytes);
        match tail.push(&bytes) {
            Ok(true) => {
                let parsed = await_final(&mut *arrival.stream, parsed, last).await?;
                return Ok((parsed, held.freeze(), None));
            }
            Ok(false) if last => return Err(tail_rejected_at_final(tail, parsed)),
            Ok(false) if held.len() as u64 >= held_to => {
                return Ok((parsed, held.freeze(), Some(tail)));
            }
            Ok(false) => {}
            Err(error) => {
                debug!("Payload block rejected while holding the payload peek: {error}");
                let report = Some(reported_drop(parsed, &error));
                return Err(HeaderFailure::Invalid { error, report });
            }
        }
    }
}

// On a keyed failure the recoverable bundle rides the error with the
// reception facts established before it.
#[expect(
    clippy::result_large_err,
    reason = "the error carries the bundle back on the cold path"
)]
fn verify_headers(
    headers: &[u8],
    key_source: &dyn KeySource,
    bundle: Bpv7Bundle,
    bcb_ops: &HashMap<u64, bcb::OperationSet>,
    bib_ops: &mut HashMap<u64, bib::OperationSet>,
) -> Result<HeaderVerify, (Bpv7Bundle, Bpv7Error, ReceptionReport)> {
    let mut hv = HeaderVerify {
        bundle,
        extensions: ExtensionFields::default(),
        to_remove: HashSet::new(),
        report: ReceptionReport::Requested,
        deferred_verifiers: Vec::new(),
    };

    let verified = (|hv: &mut HeaderVerify| {
        // The report facts stand from here, so a rejection below still
        // honours a block's report demand (RFC 9171 Section 5.6 Step 4).
        let (classification, delete_bundle) =
            classify_unsupported_and_verdict(&hv.bundle.blocks, bcb_ops, bib_ops, &[]);
        hv.report = reception_report_for(&classification, false);
        if let Some(error) = delete_bundle {
            return Err(error);
        }

        hv.to_remove
            .extend(classification.unrecognised_deletable.iter().copied());
        for n in &classification.bib_deletable {
            hv.to_remove.insert(*n);
            bib_ops.remove(n);
        }

        let mut decrypted = HashMap::new();
        let to_update_seed: HashMap<u64, Vec<u8>> = HashMap::new();
        let facts = verify(
            headers,
            key_source,
            &mut hv.bundle.blocks,
            bcb_ops,
            bib_ops,
            &mut decrypted,
            &to_update_seed,
        )?;

        // RFC 9172 Section 5.1.1: a corrupt non-payload target is dropped
        // and the bundle forwarded; a corrupt payload, or a corrupt
        // liveness-critical target, which cannot be stripped and forwarded,
        // is fatal. Only the target is queued: naming a shared BCB would
        // strand its surviving co-target's ciphertext, which the output
        // doors' removal cascade refuses.
        let is_clocked = hv.bundle.primary.id.timestamp.is_clocked();
        for &target in &facts.failed {
            if target == 1
                || hv
                    .bundle
                    .blocks
                    .get(&target)
                    .is_some_and(|b| is_liveness_critical(b.block_type, is_clocked))
            {
                return Err(bpsec::Error::DecryptionFailed.into());
            }
            hv.to_remove.insert(target);
        }
        hv.report = reception_report_for(&classification, !facts.failed.is_empty());

        reject_undecryptable_liveness(&facts.nokey_ext, is_clocked)?;

        hv.extensions = extract_extension_block_fields(headers, &hv.bundle.blocks, &decrypted)?;

        hv.deferred_verifiers = begin_payload_verification(
            headers,
            key_source,
            &hv.bundle.blocks,
            &facts.deferred_bibs,
        )?;

        Ok::<_, Bpv7Error>(())
    })(&mut hv);

    match verified {
        Ok(()) => Ok(hv),
        Err(e) => Err((hv.bundle, e, hv.report)),
    }
}

// The BCB-decrypted plaintext when there is one, else the block's wire
// payload; `None` for an encrypted block with no plaintext or a payload not
// resident.
fn decode_field<T>(
    block: &Block,
    source: &[u8],
    decrypted: Option<&[u8]>,
) -> Result<Option<T>, Bpv7Error>
where
    T: FromCbor,
    T::Error: From<CborError>,
    Bpv7Error: From<T::Error>,
{
    match decrypted {
        Some(plaintext) => Ok(Some(parse_exact(plaintext)?)),
        None => block.extract(source),
    }
}

fn extract_extension_block_fields<V: AsRef<[u8]>>(
    data: &[u8],
    blocks: &HashMap<u64, Block>,
    decrypted_data: &HashMap<u64, V>,
) -> Result<ExtensionFields, Bpv7Error> {
    let mut out = ExtensionFields::default();
    for (&block_number, target_block) in blocks {
        let decrypted = decrypted_data.get(&block_number).map(AsRef::as_ref);
        match target_block.block_type {
            block::Type::PreviousNode => {
                out.previous_node = decode_field(target_block, data, decrypted)?;
            }
            block::Type::BundleAge => {
                out.age = decode_field::<BundleAge>(target_block, data, decrypted)?.map(Into::into);
            }
            block::Type::HopCount => {
                out.hop_count = decode_field(target_block, data, decrypted)?;
            }
            _ => {}
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "rfc9173")]
    use core::num::NonZeroU8;
    use core::sync::atomic::{AtomicUsize, Ordering};

    use hardy_async::channel::{self, bounded};
    use hardy_bpv7::{
        block::Flags,
        builder::Builder,
        bundle::FragmentInfo,
        creation_timestamp::CreationTimestamp,
        editor::{Chunk, Editor},
    };
    #[cfg(feature = "rfc9173")]
    use hardy_bpv7::{
        bpsec::{
            // Aliased: the encryptor's and the signer's contexts both meet here.
            encryptor::{Context as EncryptorContext, Encryptor},
            key::{self, EncAlgorithm, Key, KeyAlgorithm, Operation},
            signer::{Context as SignerContext, Signer},
        },
        hop_info::HopInfo,
    };
    use hex_literal::hex;
    #[cfg(feature = "rfc9173")]
    use rand::{TryRng, rngs::SysRng};

    use super::*;

    // The RFC 9173 Appendix A.4 vector: one BCB (block 2) covers both the
    // encrypted BIB (block 3) and the payload (block 1). Corrupting the BIB
    // schedules only the BIB for the failure-drop; the shared BCB survives.
    #[cfg(feature = "rfc9173")]
    #[tokio::test]
    async fn multi_target_bcb_failure_drop_survives_ingress() {
        let mut data = hex!(
            "9f88070000820282010282028202018202820201820018281a000f4240850b0300
             005846438ed6208eb1c1ffb94d952175167df0902902064a2983910c4fb2340790bf
             420a7d1921d5bf7c4721e02ab87a93ab1e0b75cf62e4948727c8b5dae46ed2af0543
             9b88029191850c0201005849820301020182028202018382014c5477656c76653132
             313231328202038204078281820150220ffc45c8a901999ecc60991dd78b29818201
             50d2c51cb2481792dae8b21d848cede99b8501010000582390eab6457593379298a8
             724e16e61f837488e127212b59ac91f8a86287b7d07630a122ff"
        )
        .to_vec();
        // The block-3 body is the 70-byte string after its `58 46` header.
        let pos = data
            .windows(2)
            .position(|w| w == hex!("5846"))
            .expect("BIB body header present")
            + 2;
        data[pos] ^= 0x01;

        // The Appendix A keys, pinned by the vector's bytes.
        fn keys() -> Box<dyn KeySource> {
            Box::new(KeySet::new(vec![
                Key {
                    key_type: key::Type::octet_sequence(hex!("1a2b1a2b1a2b1a2b1a2b1a2b1a2b1a2b")),
                    key_algorithm: Some(KeyAlgorithm::HS384),
                    enc_algorithm: None,
                    operations: Some([Operation::Verify].into_iter().collect()),
                    id: Some("ipn:2.1".into()),
                    key_use: None,
                },
                Key {
                    key_type: key::Type::octet_sequence(
                        b"qwertyuiopasdfghqwertyuiopasdfgh".as_slice(),
                    ),
                    key_algorithm: None,
                    enc_algorithm: Some(EncAlgorithm::A256GCM),
                    operations: Some([Operation::Decrypt].into_iter().collect()),
                    id: Some("ipn:2.1".into()),
                    key_use: None,
                },
            ]))
        }

        let (tx, mut rx) = bounded(1);
        tx.send(Segment::Final(Bytes::from(data)))
            .await
            .expect("channel open");

        let Ok((hv, _headers, tail, _)) = parse_headers(&mut rx, 1 << 20, 0, |_, _| keys()).await
        else {
            panic!("headers must verify: only the corrupt BIB target fails");
        };
        assert!(tail.is_none(), "the small bundle is fully resident");
        assert!(
            hv.deferred_verifiers.is_empty(),
            "a resident bundle defers no BIB"
        );
        let mut to_remove: Vec<u64> = hv.to_remove.iter().copied().collect();
        to_remove.sort_unstable();
        assert_eq!(to_remove, vec![3], "only the corrupt target is scheduled");
        assert!(
            hv.bundle.blocks.contains_key(&3),
            "no editing on input: the corrupt block is still present in the stored bundle"
        );
        assert!(
            hv.bundle.blocks.contains_key(&2),
            "shared BCB retained as received"
        );
        assert!(hv.bundle.blocks.contains_key(&1), "payload survives");
    }

    // A peer's bundle whose Hop Count is BCB-encrypted under a generated
    // key: the bytes, the Hop Count's block number, and the key.
    #[cfg(feature = "rfc9173")]
    fn encrypted_hop_count_bundle() -> (Bytes, u64, Key) {
        let mut key_bytes = vec![0u8; 32];
        SysRng.try_fill_bytes(&mut key_bytes).unwrap();
        let key = Key {
            key_type: key::Type::octet_sequence(key_bytes),
            key_algorithm: None,
            enc_algorithm: Some(EncAlgorithm::A256GCM),
            operations: Some(
                [Operation::Encrypt, Operation::Decrypt]
                    .into_iter()
                    .collect(),
            ),
            id: Some("ipn:2.1".into()),
            key_use: None,
        };

        let (built, data) =
            Builder::new("ipn:0.2.1".parse().unwrap(), "ipn:0.3.99".parse().unwrap())
                .with_hop_count(&HopInfo {
                    limit: NonZeroU8::new(64).unwrap(),
                    count: 1,
                })
                .with_payload(b"payload".as_slice().into())
                .build(CreationTimestamp::now())
                .unwrap();
        let hop_block = *built
            .blocks
            .iter()
            .find(|(_, b)| matches!(b.block_type, block::Type::HopCount))
            .expect("builder emitted the Hop Count block")
            .0;

        let encrypted = Bytes::from(
            Encryptor::new(&built, &data)
                .encrypt_block(
                    hop_block,
                    EncryptorContext::AES_GCM(Default::default()),
                    "ipn:0.2.1".parse().unwrap(),
                    &key,
                )
                .map_err(|(_, e)| e)
                .expect("encrypt the Hop Count block")
                .rebuild()
                .expect("rebuild the encrypted bundle"),
        );
        (encrypted, hop_block, key)
    }

    // RFC 9171 Section 4.4.3: a Hop Count's increment is a SHOULD, so an
    // undecryptable one passes unread; only an unclocked Bundle Age is
    // fatal.
    #[cfg(feature = "rfc9173")]
    #[tokio::test]
    async fn nokey_hop_count_passes_ingress_unread() {
        let (encrypted, hop_block, _) = encrypted_hop_count_bundle();

        let (tx, mut rx) = bounded(1);
        tx.send(Segment::Final(encrypted.clone()))
            .await
            .expect("channel open");
        let Ok((hv, ..)) = parse_headers(&mut rx, 1 << 20, 0, bpsec::no_keys).await else {
            panic!("an undecryptable Hop Count must pass the header pass");
        };
        assert!(hv.extensions.hop_count.is_none(), "the count is unread");
        assert!(
            !hv.to_remove.contains(&hop_block),
            "the block is forwarded intact"
        );

        parse_validate_with_provider(encrypted, bpsec::no_keys)
            .expect("validate tolerates an undecryptable Hop Count");
        assert!(matches!(
            reject_undecryptable_liveness(&[(hop_block, block::Type::HopCount)], true),
            Ok(())
        ));
        assert!(matches!(
            reject_undecryptable_liveness(&[(hop_block, block::Type::HopCount)], false),
            Ok(())
        ));

        let age_fact = [(9, block::Type::BundleAge)];
        assert!(matches!(
            reject_undecryptable_liveness(&age_fact, true),
            Ok(())
        ));
        assert!(matches!(
            reject_undecryptable_liveness(&age_fact, false),
            Err(Bpv7Error::InvalidBPSec(bpsec::Error::NoKey))
        ));
    }

    // RFC 9171 Section 5.6 Step 4: a block's `report_on_failure` demand
    // survives a keyed failure on another block.
    #[cfg(feature = "rfc9173")]
    #[tokio::test]
    async fn a_keyed_failure_keeps_the_block_facts() {
        let mut k = vec![0u8; 32];
        SysRng.try_fill_bytes(&mut k).unwrap();
        let key = Key {
            key_type: key::Type::octet_sequence(k),
            key_algorithm: Some(KeyAlgorithm::HS256),
            enc_algorithm: None,
            operations: Some([Operation::Sign, Operation::Verify].into_iter().collect()),
            id: None,
            key_use: None,
        };

        let (_, data) = Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
            .add_extension_block(block::Type::Unrecognised(777))
            .unwrap()
            .build(b"signed".as_slice().into())
            .add_extension_block(block::Type::Unrecognised(999))
            .unwrap()
            .with_flags(Flags {
                report_on_failure: true,
                ..Default::default()
            })
            .build(b"unknown".as_slice().into())
            .with_payload(b"payload".as_slice().into())
            .build(CreationTimestamp::now())
            .unwrap();
        let built = parse::parse(Bytes::from(data)).unwrap();
        let signed_block = *built
            .bundle
            .blocks
            .iter()
            .find(|(_, b)| matches!(b.block_type, block::Type::Unrecognised(777)))
            .expect("the 777 block is present")
            .0;
        let signed = Signer::new(&built.bundle, &built.data)
            .sign_block(
                signed_block,
                SignerContext::HMAC_SHA2(Default::default()),
                "ipn:1.2".parse().unwrap(),
                &key,
            )
            .map_err(|(_, e)| e)
            .expect("sign the 777 block")
            .rebuild()
            .expect("rebuild the signed bundle");

        let at = parse::parse(Bytes::copy_from_slice(&signed))
            .unwrap()
            .bundle
            .blocks
            .get(&signed_block)
            .expect("the signed block is present")
            .payload_range()
            .start as usize;
        let mut tampered = signed.to_vec();
        tampered[at] ^= 0xFF;

        let (tx, mut rx) = bounded(1);
        tx.send(Segment::Final(Bytes::from(tampered)))
            .await
            .expect("channel open");
        let keys = move |_: &Bpv7Bundle, _: &[u8]| -> Box<dyn KeySource> {
            Box::new(KeySet::new(vec![key]))
        };
        let Err(HeaderFailure::Invalid {
            report: Some((_, reception, reason)),
            ..
        }) = parse_headers(&mut rx, 1 << 20, 0, keys).await
        else {
            panic!("a failed BIB must reject the bundle with a report");
        };
        assert_eq!(
            reception,
            ReceptionReport::Demanded(ReasonCode::BlockUnsupported)
        );
        assert_eq!(reason, ReasonCode::FailedSecurityOperation);
    }

    // RFC 9172 Section 5.1.1: a Hop Count whose ciphertext fails
    // authentication is scheduled for removal and the bundle survives.
    #[cfg(feature = "rfc9173")]
    #[tokio::test]
    async fn corrupt_hop_count_is_scheduled_for_removal() {
        fn keys(key: &Key) -> Box<dyn KeySource> {
            Box::new(KeySet::new(vec![key.clone()]))
        }

        let (encrypted, hop_block, key) = encrypted_hop_count_bundle();
        let target = parse::parse(encrypted.clone()).unwrap().bundle.blocks[&hop_block].clone();
        let last = usize::try_from(target.payload_range().end).unwrap() - 1;
        let mut data = encrypted.to_vec();
        data[last] ^= 0x01;

        let (tx, mut rx) = bounded(1);
        tx.send(Segment::Final(Bytes::from(data)))
            .await
            .expect("channel open");
        let Ok((hv, ..)) = parse_headers(&mut rx, 1 << 20, 0, |_, _| keys(&key)).await else {
            panic!("a corrupt Hop Count must not be fatal");
        };
        assert!(
            hv.to_remove.contains(&hop_block),
            "the corrupt Hop Count is scheduled for the failure-drop"
        );
        assert_eq!(hv.report, ReceptionReport::FailureDropped);
    }

    #[test]
    fn reception_report_precedence() {
        let mut c = Classification::default();
        assert_eq!(reception_report_for(&c, false), ReceptionReport::Requested);
        assert_eq!(
            reception_report_for(&c, true),
            ReceptionReport::FailureDropped
        );
        c.report_unsupported_block = true;
        assert_eq!(
            reception_report_for(&c, false),
            ReceptionReport::Demanded(ReasonCode::BlockUnsupported)
        );
        c.report_unsupported_security = true;
        assert_eq!(
            reception_report_for(&c, false),
            ReceptionReport::Demanded(ReasonCode::UnknownSecurityOperation)
        );
        assert_eq!(
            reception_report_for(&c, true),
            ReceptionReport::Demanded(ReasonCode::FailedSecurityOperation)
        );
    }

    #[test]
    fn security_errors_map_to_rfc9172_reasons() {
        assert_eq!(
            status_report_reason_for(&Bpv7Error::Unsupported(2)),
            ReasonCode::BlockUnsupported
        );
        assert_eq!(
            status_report_reason_for(&bpsec::Error::UnrecognisedContext(99).into()),
            ReasonCode::UnknownSecurityOperation
        );
        assert_eq!(
            status_report_reason_for(&bpsec::Error::UnsupportedOperation.into()),
            ReasonCode::UnknownSecurityOperation
        );
        assert_eq!(
            status_report_reason_for(&bpsec::Error::DecryptionFailed.into()),
            ReasonCode::FailedSecurityOperation
        );
        assert_eq!(
            status_report_reason_for(&bpsec::Error::IntegrityCheckFailed.into()),
            ReasonCode::FailedSecurityOperation
        );
        assert_eq!(
            status_report_reason_for(&bpsec::Error::NoKey.into()),
            ReasonCode::BlockUnintelligible
        );
    }

    fn small_bundle() -> (Bpv7Bundle, Bytes) {
        let (bundle, data) = Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
            .with_payload(b"complete at head".as_slice().into())
            .build(CreationTimestamp::now())
            .unwrap();
        (bundle, Bytes::from(data))
    }

    // A stream whose producer has gone away once `segments` are drained.
    async fn stream_of(segments: Vec<Segment>) -> channel::Receiver<Segment> {
        let (tx, rx) = bounded(segments.len());
        for segment in segments {
            tx.send(segment).await.expect("channel open");
        }
        rx
    }

    #[tokio::test]
    async fn header_pass_skips_keys_without_bpsec() {
        let calls = AtomicUsize::new(0);
        let provider = |_: &Bpv7Bundle, _: &[u8]| -> Box<dyn KeySource> {
            calls.fetch_add(1, Ordering::Relaxed);
            Box::new(KeySet::EMPTY)
        };
        let (_, data) = small_bundle();
        let mut rx = stream_of(vec![Segment::Final(data)]).await;
        let Ok(_) = parse_headers(&mut rx, 1 << 20, 0, provider).await else {
            panic!("a plain bundle passes the header pass");
        };
        assert_eq!(calls.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn complete_at_head_commits_at_final() {
        let (_, data) = small_bundle();
        let mut rx = stream_of(vec![
            Segment::Next(data.clone()),
            Segment::Next(Bytes::new()),
            Segment::Final(Bytes::new()),
        ])
        .await;

        let Ok((_, headers, tail, _)) = parse_headers(&mut rx, 1 << 20, 0, bpsec::no_keys).await
        else {
            panic!("a bundle confirmed by `Final` must pass the header pass");
        };
        assert_eq!(headers, data, "the whole bundle is resident");
        assert!(tail.is_none(), "nothing is left to drain");
    }

    #[tokio::test]
    async fn complete_at_head_without_final_is_cancelled() {
        let (_, data) = small_bundle();
        let mut rx = stream_of(vec![Segment::Next(data)]).await;

        assert!(matches!(
            parse_headers(&mut rx, 1 << 20, 0, bpsec::no_keys).await,
            Err(HeaderFailure::Cancelled)
        ));
    }

    #[tokio::test]
    async fn bytes_after_a_complete_bundle_are_invalid() {
        let (bundle, data) = small_bundle();
        let mut rx = stream_of(vec![
            Segment::Next(data),
            Segment::Final(Bytes::from_static(&[0x00])),
        ])
        .await;

        let Err(HeaderFailure::Invalid {
            report: Some((reported, _, reason)),
            ..
        }) = parse_headers(&mut rx, 1 << 20, 0, bpsec::no_keys).await
        else {
            panic!("trailing bytes must reject the bundle with a report");
        };
        assert_eq!(
            reported.primary.id, bundle.primary.id,
            "the report names the bundle"
        );
        assert_eq!(reason, ReasonCode::BlockUnintelligible);
    }

    // A small bundle carrying an unrecognised block flagged
    // `report_on_failure` (RFC 9171 Section 5.6 Step 4).
    fn report_flagged_bundle() -> Bytes {
        let (_, data) = Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
            .add_extension_block(block::Type::Unrecognised(999))
            .unwrap()
            .with_flags(Flags {
                report_on_failure: true,
                ..Default::default()
            })
            .build(b"unknown".as_slice().into())
            .with_payload(b"complete at head".as_slice().into())
            .build(CreationTimestamp::now())
            .unwrap();
        Bytes::from(data)
    }

    #[tokio::test]
    async fn bytes_after_a_complete_bundle_keep_the_block_facts() {
        let mut rx = stream_of(vec![
            Segment::Next(report_flagged_bundle()),
            Segment::Final(Bytes::from_static(&[0x00])),
        ])
        .await;

        let Err(HeaderFailure::Invalid {
            report: Some((_, reception, reason)),
            ..
        }) = parse_headers(&mut rx, 1 << 20, 0, bpsec::no_keys).await
        else {
            panic!("trailing bytes must reject the bundle with a report");
        };
        assert_eq!(
            reception,
            ReceptionReport::Demanded(ReasonCode::BlockUnsupported)
        );
        assert_eq!(reason, ReasonCode::BlockUnintelligible);
    }

    #[tokio::test]
    async fn a_short_final_is_reported_with_the_block_facts() {
        let data = report_flagged_bundle();
        // Four bytes short: inside the payload's CRC-32 trailer.
        let mut rx = stream_of(vec![Segment::Final(data.slice(..data.len() - 4))]).await;

        let Err(HeaderFailure::Invalid {
            report: Some((_, reception, reason)),
            ..
        }) = parse_headers(&mut rx, 1 << 20, 0, bpsec::no_keys).await
        else {
            panic!("a short Final must reject the bundle with a report");
        };
        assert_eq!(
            reception,
            ReceptionReport::Demanded(ReasonCode::BlockUnsupported)
        );
        assert_eq!(reason, ReasonCode::BlockUnintelligible);
    }

    // A bundle whose 1000-byte payload counts up from 0, and the offset its
    // payload's data starts at.
    fn peek_bundle() -> (Bytes, usize) {
        let payload: Vec<u8> = (0..1000_u32).map(|i| i as u8).collect();
        let (bundle, data) = Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
            .with_payload(payload.as_slice().into())
            .build(CreationTimestamp::now())
            .unwrap();
        let start = bundle.blocks[&1].payload_range().start as usize;
        (Bytes::from(data), start)
    }

    // `data` as a first segment ending where the payload's data starts,
    // then `size`-byte segments, the last of them `Final`.
    fn segmented(data: &Bytes, start: usize, size: usize) -> Vec<Segment> {
        let mut segments = vec![Segment::Next(data.slice(..start))];
        let mut at = start;
        while at < data.len() {
            let end = (at + size).min(data.len());
            segments.push(Segment::Next(data.slice(at..end)));
            at = end;
        }
        if let Some(Segment::Next(last)) = segments.pop() {
            segments.push(Segment::Final(last));
        }
        segments
    }

    // `segments` with the bytes of its `Final` moved to a `Next`, closed by
    // an empty `Final`.
    fn final_apart(mut segments: Vec<Segment>) -> Vec<Segment> {
        let Some(Segment::Final(last)) = segments.pop() else {
            unreachable!("segmented ends in a Final");
        };
        segments.push(Segment::Next(last));
        segments.push(Segment::Final(Bytes::new()));
        segments
    }

    // The segments a header pass left for the drain.
    async fn left(rx: &mut channel::Receiver<Segment>) -> usize {
        let mut n = 0;
        while rx.recv().await.is_ok() {
            n += 1;
        }
        n
    }

    #[tokio::test]
    async fn the_header_pass_holds_the_payload_peek() {
        let (data, start) = peek_bundle();
        let segments = segmented(&data, start, 100);
        let count = segments.len();
        let mut rx = stream_of(segments).await;

        let Ok((_, headers, tail, _)) = parse_headers(&mut rx, 1 << 20, 150, bpsec::no_keys).await
        else {
            panic!("a peeked bundle must pass the header pass");
        };
        assert!(tail.is_some(), "the payload is still arriving");
        assert_eq!(headers.len(), start + 200, "two 100-byte segments hold 150");
        assert_eq!(
            headers[..],
            data[..start + 200],
            "the held bytes are the bundle's"
        );
        assert_eq!(
            left(&mut rx).await,
            count - 3,
            "no segment past the peek is pulled"
        );
    }

    #[tokio::test]
    async fn no_peek_pulls_nothing_past_the_payload_header() {
        let (data, start) = peek_bundle();
        let segments = segmented(&data, start, 100);
        let count = segments.len();
        let mut rx = stream_of(segments).await;

        let Ok((_, headers, tail, _)) = parse_headers(&mut rx, 1 << 20, 0, bpsec::no_keys).await
        else {
            panic!("the header pass must pass");
        };
        assert!(tail.is_some());
        assert_eq!(headers.len(), start);
        assert_eq!(left(&mut rx).await, count - 1);
    }

    #[tokio::test]
    async fn a_peek_covering_the_payload_holds_its_body() {
        let (data, start) = peek_bundle();
        let mut rx = stream_of(segmented(&data, start, 100)).await;

        let Ok((_, headers, tail, _)) = parse_headers(&mut rx, 1 << 20, 4096, bpsec::no_keys).await
        else {
            panic!("a peeked bundle must pass the header pass");
        };
        assert!(tail.is_some(), "the trailer is still to come");
        assert_eq!(headers[..], data[..start + 1000], "the body is resident");
    }

    #[tokio::test]
    async fn a_peek_completing_the_bundle_holds_it_whole() {
        let (data, start) = peek_bundle();
        for (shape, segments) in [
            ("completing Final", segmented(&data, start, 300)),
            (
                "Next then empty Final",
                final_apart(segmented(&data, start, 300)),
            ),
        ] {
            let mut rx = stream_of(segments).await;

            let Ok((_, headers, tail, _)) =
                parse_headers(&mut rx, 1 << 20, 4096, bpsec::no_keys).await
            else {
                panic!("{shape}: a complete bundle confirmed by `Final` must pass");
            };
            assert!(tail.is_none(), "{shape}: nothing is left to drain");
            assert_eq!(headers, data, "{shape}");
            assert_eq!(
                left(&mut rx).await,
                0,
                "{shape}: the pass pulls the `Final`"
            );
        }
    }

    #[tokio::test]
    async fn a_peek_completing_the_bundle_still_waits_for_final() {
        let (data, start) = peek_bundle();
        let mut rx = stream_of(vec![
            Segment::Next(data.slice(..start)),
            Segment::Next(data.slice(start..)),
        ])
        .await;

        assert!(matches!(
            parse_headers(&mut rx, 1 << 20, 4096, bpsec::no_keys).await,
            Err(HeaderFailure::Cancelled)
        ));
    }

    #[cfg(feature = "rfc9173")]
    #[tokio::test]
    async fn a_bcb_covered_payload_holds_no_peek() {
        let mut key_bytes = vec![0u8; 32];
        SysRng.try_fill_bytes(&mut key_bytes).unwrap();
        let key = Key {
            key_type: key::Type::octet_sequence(key_bytes),
            key_algorithm: None,
            enc_algorithm: Some(EncAlgorithm::A256GCM),
            operations: Some([Operation::Encrypt].into_iter().collect()),
            id: None,
            key_use: None,
        };
        let (built, data) = Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
            .with_payload(vec![0xA5_u8; 1000].as_slice().into())
            .build(CreationTimestamp::now())
            .unwrap();
        let encrypted = Bytes::from(
            Encryptor::new(&built, &data)
                .encrypt_block(
                    1,
                    EncryptorContext::AES_GCM(Default::default()),
                    "ipn:1.2".parse().unwrap(),
                    &key,
                )
                .map_err(|(_, e)| e)
                .expect("encrypt the payload")
                .rebuild()
                .expect("rebuild the encrypted bundle"),
        );
        let start = parse::parse(encrypted.clone()).unwrap().bundle.blocks[&1]
            .payload_range()
            .start as usize;
        let segments = segmented(&encrypted, start, 100);
        let count = segments.len();
        let mut rx = stream_of(segments).await;

        let Ok((_, headers, tail, _)) = parse_headers(&mut rx, 1 << 20, 4096, bpsec::no_keys).await
        else {
            panic!("an encrypted payload must pass the header pass");
        };
        assert!(tail.is_some());
        assert_eq!(
            headers.len(),
            start,
            "nothing is held past the payload header"
        );
        assert_eq!(left(&mut rx).await, count - 1);
    }

    // `data` rebuilt as a fragment whose payload starts at `offset` of a
    // 4000-byte ADU.
    fn as_fragment(data: &Bytes, offset: u64) -> Bytes {
        let parsed = parse::parse(data.clone()).unwrap();
        let chunks = Editor::new(&parsed.bundle, data)
            .with_fragment_info(Some(FragmentInfo {
                offset,
                total_adu_length: 4000,
            }))
            .map_err(|(_, e)| e)
            .expect("set the fragment info")
            .rebuild()
            .expect("rebuild the fragment");
        Bytes::from(Chunk::flatten(chunks, data).into_vec())
    }

    #[tokio::test]
    async fn only_a_first_fragment_holds_the_peek() {
        let (data, _) = peek_bundle();
        for (offset, holds) in [(0, true), (2000, false)] {
            let fragment = as_fragment(&data, offset);
            let start = parse::parse(fragment.clone()).unwrap().bundle.blocks[&1]
                .payload_range()
                .start as usize;
            let mut rx = stream_of(segmented(&fragment, start, 100)).await;

            let Ok((_, headers, tail, _)) =
                parse_headers(&mut rx, 1 << 20, 150, bpsec::no_keys).await
            else {
                panic!("a fragment must pass the header pass");
            };
            assert!(tail.is_some());
            assert_eq!(
                headers.len() > start,
                holds,
                "offset {offset}: the peek is held only for the first fragment"
            );
        }
    }

    #[tokio::test]
    async fn a_final_inside_the_peek_is_reported() {
        let (data, start) = peek_bundle();
        let short = data.slice(..start + 500);
        let mut rx = stream_of(segmented(&short, start, 100)).await;

        let Err(HeaderFailure::Invalid {
            report: Some((_, _, reason)),
            ..
        }) = parse_headers(&mut rx, 1 << 20, 4096, bpsec::no_keys).await
        else {
            panic!("a short Final inside the peek must reject the bundle with a report");
        };
        assert_eq!(reason, ReasonCode::BlockUnintelligible);
    }

    #[tokio::test]
    async fn a_crc_mismatch_inside_the_peek_is_reported() {
        let (data, start) = peek_bundle();
        let mut bad = data.to_vec();
        bad[start + 10] ^= 0x01;
        let bad = Bytes::from(bad);
        let mut rx = stream_of(final_apart(segmented(&bad, start, 300))).await;

        let Err(HeaderFailure::Invalid {
            report: Some((_, _, reason)),
            ..
        }) = parse_headers(&mut rx, 1 << 20, 4096, bpsec::no_keys).await
        else {
            panic!("a CRC mismatch inside the peek must reject the bundle with a report");
        };
        assert_eq!(reason, ReasonCode::BlockUnintelligible);
        assert_eq!(left(&mut rx).await, 1, "the empty `Final` is left unpulled");
    }

    #[tokio::test]
    async fn an_oversize_declaration_refuses_before_the_peek() {
        let (data, start) = peek_bundle();
        let segments = segmented(&data, start, 100);
        let count = segments.len();
        let mut rx = stream_of(segments).await;
        let bound = (start + 150) as u64;

        assert!(matches!(
            parse_headers(&mut rx, bound, 4096, bpsec::no_keys).await,
            Err(HeaderFailure::TooLarge { size, max }) if size == data.len() as u64 && max == bound
        ));
        assert_eq!(
            left(&mut rx).await,
            count - 1,
            "nothing is pulled past the payload header"
        );
    }

    #[tokio::test]
    async fn a_stream_cancelled_inside_the_peek_is_cancelled() {
        let (data, start) = peek_bundle();
        let mut rx = stream_of(vec![
            Segment::Next(data.slice(..start)),
            Segment::Next(data.slice(start..start + 100)),
        ])
        .await;

        assert!(matches!(
            parse_headers(&mut rx, 1 << 20, 4096, bpsec::no_keys).await,
            Err(HeaderFailure::Cancelled)
        ));
    }

    // A payload head declaring 8 GiB refuses from the head alone, with the
    // full declaration carried in u64.
    #[tokio::test]
    async fn a_declaration_beyond_32_bits_refuses_at_the_header_pass() {
        let (data, start) = peek_bundle();

        assert_eq!(data[start - 3..start], hex!("59 03 E8"));
        let mut head = data[..start - 3].to_vec();
        head.extend_from_slice(&hex!("5B 00 00 00 02 00 00 00 00"));
        let mut rx = stream_of(vec![Segment::Next(Bytes::from(head))]).await;

        let Err(HeaderFailure::TooLarge { size, max }) =
            parse_headers(&mut rx, 1 << 20, 0, bpsec::no_keys).await
        else {
            panic!("an over-declared bundle must refuse");
        };
        // The bundle as built, less its 1000 payload bytes, with the head six
        // bytes longer, plus the 8 GiB declared.
        let declared = u64::try_from(data.len() - 1000 + 6).unwrap() + (8 << 30);
        assert_eq!(size, declared, "the declared wire size is reported");
        assert!(size > u64::from(u32::MAX));
        assert_eq!(max, 1 << 20);
    }
}
