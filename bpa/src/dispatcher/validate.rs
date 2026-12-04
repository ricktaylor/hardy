//! The validating decorator for a received bundle's segment stream.
//! [`parse_headers`](crate::bundle::parse::parse_headers) hands back the
//! resident prefix, a [`PayloadTail`] continuation and one
//! [`bib::Verifier`] per deferred payload BIB; a [`ValidatingReceiver`]
//! marries them to the arrival's stream, so the drain through
//! `Store::save_stream` is validation-blind and `finish` settles the
//! verdict.

use hardy_async::async_trait;
// The wire-format error is aliased beside thiserror's `Error` derive (C20).
use hardy_bpv7::{Error as Bpv7Error, bpsec::bib, parse::PayloadTail, status_report::ReasonCode};
use thiserror::Error;

use crate::{
    Bytes,
    bundle::parse,
    cla::Segment,
    stream::{Receiver, RecvError},
};

/// The reason a [`ValidatingReceiver`] rejected the payload's bytes.
#[derive(Debug, Error)]
pub enum ValidationFailure {
    /// The stream ended before its `Final`: a resend may complete it, so
    /// the transfer is refused.
    #[error("the stream ended before its final segment")]
    Truncated,
    /// The transfer is complete but the bundle unacceptable: accepted and
    /// dropped, never refused.
    #[error("invalid payload bytes: {0}")]
    Invalid(Bpv7Error),
    /// A deferred payload BIB failed integrity over the streamed body
    /// (RFC 9172 Section 5.1.1), so the bundle is accepted and dropped.
    #[error("deferred payload BIB {bib} failed integrity over the streamed body")]
    IntegrityFailed { bib: u64 },
}

impl ValidationFailure {
    /// `None` for [`Truncated`](Self::Truncated): a refused transfer is
    /// never reported.
    pub fn reason_code(&self) -> Option<ReasonCode> {
        match self {
            Self::Truncated => None,
            Self::Invalid(error) => Some(parse::status_report_reason_for(error)),
            Self::IntegrityFailed { .. } => Some(ReasonCode::FailedSecurityOperation),
        }
    }
}

enum Progress {
    Open,
    Final,
    Failed(ValidationFailure),
}

/// Yields the resident head first, then feeds each streamed segment to the
/// [`PayloadTail`] and the deferred verifiers before passing it on. A bad
/// byte surfaces as a failed pull, categorised by `finish`.
pub struct ValidatingReceiver<'a> {
    inner: &'a mut dyn Receiver<Segment>,
    /// Validated by the header pass and never absorbed. May include payload
    /// bytes, or the whole bundle.
    head: Option<Bytes>,
    /// `None` when the bundle arrived complete in `head`: the inner stream
    /// is never pulled.
    tail: Option<PayloadTail>,
    /// Each paired with its block number for failure attribution.
    verifiers: Vec<(u64, bib::Verifier)>,
    progress: Progress,
}

impl<'a> ValidatingReceiver<'a> {
    /// Absorbs `head[payload_start..]` into the verifiers, as the
    /// `PayloadTail` already was in the header pass. A `tail` that already
    /// failed on the resident bytes reports it at the first absorbed
    /// segment.
    pub fn new(
        inner: &'a mut dyn Receiver<Segment>,
        tail: Option<PayloadTail>,
        mut verifiers: Vec<(u64, bib::Verifier)>,
        head: Bytes,
        payload_start: usize,
    ) -> Self {
        for (_, verifier) in &mut verifiers {
            verifier.update(&head[payload_start..]);
        }
        Self {
            inner,
            head: Some(head),
            tail,
            verifiers,
            progress: Progress::Open,
        }
    }

    pub fn finish(self) -> Result<(), ValidationFailure> {
        match (self.progress, self.tail) {
            (Progress::Failed(failure), _) => return Err(failure),
            (_, None) => {}
            // A short bundle in a complete transfer is invalid, not
            // truncated, so the peer does not resend it.
            (Progress::Final, Some(tail)) => tail.finish().map_err(ValidationFailure::Invalid)?,
            // Before `Final` the transfer is unconfirmed, whatever the tail's
            // phase.
            (Progress::Open, Some(_)) => return Err(ValidationFailure::Truncated),
        }
        for (bib, verifier) in self.verifiers {
            verifier
                .finish()
                .map_err(|_| ValidationFailure::IntegrityFailed { bib })?;
        }
        Ok(())
    }

    fn absorb(&mut self, bytes: &[u8]) -> Result<(), ValidationFailure> {
        let Some(tail) = &mut self.tail else {
            return Err(ValidationFailure::Truncated);
        };
        let before = tail.body_remaining();
        tail.push(bytes).map_err(ValidationFailure::Invalid)?;
        let body_len = (before - tail.body_remaining()) as usize;
        if body_len > 0 {
            for (_, verifier) in &mut self.verifiers {
                verifier.update(&bytes[..body_len]);
            }
        }
        Ok(())
    }
}

#[async_trait]
impl Receiver<Segment> for ValidatingReceiver<'_> {
    async fn recv(&mut self) -> Result<Segment, RecvError> {
        // After `Final` a stray pull must not read the producer's departure
        // as a truncation.
        if !matches!(self.progress, Progress::Open) {
            return Err(RecvError);
        }
        if let Some(head) = self.head.take() {
            if self.tail.is_some() {
                return Ok(Segment::Next(head));
            }
            self.progress = Progress::Final;
            return Ok(Segment::Final(head));
        }
        let segment = match self.inner.recv().await {
            Ok(segment) => segment,
            // A producer gone before `Final` has abandoned the transfer, even
            // past the outer break.
            Err(e) => {
                self.progress = Progress::Failed(ValidationFailure::Truncated);
                return Err(e);
            }
        };
        let (bytes, last): (&Bytes, bool) = match &segment {
            Segment::Next(bytes) => (bytes, false),
            Segment::Final(bytes) => (bytes, true),
        };
        if let Err(failure) = self.absorb(bytes) {
            self.progress = Progress::Failed(failure);
            return Err(RecvError);
        }
        if last {
            self.progress = Progress::Final;
        }
        Ok(segment)
    }
}

#[cfg(all(test, feature = "rfc9173"))]
mod tests {
    use hardy_async::channel::{Receiver as ChannelReceiver, bounded};
    use hardy_bpv7::{
        Bundle as Bpv7Bundle,
        bpsec::{
            self,
            key::{Key, KeyAlgorithm, KeySet, Operation, Type},
            signer::{Context, Signer},
        },
        builder::Builder,
        crc,
        creation_timestamp::CreationTimestamp,
        // `parse` is the BPA's keyed pass in this file; the bpv7 structural
        // parser it collides with is aliased.
        parse::{self as bpv7_parse, BundleParser, ParserProgress},
    };
    use rand::{TryRng, rngs::SysRng};

    use super::*;
    use crate::BytesMut;

    const PAYLOAD: usize = 50_000;
    const CHUNK: usize = 1000;

    // The key's value is immaterial, so it is generated.
    fn sign_key() -> Key {
        let mut k = vec![0u8; 32];
        SysRng.try_fill_bytes(&mut k).unwrap();
        Key {
            key_type: Type::octet_sequence(k),
            key_algorithm: Some(KeyAlgorithm::HS256),
            enc_algorithm: None,
            operations: Some([Operation::Sign, Operation::Verify].into_iter().collect()),
            id: Some("ipn:2.1".into()),
            key_use: None,
        }
    }

    fn oversized_bundle(key: Option<&Key>) -> Bytes {
        let (_, base) = Builder::new("ipn:1.2".parse().unwrap(), "ipn:2.1".parse().unwrap())
            .with_payload(vec![0xAB_u8; PAYLOAD].as_slice().into())
            .build(CreationTimestamp::now())
            .unwrap();
        let base = Bytes::from(base);
        let Some(key) = key else {
            return base;
        };
        let parsed = bpv7_parse::parse(base).expect("parse the built bundle");
        Bytes::from(
            Signer::new(&parsed.bundle, &parsed.data)
                .sign_block(
                    1,
                    Context::HMAC_SHA2(Default::default()),
                    "ipn:2.1".parse().unwrap(),
                    key,
                )
                .map_err(|(_, e)| e)
                .expect("sign block 1")
                .rebuild()
                .expect("rebuild signed bundle"),
        )
    }

    fn to_partial(full: &Bytes) -> (Bytes, PayloadTail) {
        let mut parser = BundleParser::new(256);
        for chunk in full.chunks(CHUNK) {
            match parser.push(Bytes::copy_from_slice(chunk)).unwrap() {
                ParserProgress::NeedMore(_) => {}
                ParserProgress::Partial { consumed, tail } => return (consumed, tail),
                ParserProgress::Ready(_) => {
                    panic!("a bundle pushed in CLA-sized chunks must reach Partial")
                }
            }
        }
        panic!("parser never reached Partial");
    }

    async fn segment_stream(bytes: &[u8]) -> ChannelReceiver<Segment> {
        let chunks: Vec<&[u8]> = bytes.chunks(CHUNK).collect();
        let (tx, rx) = bounded(chunks.len().max(1));
        let last = chunks.len().saturating_sub(1);
        for (i, c) in chunks.iter().enumerate() {
            let seg = if i == last {
                Segment::Final(Bytes::copy_from_slice(c))
            } else {
                Segment::Next(Bytes::copy_from_slice(c))
            };
            tx.send(seg).await.expect("channel open");
        }
        rx
    }

    async fn drain(rx: &mut impl Receiver<Segment>) -> Result<Bytes, RecvError> {
        let mut out = BytesMut::new();
        loop {
            match rx.recv().await? {
                Segment::Next(b) => out.extend_from_slice(&b),
                Segment::Final(b) => {
                    out.extend_from_slice(&b);
                    return Ok(out.freeze());
                }
            }
        }
    }

    #[tokio::test]
    async fn valid_tail_passes_through_and_settles() {
        let full = oversized_bundle(None);
        let (consumed, tail) = to_partial(&full);
        let rest = full.slice(consumed.len()..);

        let mut inner = segment_stream(&rest).await;
        let payload_start = consumed.len();
        let mut validating =
            ValidatingReceiver::new(&mut inner, Some(tail), Vec::new(), consumed, payload_start);
        let yielded = drain(&mut validating).await.expect("valid tail drains");
        assert_eq!(yielded, full);
        validating.finish().expect("a well-formed tail settles Ok");
    }

    #[tokio::test]
    async fn complete_at_head_yields_one_final_segment() {
        let full = oversized_bundle(None);

        // An inner stream that errors if ever pulled.
        let (tx, mut rx) = bounded::<Segment>(1);
        drop(tx);

        let payload_start = full.len();
        let mut validating =
            ValidatingReceiver::new(&mut rx, None, Vec::new(), full.clone(), payload_start);
        let yielded = drain(&mut validating)
            .await
            .expect("the head drains as Final");
        assert_eq!(yielded, full);
        assert!(matches!(validating.recv().await, Err(RecvError)));
        validating.finish().expect("a complete bundle settles Ok");
    }

    #[tokio::test]
    async fn corrupt_payload_is_invalid() {
        let full = oversized_bundle(None);
        let (consumed, tail) = to_partial(&full);
        let mut rest = full.slice(consumed.len()..).to_vec();
        rest[10] ^= 0xFF; // inside the streamed body, before the CRC and breaks

        let mut inner = segment_stream(&rest).await;
        let payload_start = consumed.len();
        let mut validating =
            ValidatingReceiver::new(&mut inner, Some(tail), Vec::new(), consumed, payload_start);
        let _ = drain(&mut validating).await;
        let failure = validating
            .finish()
            .expect_err("a payload CRC mismatch is Invalid");
        assert!(matches!(
            failure,
            ValidationFailure::Invalid(Bpv7Error::InvalidCrc(crc::Error::IncorrectCrc))
        ));
        assert_eq!(failure.reason_code(), Some(ReasonCode::BlockUnintelligible));
    }

    #[tokio::test]
    async fn short_stream_is_truncated() {
        let full = oversized_bundle(None);
        let (consumed, tail) = to_partial(&full);
        let rest = full.slice(consumed.len()..);

        let (tx, mut rx) = bounded(1);
        tx.send(Segment::Next(rest.slice(..CHUNK)))
            .await
            .expect("channel open");
        drop(tx);

        let payload_start = consumed.len();
        let mut validating =
            ValidatingReceiver::new(&mut rx, Some(tail), Vec::new(), consumed, payload_start);
        assert!(matches!(validating.recv().await, Ok(Segment::Next(_))));
        assert!(matches!(validating.recv().await, Ok(Segment::Next(_))));
        assert!(matches!(validating.recv().await, Err(RecvError)));
        let failure = validating
            .finish()
            .expect_err("an unfinished tail is Truncated");
        assert!(matches!(failure, ValidationFailure::Truncated));
        assert_eq!(failure.reason_code(), None);
    }

    #[tokio::test]
    async fn stream_ending_without_final_is_truncated() {
        let full = oversized_bundle(None);
        let (consumed, tail) = to_partial(&full);
        let rest = full.slice(consumed.len()..);

        let chunks: Vec<&[u8]> = rest.chunks(CHUNK).collect();
        let (tx, mut rx) = bounded(chunks.len());
        for chunk in chunks {
            tx.send(Segment::Next(Bytes::copy_from_slice(chunk)))
                .await
                .expect("channel open");
        }
        drop(tx);

        let payload_start = consumed.len();
        let mut validating =
            ValidatingReceiver::new(&mut rx, Some(tail), Vec::new(), consumed, payload_start);
        assert!(matches!(drain(&mut validating).await, Err(RecvError)));
        let failure = validating
            .finish()
            .expect_err("a stream without `Final` is Truncated");
        assert!(matches!(failure, ValidationFailure::Truncated));
    }

    #[tokio::test]
    async fn a_short_final_is_invalid_not_truncated() {
        let full = oversized_bundle(None);
        let (consumed, tail) = to_partial(&full);
        // Short by more than the 6-byte trailer, so the cut lands in the body.
        let short = full.slice(consumed.len()..full.len() - 100);

        let mut inner = segment_stream(&short).await;
        let payload_start = consumed.len();
        let mut validating =
            ValidatingReceiver::new(&mut inner, Some(tail), Vec::new(), consumed, payload_start);
        drain(&mut validating)
            .await
            .expect("the short stream drains to its `Final`");
        let failure = validating
            .finish()
            .expect_err("a short bundle does not settle Ok");
        assert!(
            matches!(
                failure,
                ValidationFailure::Invalid(Bpv7Error::InvalidCBOR(_))
            ),
            "got {failure:?}"
        );
        assert_eq!(failure.reason_code(), Some(ReasonCode::BlockUnintelligible));
    }

    #[tokio::test]
    async fn a_pull_after_final_does_not_latch() {
        let full = oversized_bundle(None);
        let (consumed, tail) = to_partial(&full);
        let rest = full.slice(consumed.len()..);

        let mut inner = segment_stream(&rest).await;
        let payload_start = consumed.len();
        let mut validating =
            ValidatingReceiver::new(&mut inner, Some(tail), Vec::new(), consumed, payload_start);
        drain(&mut validating)
            .await
            .expect("the tail drains to its `Final`");
        assert!(matches!(validating.recv().await, Err(RecvError)));
        validating
            .finish()
            .expect("a complete transfer settles Ok after a stray pull");
    }

    #[tokio::test]
    async fn finish_before_final_is_truncated() {
        let full = oversized_bundle(None);
        let (consumed, tail) = to_partial(&full);
        let rest = full.slice(consumed.len()..);

        let mut inner = segment_stream(&rest).await;
        let payload_start = consumed.len();
        let mut validating =
            ValidatingReceiver::new(&mut inner, Some(tail), Vec::new(), consumed, payload_start);
        assert!(matches!(validating.recv().await, Ok(Segment::Next(_))));
        let failure = validating
            .finish()
            .expect_err("an unfinished tail before `Final` does not settle Ok");
        assert!(
            matches!(failure, ValidationFailure::Truncated),
            "got {failure:?}"
        );
    }

    #[tokio::test]
    async fn finish_at_a_complete_tail_before_final_is_truncated() {
        let full = oversized_bundle(None);
        let (consumed, tail) = to_partial(&full);
        let rest = full.slice(consumed.len()..);

        let chunks: Vec<&[u8]> = rest.chunks(CHUNK).collect();
        let (tx, mut rx) = bounded(chunks.len() + 1);
        for chunk in &chunks {
            tx.send(Segment::Next(Bytes::copy_from_slice(chunk)))
                .await
                .expect("channel open");
        }
        tx.send(Segment::Final(Bytes::new()))
            .await
            .expect("channel open");

        let payload_start = consumed.len();
        let mut validating =
            ValidatingReceiver::new(&mut rx, Some(tail), Vec::new(), consumed, payload_start);
        for _ in 0..=chunks.len() {
            assert!(matches!(validating.recv().await, Ok(Segment::Next(_))));
        }
        let failure = validating
            .finish()
            .expect_err("a transfer whose `Final` was never pulled does not settle Ok");
        assert!(
            matches!(failure, ValidationFailure::Truncated),
            "got {failure:?}"
        );
    }

    // The Builder's payload block is a definite-length array with a CRC-32,
    // so the bundle ends in the CRC head `0x44`, the 4-byte value and the
    // outer break `0xFF`.
    #[tokio::test]
    async fn a_trailer_straddling_segments_settles() {
        const TRAILER: usize = 6;
        let full = oversized_bundle(None);
        let (consumed, _) = to_partial(&full);
        let rest = full.slice(consumed.len()..);
        assert_eq!(rest[rest.len() - TRAILER], 0x44);
        assert_eq!(rest[rest.len() - 1], 0xFF);
        for from_end in 1..=TRAILER {
            let split = rest.len() - from_end;
            let (consumed, tail) = to_partial(&full);
            let (tx, mut rx) = bounded(2);
            tx.send(Segment::Next(rest.slice(..split)))
                .await
                .expect("channel open");
            tx.send(Segment::Final(rest.slice(split..)))
                .await
                .expect("channel open");

            let payload_start = consumed.len();
            let mut validating =
                ValidatingReceiver::new(&mut rx, Some(tail), Vec::new(), consumed, payload_start);
            let yielded = drain(&mut validating).await.expect("the tail drains");
            assert_eq!(yielded, full, "split {split}: every byte is yielded");
            validating
                .finish()
                .unwrap_or_else(|e| panic!("split {split}: the tail settles Ok, got {e:?}"));
        }
    }

    #[test]
    fn integrity_failure_reports_failed_security_operation() {
        assert_eq!(
            ValidationFailure::IntegrityFailed { bib: 3 }.reason_code(),
            Some(ReasonCode::FailedSecurityOperation)
        );
    }

    #[tokio::test]
    async fn trailing_data_is_invalid() {
        let full = oversized_bundle(None);
        let (consumed, tail) = to_partial(&full);
        let mut rest = full.slice(consumed.len()..).to_vec();
        rest.push(0x00); // one byte past the bundle's outer break

        let mut inner = segment_stream(&rest).await;
        let payload_start = consumed.len();
        let mut validating =
            ValidatingReceiver::new(&mut inner, Some(tail), Vec::new(), consumed, payload_start);
        let _ = drain(&mut validating).await;
        assert!(matches!(
            validating.finish(),
            Err(ValidationFailure::Invalid(Bpv7Error::AdditionalData))
        ));
    }

    async fn signed_setup(
        full: &Bytes,
        key: &Key,
        peek: usize,
    ) -> (Vec<(u64, bib::Verifier)>, Bytes, PayloadTail, usize) {
        let key = key.clone();
        let keys = move |_: &Bpv7Bundle, _: &[u8]| -> Box<dyn bpsec::key::KeySource> {
            Box::new(KeySet::new(vec![key]))
        };
        let mut rx = segment_stream(full).await;
        let (verified, headers, tail, _) = parse::parse_headers(&mut rx, 1 << 20, peek, keys)
            .await
            .map_err(|_| ())
            .expect("header pass verifies (payload deferred)");
        let tail = tail.expect("a payload segmented past its header takes the Partial route");
        assert!(!verified.deferred_verifiers.is_empty());

        let payload_start = verified
            .bundle
            .blocks
            .get(&1)
            .unwrap()
            .payload_range()
            .start as usize;
        (verified.deferred_verifiers, headers, tail, payload_start)
    }

    // The signer strips its target's CRC, so the trailer is the outer break
    // alone.
    #[tokio::test]
    async fn a_body_resident_at_the_header_pass_defers_no_bib() {
        let key = sign_key();
        let full = oversized_bundle(Some(&key));
        let payload = bpv7_parse::parse(full.clone()).unwrap().bundle.blocks[&1].payload_range();
        let body_end = payload.end as usize;
        assert_eq!(body_end, full.len() - 1);

        let (tx, mut rx) = bounded(2);
        tx.send(Segment::Next(full.slice(..body_end)))
            .await
            .expect("channel open");
        tx.send(Segment::Final(full.slice(body_end..)))
            .await
            .expect("channel open");
        let keys = move |_: &Bpv7Bundle, _: &[u8]| -> Box<dyn bpsec::key::KeySource> {
            Box::new(KeySet::new(vec![key]))
        };
        let (verified, headers, tail, _) = parse::parse_headers(&mut rx, 1 << 20, 0, keys)
            .await
            .map_err(|_| ())
            .expect("the header pass verifies the resident payload");
        let tail = tail.expect("the outer break is still to come");
        assert!(verified.deferred_verifiers.is_empty());

        let mut validating = ValidatingReceiver::new(
            &mut rx,
            Some(tail),
            verified.deferred_verifiers,
            headers,
            payload.start as usize,
        );
        drain(&mut validating)
            .await
            .expect("the outer break drains");
        validating.finish().expect("the bundle settles Ok");
    }

    #[tokio::test]
    async fn deferred_bib_verifies_over_stream() {
        let key = sign_key();
        let full = oversized_bundle(Some(&key));
        let (verifiers, headers, tail, payload_start) = signed_setup(&full, &key, 0).await;
        assert_eq!(verifiers.len(), 1);

        let rest = full.slice(headers.len()..);
        let mut inner = segment_stream(&rest).await;
        let mut validating =
            ValidatingReceiver::new(&mut inner, Some(tail), verifiers, headers, payload_start);
        drain(&mut validating)
            .await
            .expect("valid signed tail drains");
        validating
            .finish()
            .expect("the deferred payload BIB verifies");
    }

    // The signer strips its target's CRC, so the integrity check is the only
    // one the tamper can fail.
    #[tokio::test]
    async fn deferred_bib_tamper_fails() {
        let key = sign_key();
        let full = oversized_bundle(Some(&key));
        let (verifiers, headers, tail, payload_start) = signed_setup(&full, &key, 0).await;
        let signed_by = verifiers[0].0;

        let mut rest = full.slice(headers.len()..).to_vec();
        rest[5] ^= 0xFF; // inside the streamed body, after the header prefix
        let mut inner = segment_stream(&rest).await;
        let mut validating =
            ValidatingReceiver::new(&mut inner, Some(tail), verifiers, headers, payload_start);
        drain(&mut validating)
            .await
            .expect("a CRC-free payload drains");
        assert!(matches!(
            validating.finish(),
            Err(ValidationFailure::IntegrityFailed { bib }) if bib == signed_by
        ));
    }

    #[tokio::test]
    async fn deferred_bib_verifies_over_a_held_peek() {
        let key = sign_key();
        let full = oversized_bundle(Some(&key));
        let (verifiers, headers, tail, payload_start) = signed_setup(&full, &key, 2500).await;
        let held = headers.len() - payload_start;
        assert!(held >= 2500, "the peek holds 2500 body bytes, got {held}");

        let rest = full.slice(headers.len()..);
        let mut inner = segment_stream(&rest).await;
        let mut validating =
            ValidatingReceiver::new(&mut inner, Some(tail), verifiers, headers, payload_start);
        drain(&mut validating)
            .await
            .expect("valid signed tail drains");
        validating
            .finish()
            .expect("the deferred payload BIB verifies");
    }

    #[tokio::test]
    async fn a_tamper_inside_the_peek_fails_the_deferred_bib() {
        let key = sign_key();
        let mut tampered = oversized_bundle(Some(&key)).to_vec();
        let payload_start = bpv7_parse::parse(Bytes::from(tampered.clone()))
            .unwrap()
            .bundle
            .blocks[&1]
            .payload_range()
            .start as usize;
        tampered[payload_start + 1500] ^= 0xFF;
        let tampered = Bytes::from(tampered);
        let (verifiers, headers, tail, payload_start) = signed_setup(&tampered, &key, 2500).await;
        assert!(
            headers.len() - payload_start > 1500,
            "the tamper lies inside the peek"
        );
        let signed_by = verifiers[0].0;

        let rest = tampered.slice(headers.len()..);
        let mut inner = segment_stream(&rest).await;
        let mut validating =
            ValidatingReceiver::new(&mut inner, Some(tail), verifiers, headers, payload_start);
        drain(&mut validating)
            .await
            .expect("a CRC-free payload drains");
        assert!(matches!(
            validating.finish(),
            Err(ValidationFailure::IntegrityFailed { bib }) if bib == signed_by
        ));
    }

    #[test]
    fn validating_receiver_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<ValidatingReceiver<'static>>();
    }
}
