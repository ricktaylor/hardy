//! The originate doors. The ADU door builds the bundle itself, so it
//! performs no validation; the raw door is a security boundary and runs the
//! same strict parser and keyed header verification as CLA ingress. Every
//! rejection is a [`services::Error`](Error) to the originator; this path
//! never raises status reports.

use core::time::Duration;

use hardy_async::async_trait;
// A bare `Error` in this file is the originator's `services::Error`.
use hardy_bpv7::{
    bpsec::{Error as BpsecError, bcb::OperationSet},
    builder::{Builder, PayloadTrailer, StreamBuild},
    bundle::{Flags, Id},
    creation_timestamp::CreationTimestamp,
    eid::Eid,
    status_report::ReasonCode,
};
use tracing::debug;

#[cfg(feature = "instrument")]
use tracing::instrument;

use super::{
    Dispatcher,
    validate::{ValidatingReceiver, ValidationFailure},
};
use crate::{
    Bytes, HashMap,
    bundle::{
        Bundle, BundleMetadata, BundleStatus,
        parse::{HeaderFailure, HeaderVerify, extract_from_built, parse_headers},
    },
    cla::Segment,
    filter::ChainOutcome,
    otel_metrics::{reason_label, status_label},
    routing::{Decision, DispatchAction},
    services::{Error, SendOptions},
    stream::{ConcatError, Receiver, RecvError},
};

fn count_originated_dropped(reason: &ReasonCode) {
    metrics::counter!("bpa.bundle.originated.dropped", "reason" => reason_label(reason))
        .increment(1);
}

impl Dispatcher {
    #[cfg_attr(feature = "instrument", instrument(skip(self, payload)))]
    pub async fn originate(
        &self,
        source: Eid,
        destination: Eid,
        mut payload: Bytes,
        lifetime: Duration,
        flags: Option<SendOptions>,
    ) -> Result<Id, Error> {
        let total_len = payload.len() as u64;
        self.originate_streamed(
            source,
            destination,
            total_len,
            &mut payload,
            lifetime,
            flags,
        )
        .await
    }

    /// The stream must deliver exactly `total_len` payload bytes, or the
    /// send is rejected with nothing persisted. The bundle id is unique by
    /// construction, so [`DuplicateBundle`](Error::DuplicateBundle) can
    /// only be a collision with a pre-restart bundle after a wall clock
    /// stepped backwards, and the caller may resend.
    #[cfg_attr(feature = "instrument", instrument(skip(self, stream)))]
    pub async fn originate_streamed(
        &self,
        source: Eid,
        destination: Eid,
        total_len: u64,
        stream: &mut dyn Receiver<Segment>,
        lifetime: Duration,
        flags: Option<SendOptions>,
    ) -> Result<Id, Error> {
        // Compared in u64: the declaration may exceed this target's address
        // space.
        let max = self.max_bundle_size_wire();
        if total_len > max {
            debug!(total_len, max, "Originated payload exceeds max_bundle_size");
            return Err(Error::PayloadTooLarge {
                size: total_len,
                max,
            });
        }

        let built = self
            .originate_builder(source, destination, lifetime, &flags)
            .build_stream(total_len, CreationTimestamp::now())
            .map_err(|e| Error::Internal(e.into()))?;
        self.admit_built(built, stream, total_len).await
    }

    fn originate_builder(
        &self,
        source: Eid,
        destination: Eid,
        lifetime: Duration,
        flags: &Option<SendOptions>,
    ) -> Builder<'static> {
        let mut builder = Builder::new(source, destination.clone()).with_lifetime(lifetime);
        if let Some(flags) = flags {
            builder = builder.with_flags(Flags {
                do_not_fragment: flags.do_not_fragment,
                app_ack_requested: flags.request_ack,
                report_status_time: flags.report_status_time,
                receipt_report_requested: flags.notify_reception,
                forward_report_requested: flags.notify_forwarding,
                delivery_report_requested: flags.notify_delivery,
                delete_report_requested: flags.notify_deletion,
                ..Default::default()
            });

            if flags.notify_reception
                || flags.notify_forwarding
                || flags.notify_delivery
                || flags.notify_deletion
            {
                builder = builder.with_report_to(self.node_ids.get_admin_endpoint(&destination));
            }
        }
        builder
    }

    async fn admit_built(
        &self,
        built: StreamBuild,
        stream: &mut dyn Receiver<Segment>,
        declared: u64,
    ) -> Result<Id, Error> {
        let StreamBuild {
            bundle: built_view,
            prefix,
            trailer,
        } = built;

        let prefix = Bytes::from(prefix);
        let extracted =
            extract_from_built(&built_view, &prefix).map_err(|e| Error::Internal(e.into()))?;
        let mut metadata = BundleMetadata::originated();
        metadata.extensions = extracted;
        let record = Bundle {
            bpv7: built_view,
            metadata,
            status: BundleStatus::Dispatching,
        };

        // A zero lifetime expires at creation; the Builder cannot make a
        // hop-exhausted bundle, so lifetime is the one admission check.
        if record.has_expired() {
            count_originated_dropped(&ReasonCode::LifetimeExpired);
            return Err(Error::Dropped(Some(ReasonCode::LifetimeExpired)));
        }

        let admissible = record.bpv7.encoded_len() <= self.max_bundle_size_wire();
        let peek = if admissible {
            self.filters.originate.peek
        } else {
            0
        };
        let mut built_rx = BuiltReceiver::new(prefix, stream, trailer, declared);
        let head = match built_rx.hold(peek).await {
            Ok(head) => head,
            Err(Some(violation)) => return Err(violation.into_error(declared)),
            Err(None) => return Err(Error::StreamCancelled),
        };
        self.originate_admit(record, head, built_rx, &HashMap::new(), |rx| {
            rx.into_violation()
                .map_or(Ok(()), |violation| Err(violation.into_error(declared)))
        })
        .await
    }

    /// A security boundary: services are not trusted, so the bytes run the
    /// same strict parser and keyed header verification as CLA ingress and
    /// are stored as received, the source must match the registered
    /// endpoint, a fragment is rejected (fragmentation is a forwarding-time
    /// action, [RFC 9171 Section 5.8]), and a producer that goes away
    /// cancels the send with nothing stored.
    ///
    /// [RFC 9171 Section 5.8]: https://datatracker.ietf.org/doc/html/rfc9171#section-5.8
    #[cfg_attr(feature = "instrument", instrument(skip(self, stream)))]
    pub async fn originate_raw(
        &self,
        expected_source: &Eid,
        stream: &mut dyn Receiver<Segment>,
    ) -> Result<Id, Error> {
        let (verified, headers, tail, bcb_ops) = match parse_headers(
            stream,
            self.max_bundle_size_wire(),
            self.filters.originate.peek,
            self.key_provider(),
        )
        .await
        {
            Ok(parts) => parts,
            Err(HeaderFailure::Cancelled) => {
                return Err(Error::StreamCancelled);
            }
            Err(HeaderFailure::TooLarge { size, max }) => {
                return Err(Error::PayloadTooLarge { size, max });
            }
            // The originator gets the error itself, counted under the reason
            // a report would carry.
            Err(HeaderFailure::Invalid { error, report }) => {
                count_originated_dropped(
                    &report.map_or(ReasonCode::BlockUnintelligible, |(_, _, reason)| reason),
                );
                return Err(Error::InvalidBundle(error));
            }
        };

        if verified.bundle.primary.id.source != *expected_source {
            return Err(Error::InvalidDestination(
                verified.bundle.primary.id.source.clone(),
            ));
        }

        if verified.bundle.primary.id.fragment_info.is_some() {
            return Err(Error::FragmentedBundle);
        }

        let mut metadata = BundleMetadata::originated();

        if let Some(reason) = verified.gate_reason(metadata.received_at()) {
            count_originated_dropped(&reason);
            return Err(Error::Dropped(Some(reason)));
        }
        if let Some(reason) = self.rfc9171_gate_reason(&verified) {
            count_originated_dropped(&reason);
            return Err(Error::Dropped(Some(reason)));
        }

        let HeaderVerify {
            bundle,
            extensions,
            to_remove,
            // Reception is a CLA-ingress notion.
            report: _,
            deferred_verifiers,
        } = verified;
        metadata.extensions = extensions;

        // Sorted for a deterministic persisted order.
        let mut to_remove: Vec<u64> = to_remove.into_iter().collect();
        to_remove.sort_unstable();
        metadata.to_remove = to_remove;

        let record = Bundle {
            bpv7: bundle,
            metadata,
            status: BundleStatus::Dispatching,
        };

        // Raw bytes are externally shaped, so a replay is incoming-duplicate
        // traffic as at CLA ingress; advisory, with `insert_metadata` the
        // arbiter.
        if self.store.seen_recently(record.id()) {
            debug!("Duplicate bundle detected at the originate gate");
            return Err(Error::DuplicateBundle);
        }

        let payload_start = record.bpv7.blocks.get(&1).map_or(headers.len(), |b| {
            usize::try_from(b.payload_range().start)
                .expect("parse bounds pre-payload offsets to usize")
        });
        let tail_rx = ValidatingReceiver::new(
            stream,
            tail,
            deferred_verifiers,
            headers.clone(),
            payload_start,
        );
        self.originate_admit(record, headers, tail_rx, &bcb_ops, |rx| {
            rx.finish().map_err(|failure| {
                if let Some(reason) = failure.reason_code() {
                    count_originated_dropped(&reason);
                }
                match failure {
                    // The transfer never completed; the producer may retry.
                    ValidationFailure::Truncated => Error::StreamCancelled,
                    ValidationFailure::Invalid(e) => Error::InvalidBundle(e),
                    ValidationFailure::IntegrityFailed { .. } => {
                        Error::InvalidBundle(BpsecError::IntegrityCheckFailed.into())
                    }
                }
            })
        })
        .await
    }

    /// The shared admission stage: the gate decisions settle, the spool
    /// follows, `settle` maps the door's post-drain verdict to the caller's
    /// error surface before anything is persisted, and the record is
    /// written once.
    async fn originate_admit<S, F>(
        &self,
        bundle: Bundle,
        head: Bytes,
        mut stream: S,
        bcbs: &HashMap<u64, OperationSet>,
        settle: F,
    ) -> Result<Id, Error>
    where
        S: Receiver<Segment>,
        F: FnOnce(S) -> Result<(), Error>,
    {
        // Compared in u64: the declaration may exceed this target's address
        // space.
        let declared = bundle.bpv7.encoded_len();
        let max = self.max_bundle_size_wire();
        if declared > max {
            debug!(declared, max, "Originated bundle exceeds max_bundle_size");
            return Err(Error::PayloadTooLarge {
                size: declared,
                max,
            });
        }

        let (mut bundle, decision) = self.decide_at_originate_gate(bundle, head, bcbs)?;

        let max_size = self.max_bundle_size_mem();
        let outcome = self.store.save_stream(&mut stream, max_size).await;

        // A save the verdict rejects was staged before the verdict settled.
        let (storage_name, data_len) = match settle(stream) {
            Ok(()) => match outcome {
                Ok(save) => save,
                // The decorator saw a clean stream, so the failure is the
                // transport's; the defensive bound cannot trip.
                Err(ConcatError::Cancelled) => return Err(Error::StreamCancelled),
                Err(ConcatError::TooLarge { size, max }) => {
                    return Err(Error::PayloadTooLarge {
                        size: size as u64,
                        max: max as u64,
                    });
                }
            },
            Err(e) => {
                if let Ok((storage_name, _)) = outcome {
                    self.store.delete_data(&storage_name).await;
                }
                return Err(e);
            }
        };
        bundle.metadata.storage_name = Some(storage_name);

        if !self.store.insert_metadata(&bundle).await {
            if let Some(storage_name) = &bundle.metadata.storage_name {
                self.store.delete_data(storage_name).await;
            }
            return Err(Error::DuplicateBundle);
        }

        metrics::counter!("bpa.bundle.originated").increment(1);
        metrics::counter!("bpa.bundle.originated.bytes").increment(data_len as u64);

        let bundle_id = bundle.id().clone();
        metrics::gauge!("bpa.bundle.status", "state" => status_label(&bundle.status))
            .increment(1.0);

        self.execute_admitted(bundle, decision).await;
        Ok(bundle_id)
    }

    /// An `Err` returns with nothing spooled or persisted.
    fn decide_at_originate_gate(
        &self,
        bundle: Bundle,
        head: Bytes,
        bcbs: &HashMap<u64, OperationSet>,
    ) -> Result<(Bundle, Decision), Error> {
        // A Classifier's metadata deltas survive into the persisted record.
        let bundle = if self.filters.has_originate() {
            match self
                .filters
                .run_originate(bundle, head, bcbs, &*self.key_provider)
            {
                ChainOutcome::Continue(bundle, _) => bundle,
                ChainOutcome::Drop(_, reason) => {
                    let label = reason.unwrap_or(ReasonCode::NoAdditionalInformation);
                    count_originated_dropped(&label);
                    debug!(?label, "Originate filter chain dropped the bundle");
                    return Err(Error::Dropped(reason));
                }
            }
        } else {
            bundle
        };

        // Doomed traffic is never persisted, and the originator always gets
        // an error: even a reasonless Drop surfaces as `Dropped(None)`.
        let decision = self.rib.decide(&bundle);
        if let Some(DispatchAction::Drop(reason)) = decision.action {
            let label = reason.unwrap_or(ReasonCode::NoAdditionalInformation);
            count_originated_dropped(&label);
            debug!(
                ?label,
                "Route lookup drops the bundle at the originate door"
            );
            return Err(Error::Dropped(reason));
        }

        Ok((bundle, decision))
    }
}

/// Recorded rather than smuggled through `RecvError`, so the door maps it
/// to the caller's error surface after the spool settles.
#[derive(Debug)]
enum LengthViolation {
    /// `size` is the count at the first excess byte.
    Overrun {
        size: u64,
    },
    Underrun {
        size: u64,
    },
}

impl LengthViolation {
    fn into_error(self, declared: u64) -> Error {
        match self {
            LengthViolation::Overrun { size } => Error::PayloadTooLarge {
                size,
                max: declared,
            },
            LengthViolation::Underrun { size } => Error::PayloadUnderrun {
                size,
                expected: declared,
            },
        }
    }
}

/// Presents a [`Builder::build_stream`] output as one `Receiver<Segment>`
/// carrying the whole wire form. The trailer owns the declared-length count
/// and the payload CRC as the bytes flow. A violation ends the stream and
/// is recorded for `into_violation`, and a producer that goes away ends it
/// without one.
struct BuiltReceiver<'a> {
    inner: &'a mut dyn Receiver<Segment>,
    /// `None` once yielded.
    prefix: Option<Bytes>,
    /// `None` once the inner `Final` has been absorbed: nothing further is
    /// pulled.
    trailer: Option<PayloadTrailer>,
    /// The finished trailer's bytes, the stream's `Final`. `None` until the
    /// inner `Final` arrives, and again once yielded.
    closing: Option<Bytes>,
    declared: u64,
    violation: Option<LengthViolation>,
}

impl<'a> BuiltReceiver<'a> {
    fn new(
        prefix: Bytes,
        inner: &'a mut dyn Receiver<Segment>,
        trailer: PayloadTrailer,
        declared: u64,
    ) -> Self {
        Self {
            inner,
            prefix: Some(prefix),
            trailer: Some(trailer),
            closing: None,
            declared,
            violation: None,
        }
    }

    fn into_violation(self) -> Option<LengthViolation> {
        self.violation
    }

    /// Pulls the caller's stream until the payload's first `peek` bytes have
    /// arrived and joins them to the prefix, which is still yielded first.
    async fn hold(&mut self, peek: usize) -> Result<Bytes, Option<LengthViolation>> {
        let prefix = self.prefix.take().unwrap_or_default();
        let target = (peek as u64).min(self.declared);
        let pending = |rx: &Self| {
            rx.trailer
                .as_ref()
                .is_some_and(|trailer| trailer.received() < target)
        };
        if !pending(self) {
            self.prefix = Some(prefix.clone());
            return Ok(prefix);
        }
        let mut head = prefix.to_vec();
        while pending(self) {
            let segment = self.inner.recv().await.map_err(|_| None)?;
            head.extend_from_slice(&self.absorb(segment).map_err(Some)?);
        }
        let head = Bytes::from(head);
        self.prefix = Some(head.clone());
        Ok(head)
    }

    fn absorb(&mut self, segment: Segment) -> Result<Bytes, LengthViolation> {
        let (bytes, last) = match segment {
            Segment::Next(bytes) => (bytes, false),
            Segment::Final(bytes) => (bytes, true),
        };
        if let Some(trailer) = &mut self.trailer {
            trailer
                .update(&bytes)
                .map_err(|overrun| LengthViolation::Overrun {
                    size: overrun.received,
                })?;
        }
        if last && let Some(trailer) = self.trailer.take() {
            let closing = trailer
                .finish()
                .map_err(|underrun| LengthViolation::Underrun {
                    size: underrun.received,
                })?;
            self.closing = Some(Bytes::from(closing));
        }
        Ok(bytes)
    }
}

#[async_trait]
impl Receiver<Segment> for BuiltReceiver<'_> {
    async fn recv(&mut self) -> Result<Segment, RecvError> {
        // A violation is terminal: never yield more bytes downstream.
        if self.violation.is_some() {
            return Err(RecvError);
        }
        if let Some(prefix) = self.prefix.take() {
            return Ok(Segment::Next(prefix));
        }
        if self.trailer.is_none() {
            return self.closing.take().map(Segment::Final).ok_or(RecvError);
        }

        let segment = self.inner.recv().await?;
        match self.absorb(segment) {
            // The inner `Final` is re-tagged: the trailer is the stream's
            // real end.
            Ok(bytes) => Ok(Segment::Next(bytes)),
            Err(violation) => {
                self.violation = Some(violation);
                Err(RecvError)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    // `Receiver` is the BPA's stream trait, from the module above.
    use hardy_async::channel::{Receiver as ChannelReceiver, bounded};

    use super::*;
    use crate::BytesMut;

    const PAYLOAD: usize = 5000;
    const CHUNK: usize = 700;

    fn source() -> Eid {
        "ipn:1.2".parse().unwrap()
    }

    fn destination() -> Eid {
        "ipn:2.1".parse().unwrap()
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
    async fn built_receiver_carries_the_whole_wire_form() {
        let payload = vec![0xC3_u8; PAYLOAD];
        let timestamp = CreationTimestamp::now();
        let (_, resident) = Builder::new(source(), destination())
            .with_payload(payload.as_slice().into())
            .build(timestamp.clone())
            .expect("build");
        let built = Builder::new(source(), destination())
            .build_stream(payload.len() as u64, timestamp)
            .expect("build_stream");

        let mut inner = segment_stream(&payload).await;
        let mut rx = BuiltReceiver::new(
            Bytes::from(built.prefix),
            &mut inner,
            built.trailer,
            payload.len() as u64,
        );
        let yielded = drain(&mut rx).await.expect("clean stream drains");
        assert_eq!(yielded.as_ref(), resident.as_ref());
        assert!(rx.into_violation().is_none());
    }

    #[tokio::test]
    async fn a_held_peek_leads_the_whole_wire_form() {
        let payload: Vec<u8> = (0..PAYLOAD as u32).map(|i| i as u8).collect();
        let timestamp = CreationTimestamp::now();
        let (_, resident) = Builder::new(source(), destination())
            .with_payload(payload.as_slice().into())
            .build(timestamp.clone())
            .expect("build");
        for (peek, held) in [(0, 0), (1000, 2 * CHUNK), (2 * PAYLOAD, PAYLOAD)] {
            let built = Builder::new(source(), destination())
                .build_stream(payload.len() as u64, timestamp.clone())
                .expect("build_stream");
            let prefix_len = built.prefix.len();
            let mut inner = segment_stream(&payload).await;
            let mut rx = BuiltReceiver::new(
                Bytes::from(built.prefix),
                &mut inner,
                built.trailer,
                payload.len() as u64,
            );
            let head = rx.hold(peek).await.expect("a clean hold");
            assert_eq!(
                head.len(),
                prefix_len + held,
                "peek {peek} holds {held} bytes"
            );
            assert_eq!(head[prefix_len..], payload[..held]);
            let yielded = drain(&mut rx).await.expect("clean stream drains");
            assert_eq!(yielded.as_ref(), resident.as_ref(), "peek {peek}");
            assert!(rx.into_violation().is_none());
        }
    }

    #[tokio::test]
    async fn a_hold_reports_a_violation_or_a_cancel() {
        let payload = vec![0xC3_u8; PAYLOAD];
        let build = || {
            Builder::new(source(), destination())
                .build_stream(100, CreationTimestamp::now())
                .expect("build_stream")
        };
        let built = build();
        let mut inner = segment_stream(&payload).await;
        let mut rx = BuiltReceiver::new(Bytes::from(built.prefix), &mut inner, built.trailer, 100);
        assert!(matches!(
            rx.hold(50).await,
            Err(Some(LengthViolation::Overrun { size })) if size == CHUNK as u64
        ));

        // The `Final` lands inside the peek, short of the declaration.
        let built = build();
        let mut inner = segment_stream(&payload[..30]).await;
        let mut rx = BuiltReceiver::new(Bytes::from(built.prefix), &mut inner, built.trailer, 100);
        assert!(matches!(
            rx.hold(50).await,
            Err(Some(LengthViolation::Underrun { size: 30 }))
        ));

        let built = build();
        let (tx, mut inner) = bounded::<Segment>(1);
        drop(tx);
        let mut rx = BuiltReceiver::new(Bytes::from(built.prefix), &mut inner, built.trailer, 100);
        assert!(matches!(rx.hold(50).await, Err(None)));
    }

    #[tokio::test]
    async fn built_receiver_zero_length_requires_an_empty_final() {
        let timestamp = CreationTimestamp::now();
        let (_, resident) = Builder::new(source(), destination())
            .with_payload(b"".as_slice().into())
            .build(timestamp.clone())
            .expect("build");
        let built = Builder::new(source(), destination())
            .build_stream(0, timestamp)
            .expect("build_stream");
        let (tx, mut inner) = bounded(1);
        tx.send(Segment::Final(Bytes::new()))
            .await
            .expect("channel open");
        let mut rx = BuiltReceiver::new(Bytes::from(built.prefix), &mut inner, built.trailer, 0);
        let yielded = drain(&mut rx).await.expect("prefix + trailer drain");
        assert_eq!(yielded.as_ref(), resident.as_ref());
        assert!(rx.into_violation().is_none());

        let built = Builder::new(source(), destination())
            .build_stream(0, CreationTimestamp::now())
            .expect("build_stream");
        let mut inner = segment_stream(b"abc").await;
        let mut rx = BuiltReceiver::new(Bytes::from(built.prefix), &mut inner, built.trailer, 0);
        assert!(matches!(drain(&mut rx).await, Err(RecvError)));
        assert!(matches!(
            rx.into_violation(),
            Some(LengthViolation::Overrun { size: 3 })
        ));
    }

    #[tokio::test]
    async fn built_receiver_records_an_overrun() {
        let payload = vec![0xC3_u8; PAYLOAD];
        let built = Builder::new(source(), destination())
            .build_stream(100, CreationTimestamp::now())
            .expect("build_stream");

        let mut inner = segment_stream(&payload).await;
        let mut rx = BuiltReceiver::new(Bytes::from(built.prefix), &mut inner, built.trailer, 100);
        assert!(
            matches!(drain(&mut rx).await, Err(RecvError)),
            "the overrun ends the stream"
        );
        assert!(matches!(
            rx.into_violation(),
            Some(LengthViolation::Overrun { size }) if size == CHUNK as u64
        ));
    }

    #[tokio::test]
    async fn built_receiver_records_an_underrun() {
        let payload = vec![0xC3_u8; 100];
        let built = Builder::new(source(), destination())
            .build_stream(PAYLOAD as u64, CreationTimestamp::now())
            .expect("build_stream");

        let mut inner = segment_stream(&payload).await;
        let mut rx = BuiltReceiver::new(
            Bytes::from(built.prefix),
            &mut inner,
            built.trailer,
            PAYLOAD as u64,
        );
        assert!(
            matches!(drain(&mut rx).await, Err(RecvError)),
            "the underrun ends the stream"
        );
        assert!(matches!(
            rx.into_violation(),
            Some(LengthViolation::Underrun { size: 100 })
        ));
    }

    #[tokio::test]
    async fn built_receiver_truncation_is_not_a_violation() {
        let payload = vec![0xC3_u8; PAYLOAD];
        let built = Builder::new(source(), destination())
            .build_stream(payload.len() as u64, CreationTimestamp::now())
            .expect("build_stream");

        let (tx, mut inner) = bounded(1);
        tx.send(Segment::Next(Bytes::copy_from_slice(&payload[..CHUNK])))
            .await
            .expect("channel open");
        drop(tx);

        let mut rx = BuiltReceiver::new(
            Bytes::from(built.prefix),
            &mut inner,
            built.trailer,
            payload.len() as u64,
        );
        assert!(
            matches!(drain(&mut rx).await, Err(RecvError)),
            "the truncation ends the stream"
        );
        assert!(rx.into_violation().is_none());
    }
}
