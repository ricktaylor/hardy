//! The receiving end of a chunked transfer.
//!
//! [`ChunkReceiver`] turns the messages of a call into the segments of a
//! transfer, for either end of the wire. [`BoundedChunkReceiver`] is one for
//! the server, holding the client to the session's bounds and keeping the
//! status that ended the transfer.

use hardy_async::CancellationToken;
use hardy_bpa::{
    async_trait,
    stream::{self, Receiver, Segment},
};
use tonic::{Status, Streaming};
use tracing::debug;

use crate::grammar::Chunk;
#[cfg(feature = "server")]
use crate::{
    chunking::{Budget, MAX_DECLARED_TRANSFER_SIZE, MaxChunkSize, segment_len},
    grammar::Cancel,
    timeouts::{Stage, Timeouts},
};

/// The reason a transfer ended short of its next segment.
#[derive(Debug, thiserror::Error)]
enum RecvError<M> {
    /// The session ended.
    #[error("the session ended during the transfer")]
    SessionClosed,
    /// The stream carried a message that is not a chunk.
    #[error("the transfer carried a message that is not a chunk")]
    UnexpectedMessage(M),
    /// The stream closed before its last chunk.
    #[error("the transfer stream ended before its last chunk")]
    UnexpectedEof,
    /// The stream failed with a status.
    #[error("the transfer stream failed: {0}")]
    Status(Status),
}

/// A [`Receiver`] over the chunk messages of a call, handed to the component
/// or the BPA as the transfer's segment source.
///
/// Each `chunk` or `last_chunk` message becomes one segment. Anything else ends
/// the transfer: the stream closing before its last chunk, a status, the
/// session ending, or a message that is not a chunk. Through [`Receiver`] all
/// of them are a bare [`stream::RecvError`], which a component reads as a
/// truncated transfer: it must not act on the partial bytes. Ending the
/// transfer through the stream, rather than by dropping the reader's future,
/// is what the in-process BPA does too, so a component unwinds the same way on
/// either side of the wire.
pub struct ChunkReceiver<'a, M> {
    messages: &'a mut Streaming<M>,
    cancel: &'a CancellationToken,
    error: Option<RecvError<M>>,
}

impl<'a, M: Chunk> ChunkReceiver<'a, M> {
    /// Creates a receiver over `messages` for the session that `cancel` ends.
    pub fn new(messages: &'a mut Streaming<M>, cancel: &'a CancellationToken) -> Self {
        Self {
            messages,
            cancel,
            error: None,
        }
    }
}

#[cfg(feature = "server")]
impl<M: Chunk + Cancel> ChunkReceiver<'_, M> {
    /// Returns the status a `Send` or `Dispatch` call ends with when the
    /// transfer ended short of its last chunk, consuming the receiver.
    ///
    /// Returns `None` if the transfer did not end short.
    pub fn into_error(self) -> Option<Status> {
        self.error.map(|error| match error {
            RecvError::SessionClosed => Status::unavailable("registration closed"),
            RecvError::UnexpectedMessage(message) if message.is_cancel() => {
                Status::cancelled("transfer cancelled")
            }
            RecvError::UnexpectedMessage(_) => {
                Status::invalid_argument("the message must be a chunk or a cancel")
            }
            RecvError::UnexpectedEof => {
                Status::aborted("request stream closed before the last chunk")
            }
            RecvError::Status(_) => Status::aborted("request stream failed"),
        })
    }
}

#[async_trait]
impl<M: Chunk + Send + 'static> Receiver<Segment> for ChunkReceiver<'_, M> {
    async fn recv(&mut self) -> Result<Segment, stream::RecvError> {
        let segment = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => Err(RecvError::SessionClosed),
            message = self.messages.message() => match message {
                Ok(Some(message)) => message.into_chunk().map_err(RecvError::UnexpectedMessage),
                Ok(None) => Err(RecvError::UnexpectedEof),
                Err(status) => Err(RecvError::Status(status)),
            },
        };
        segment.map_err(|error| {
            debug!(%error, "transfer ended short of its last chunk");
            self.error.get_or_insert(error);
            stream::RecvError
        })
    }
}

/// A [`ChunkReceiver`] over the request stream of a `Send` or `Dispatch` call,
/// which also holds the client feeding it to the session's bounds.
///
/// Besides whatever ends the stream, a chunk above the size the session
/// negotiated, an empty chunk before the last, the client falling behind the
/// `Feed` bound, or the bytes disagreeing with a declared size end the
/// transfer. The BPA sees only [`stream::RecvError`]; the status that ended
/// the transfer is kept for [`into_error`](BoundedChunkReceiver::into_error).
///
/// The `Feed` bound is the transfer's [`Budget`]: each wait for the next
/// segment is a wait on the client, and the time the BPA takes between them is
/// not. The rate at which a client pushes chunks is not bounded here: the
/// server reads one only when the BPA asks for it, so HTTP/2 flow control
/// paces the client, and any chunk size up to the agreed one is legal.
#[cfg(feature = "server")]
pub struct BoundedChunkReceiver<'a, M> {
    inner: ChunkReceiver<'a, M>,
    budget: Budget<'a>,
    moved: u64,
    max_chunk_size: u64,
    declared_size: Option<u64>,
    error: Option<Status>,
}

#[cfg(feature = "server")]
impl<'a, M: Chunk + Cancel> BoundedChunkReceiver<'a, M> {
    /// Creates a receiver over `messages` for the session `timeouts` belongs
    /// to and bounds, whose agreed chunk size is `max_chunk_size`, holding the
    /// transfer to `declared_size` bytes if the client declared one.
    ///
    /// A declaration is binding, unlike the advisory `total_len` of the BPA's
    /// ADU send: a transfer that ends at any other size fails.
    ///
    /// # Errors
    ///
    /// Returns `RESOURCE_EXHAUSTED` if the declaration is above
    /// [`MAX_DECLARED_TRANSFER_SIZE`], before any byte is read.
    pub fn new(
        messages: &'a mut Streaming<M>,
        timeouts: &'a Timeouts,
        max_chunk_size: MaxChunkSize,
        declared_size: Option<u64>,
    ) -> Result<Self, Status> {
        if let Some(declared_size) = declared_size
            && declared_size > MAX_DECLARED_TRANSFER_SIZE
        {
            return Err(Status::resource_exhausted(format!(
                "a declared transfer of {declared_size} bytes exceeds the limit of {MAX_DECLARED_TRANSFER_SIZE} bytes"
            )));
        }

        Ok(Self {
            inner: ChunkReceiver::new(messages, timeouts.cancel_token()),
            budget: Budget::new(timeouts, Stage::Feed),
            moved: 0,
            max_chunk_size: max_chunk_size.get() as u64,
            declared_size,
            error: None,
        })
    }

    /// Returns the status that ended the transfer short of its last segment,
    /// consuming the receiver: a bound the client crossed, or else whatever
    /// ended the stream.
    ///
    /// Returns `None` if the transfer did not end short.
    pub fn into_error(self) -> Option<Status> {
        let Self { inner, error, .. } = self;
        error.or_else(|| inner.into_error())
    }

    /// Accounts for `segment` against the agreed chunk size and the declared
    /// size, and returns it.
    ///
    /// # Errors
    ///
    /// Returns `RESOURCE_EXHAUSTED` if the segment is above the agreed chunk
    /// size, and `INVALID_ARGUMENT` if it is an empty segment that does not
    /// end the transfer, if more has now arrived than was declared, or if it
    /// is the final segment and less did.
    fn account(&mut self, segment: Segment) -> Result<Segment, Status> {
        let last = matches!(segment, Segment::Final(_));
        let len = segment_len(&segment);
        self.moved = self.moved.saturating_add(len);
        if len > self.max_chunk_size {
            return Err(Status::resource_exhausted(format!(
                "a chunk of {len} bytes exceeds the agreed {} bytes",
                self.max_chunk_size
            )));
        }
        // A stream of empty chunks neither finishes nor grows, so no transport
        // bound ends it.
        if len == 0 && !last {
            return Err(Status::invalid_argument(
                "only the last chunk of a transfer may be empty",
            ));
        }
        if let Some(declared_size) = self.declared_size {
            if self.moved > declared_size {
                return Err(Status::invalid_argument(format!(
                    "the transfer declared {declared_size} bytes, more arrived"
                )));
            }
            if last && self.moved != declared_size {
                return Err(Status::invalid_argument(format!(
                    "the transfer declared {declared_size} bytes, only {} arrived",
                    self.moved
                )));
            }
        }
        Ok(segment)
    }
}

#[cfg(feature = "server")]
#[async_trait]
impl<M: Chunk + Cancel + Send + 'static> Receiver<Segment> for BoundedChunkReceiver<'_, M> {
    async fn recv(&mut self) -> Result<Segment, stream::RecvError> {
        let result = match self.budget.spend(self.moved, self.inner.recv()).await {
            Ok(Ok(segment)) => self.account(segment),
            // What ended the stream is the inner receiver's to report.
            Ok(Err(error)) => return Err(error),
            Err(status) => Err(status),
        };
        result.map_err(|status| {
            self.error.get_or_insert(status);
            stream::RecvError
        })
    }
}

#[cfg(all(test, feature = "server"))]
mod tests {
    use core::{num::NonZeroU64, time::Duration};

    use hardy_bpa::Bytes;
    use http_body::Frame;
    use http_body_util::StreamBody;
    use prost::Message;
    use tokio::time::sleep;
    use tokio_stream::{self, StreamExt};
    use tonic::{Code, codec::Codec};
    use tonic_prost::ProstCodec;

    use super::*;
    use crate::{
        MAX_TRANSFER_SIZE,
        application::{SendMetadata, SendRequest, send_request},
        limits::Limits,
    };

    // Frames `message` as a request stream carries it.
    fn frame_message(message: SendRequest) -> Bytes {
        let payload = message.encode_to_vec();
        let mut frame = Vec::with_capacity(payload.len() + 5);
        frame.push(0);
        frame.extend_from_slice(&u32::try_from(payload.len()).unwrap().to_be_bytes());
        frame.extend_from_slice(&payload);
        Bytes::from(frame)
    }

    // Frames the chunk message of `segment` as a request stream carries it.
    fn frame_segment(segment: Segment) -> Bytes {
        frame_message(SendRequest::chunk(segment))
    }

    // A request stream that carries the already framed `frames`, one every
    // `delay`, and then stays open and silent.
    fn frames_every(frames: Vec<Bytes>, delay: Duration) -> Streaming<SendRequest> {
        let frames = tokio_stream::iter(frames)
            .then(move |frame| async move {
                sleep(delay).await;
                Ok::<_, Status>(Frame::data(frame))
            })
            .chain(tokio_stream::pending());
        Streaming::new_request(
            ProstCodec::<SendRequest, SendRequest>::default().decoder(),
            StreamBody::new(frames),
            None,
            None,
        )
    }

    // A request stream that carries `segments`, one every `delay`, and then
    // stays open and silent.
    fn segments_every(segments: Vec<Segment>, delay: Duration) -> Streaming<SendRequest> {
        frames_every(segments.into_iter().map(frame_segment).collect(), delay)
    }

    // A request stream that carries `segments` the moment they are asked for
    // and then closes.
    fn segments_then_close(segments: Vec<Segment>) -> Streaming<SendRequest> {
        let frames = tokio_stream::iter(segments.into_iter().map(frame_segment))
            .map(|frame| Ok::<_, Status>(Frame::data(frame)));
        Streaming::new_request(
            ProstCodec::<SendRequest, SendRequest>::default().decoder(),
            StreamBody::new(frames),
            None,
            None,
        )
    }

    // A request stream that carries `segments` the moment they are asked for.
    fn segments_at_once(segments: Vec<Segment>) -> Streaming<SendRequest> {
        segments_every(segments, Duration::ZERO)
    }

    // A request stream of `count` one byte segments, one every `delay`.
    fn one_byte_segments(count: usize, delay: Duration) -> Streaming<SendRequest> {
        segments_every(
            (0..count)
                .map(|_| Segment::Next(Bytes::from_static(b"1")))
                .collect(),
            delay,
        )
    }

    // The timeouts of a session holding its clients to a minimum rate.
    fn rated_timeouts() -> Timeouts {
        Timeouts::new(
            Limits {
                idle: Duration::from_secs(30),
                grace: Duration::from_secs(30),
                min_rate: NonZeroU64::new(1024),
                ..Limits::default()
            },
            CancellationToken::new(),
        )
    }

    // The timeouts of a session with time to spare.
    fn unhurried_timeouts() -> Timeouts {
        Timeouts::new(Limits::default(), CancellationToken::new())
    }

    fn receiver<'a>(
        messages: &'a mut Streaming<SendRequest>,
        timeouts: &'a Timeouts,
    ) -> BoundedChunkReceiver<'a, SendRequest> {
        BoundedChunkReceiver::new(messages, timeouts, MaxChunkSize::default(), None).unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_at_one_byte_per_second_is_stalled_once_its_grace_is_spent() {
        let timeouts = rated_timeouts();
        let mut messages = one_byte_segments(60, Duration::from_secs(1));
        let mut receiver = receiver(&mut messages, &timeouts);

        let mut count = 0;
        while receiver.recv().await.is_ok() {
            count += 1;
        }

        assert_eq!(count, 30, "a client must survive its grace and no more");
        let status = receiver
            .into_error()
            .expect("one byte per second must not outlive a 1024 byte/s minimum");
        assert_eq!(status.code(), Code::DeadlineExceeded);
        assert_eq!(timeouts.timed_out().await, Stage::Feed);
    }

    #[tokio::test(start_paused = true)]
    async fn a_prompt_client_does_not_pay_for_the_bpa_s_time() {
        let timeouts = rated_timeouts();
        let mut messages = one_byte_segments(60, Duration::ZERO);
        let mut receiver = receiver(&mut messages, &timeouts);

        for _ in 0..60 {
            assert!(
                matches!(receiver.recv().await, Ok(Segment::Next(bytes)) if bytes == "1"),
                "a client answering at once must never be stalled"
            );
            // The BPA takes longer over one segment than the whole budget.
            sleep(Duration::from_secs(60)).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_that_stops_feeding_is_stalled_and_the_stall_is_kept() {
        let timeouts = rated_timeouts();
        let mut messages = segments_at_once(vec![Segment::Next(Bytes::from_static(b"one"))]);
        let mut receiver = receiver(&mut messages, &timeouts);

        assert!(matches!(receiver.recv().await, Ok(Segment::Next(bytes)) if bytes == "one"));
        assert!(receiver.recv().await.is_err(), "a silent client must stall");

        let status = receiver
            .into_error()
            .expect("the stall is this receiver's to report");
        assert_eq!(status.code(), Code::DeadlineExceeded);
        assert_eq!(timeouts.timed_out().await, Stage::Feed);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stream_that_closes_early_is_reported_when_no_bound_was_crossed() {
        let timeouts = unhurried_timeouts();
        let mut messages = segments_then_close(vec![Segment::Next(Bytes::from_static(b"one"))]);
        let mut receiver = receiver(&mut messages, &timeouts);

        assert!(matches!(receiver.recv().await, Ok(Segment::Next(bytes)) if bytes == "one"));
        assert!(receiver.recv().await.is_err());

        let status = receiver
            .into_error()
            .expect("the stream's ending must be reported through the bounded receiver");
        assert_eq!(status.code(), Code::Aborted);
        assert_eq!(
            status.message(),
            "request stream closed before the last chunk"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_chunk_above_the_agreed_size_ends_the_transfer() {
        let timeouts = unhurried_timeouts();
        let mut messages = segments_at_once(vec![Segment::Next(Bytes::from(vec![0u8; 4097]))]);
        let mut receiver = BoundedChunkReceiver::new(
            &mut messages,
            &timeouts,
            MaxChunkSize::new(4096).unwrap(),
            None,
        )
        .unwrap();

        assert!(receiver.recv().await.is_err());

        let status = receiver
            .into_error()
            .expect("an oversize chunk is this receiver's to report");
        assert_eq!(status.code(), Code::ResourceExhausted);
        assert_eq!(
            status.message(),
            "a chunk of 4097 bytes exceeds the agreed 4096 bytes"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_empty_chunk_before_the_last_ends_the_transfer() {
        let timeouts = unhurried_timeouts();
        let mut messages = segments_at_once(vec![Segment::Next(Bytes::new())]);
        let mut receiver = receiver(&mut messages, &timeouts);

        assert!(receiver.recv().await.is_err());

        let status = receiver
            .into_error()
            .expect("an empty chunk is this receiver's to report");
        assert_eq!(status.code(), Code::InvalidArgument);
        assert_eq!(
            status.message(),
            "only the last chunk of a transfer may be empty"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_message_that_is_neither_a_chunk_nor_a_cancel_ends_the_transfer() {
        let timeouts = unhurried_timeouts();
        let metadata = SendRequest {
            request: Some(send_request::Request::Metadata(SendMetadata::default())),
        };
        let mut messages = frames_every(vec![frame_message(metadata)], Duration::ZERO);
        let mut receiver = receiver(&mut messages, &timeouts);

        assert!(receiver.recv().await.is_err());

        let status = receiver
            .into_error()
            .expect("a stray message is this receiver's to report");
        assert_eq!(status.code(), Code::InvalidArgument);
        assert_eq!(status.message(), "the message must be a chunk or a cancel");
    }

    #[tokio::test(start_paused = true)]
    async fn an_empty_last_chunk_ends_the_transfer_normally() {
        let timeouts = unhurried_timeouts();
        let mut messages = segments_at_once(vec![Segment::Final(Bytes::new())]);
        let mut receiver = receiver(&mut messages, &timeouts);

        assert!(matches!(receiver.recv().await, Ok(Segment::Final(bytes)) if bytes.is_empty()));
        assert!(
            receiver.into_error().is_none(),
            "an empty last chunk ends a transfer, it does not break one"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_transfer_is_held_to_its_declared_size() {
        let timeouts = unhurried_timeouts();
        let mut messages = segments_at_once(vec![
            Segment::Next(Bytes::from_static(b"four")),
            Segment::Final(Bytes::from_static(b"four")),
        ]);
        let mut receiver =
            BoundedChunkReceiver::new(&mut messages, &timeouts, MaxChunkSize::default(), Some(5))
                .unwrap();

        assert!(matches!(receiver.recv().await, Ok(Segment::Next(bytes)) if bytes == "four"));
        assert!(receiver.recv().await.is_err());

        let status = receiver
            .into_error()
            .expect("a declaration mismatch is this receiver's to report");
        assert_eq!(status.code(), Code::InvalidArgument);
        assert_eq!(
            status.message(),
            "the transfer declared 5 bytes, more arrived"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_declaration_above_the_transfer_limit_is_refused_before_reading() {
        let timeouts = unhurried_timeouts();
        let mut messages = segments_at_once(Vec::new());
        let Err(status) = BoundedChunkReceiver::new(
            &mut messages,
            &timeouts,
            MaxChunkSize::default(),
            Some(MAX_TRANSFER_SIZE + 1),
        ) else {
            panic!("a declaration above the limit must be refused");
        };
        assert_eq!(status.code(), Code::ResourceExhausted);
        assert_eq!(
            status.message(),
            format!(
                "a declared transfer of {} bytes exceeds the limit of {MAX_DECLARED_TRANSFER_SIZE} bytes",
                MAX_TRANSFER_SIZE + 1
            )
        );
    }
}
