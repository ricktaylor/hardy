//! The sending end of a chunked transfer.
//!
//! [`ChunkSender`] moves a segment stream onto the channel feeding a call, a
//! chunk at a time, for either end of the wire. [`BoundedChunkSender`] wraps
//! it for the server, holding the client reading the other end to the
//! session's bounds.

use hardy_bpa::stream::{Receiver, RecvError, Segment};
use tokio::sync::mpsc::{Sender, error::SendError};
#[cfg(feature = "server")]
use tonic::Status;

#[cfg(feature = "client")]
use crate::grammar::Cancel;
#[cfg(feature = "server")]
use crate::{
    chunking::{BUFFERED_CHUNKS, Budget, segment_len},
    timeouts::{Stage, Timeouts},
};
use crate::{
    chunking::{MaxChunkSize, chunks},
    grammar::Chunk,
};

/// Moves a BPA-side segment stream onto the channel feeding a call, as `chunk`
/// messages of at most the session's chunk size ended by `last_chunk`.
///
/// Nothing is sent after the first failure of either end: a stream that
/// ends before its final segment, or a channel whose call has answered or
/// been dropped.
pub struct ChunkSender<'a, M> {
    messages_tx: Sender<M>,
    stream: &'a mut dyn Receiver<Segment>,
    max_chunk_size: MaxChunkSize,
}

impl<'a, M: Chunk> ChunkSender<'a, M> {
    /// Creates a sender from `stream` onto `messages_tx`, chunking at the
    /// session's `max_chunk_size`.
    pub fn new(
        messages_tx: Sender<M>,
        stream: &'a mut dyn Receiver<Segment>,
        max_chunk_size: MaxChunkSize,
    ) -> Self {
        Self {
            messages_tx,
            stream,
            max_chunk_size,
        }
    }

    async fn pull(&mut self) -> Result<Segment, RecvError> {
        self.stream.recv().await
    }

    /// Splits `segment` into chunks of at most the session's chunk size.
    fn chunks(&self, segment: Segment) -> impl Iterator<Item = Segment> + use<M> {
        chunks(segment, self.max_chunk_size)
    }

    /// Sends one chunk, waiting for capacity on the channel.
    ///
    /// # Errors
    ///
    /// Returns the chunk back if the channel is closed, because the call has
    /// answered or been dropped.
    async fn send(&mut self, chunk: Segment) -> Result<(), SendError<M>> {
        self.messages_tx.send(M::chunk(chunk)).await
    }

    /// Waits until the channel has capacity for `depth` messages.
    ///
    /// The call has then taken all but that many messages off the channel.
    ///
    /// # Errors
    ///
    /// Returns an error if the channel is closed.
    #[cfg(feature = "server")]
    async fn wait_for_capacity(&mut self, depth: usize) -> Result<(), SendError<()>> {
        self.messages_tx.reserve_many(depth).await.map(drop)
    }
}

#[cfg(feature = "client")]
impl<M: Chunk + Cancel> ChunkSender<'_, M> {
    /// Sends `metadata` and then every chunk of the stream, returning once the
    /// transfer is sent, cancelled, or the channel is closed.
    ///
    /// If the stream fails before its final segment the sender sends a
    /// `cancel` so the server discards the partial transfer.
    pub async fn send_all(mut self, metadata: M) {
        if self.messages_tx.send(metadata).await.is_err() {
            return;
        }
        loop {
            let Ok(segment) = self.pull().await else {
                let _ = self.messages_tx.send(M::cancel()).await;
                return;
            };
            let last = matches!(segment, Segment::Final(_));
            for chunk in self.chunks(segment) {
                if self.send(chunk).await.is_err() {
                    return;
                }
            }
            if last {
                return;
            }
        }
    }
}

/// A [`ChunkSender`] onto the response channel of a `Receive` or `Forward`
/// call, which also holds the client reading it to the session's bounds.
///
/// The pull from the BPA is unbounded, because bounding it would charge the
/// client for the server's slowness. A stream that ends before its final
/// segment breaks the transfer with `ABORTED`, since the client must not act on
/// the partial bytes. Each send waits for capacity on the channel under the
/// `Drain` bound: a client that stops reading is stalled, and a client that
/// dropped the call ends the transfer.
///
/// The `Drain` bound is the transfer's [`Budget`]: a send only waits once the
/// channel is full, which is the client not reading, so a send the channel
/// takes at once costs nothing.
///
/// The channel is the one a collection opens, with capacity for
/// [`BUFFERED_CHUNKS`] chunks and one more message, which the exchange
/// reserves for the message that ends the call and the sender never uses.
#[cfg(feature = "server")]
pub struct BoundedChunkSender<'a, Rsp> {
    inner: ChunkSender<'a, Result<Rsp, Status>>,
    budget: Budget<'a>,
    moved: u64,
}

#[cfg(feature = "server")]
impl<'a, Rsp: Chunk> BoundedChunkSender<'a, Rsp> {
    /// Creates a sender from `stream` onto `responses_tx`, chunking at the
    /// session's `max_chunk_size`, whose waits `timeouts` bounds at
    /// [`Stage::Drain`].
    pub fn new(
        responses_tx: Sender<Result<Rsp, Status>>,
        timeouts: &'a Timeouts,
        stream: &'a mut dyn Receiver<Segment>,
        max_chunk_size: MaxChunkSize,
    ) -> Self {
        Self {
            inner: ChunkSender::new(responses_tx, stream, max_chunk_size),
            budget: Budget::new(timeouts, Stage::Drain),
            moved: 0,
        }
    }

    /// Moves segments from the stream onto the channel until a
    /// [`Segment::Final`] has been sent and the client has taken every
    /// chunk off the channel.
    ///
    /// Returning only once the channel has flushed keeps the tail of the
    /// transfer under the `Drain` bound, which credits the bytes moved, rather
    /// than under whatever bound the caller applies to what the client owes
    /// after the last chunk.
    ///
    /// Dropping the future ends the transfer: the segments pulled and not yet
    /// sent are dropped with it, so the sender must not be driven again, and
    /// the BPA re-reads the bundle.
    ///
    /// # Errors
    ///
    /// Fails with `ABORTED` if the stream ends before its final segment,
    /// `CANCELLED` if the client dropped the call, and `DEADLINE_EXCEEDED`,
    /// recorded at [`Stage::Drain`], if the client stopped reading.
    pub async fn send_all(&mut self) -> Result<(), Status> {
        loop {
            // The BPA's stream carries no reason, so none is stated.
            let segment = self
                .inner
                .pull()
                .await
                .map_err(|_| Status::aborted("the bundle was withdrawn"))?;
            let last = matches!(segment, Segment::Final(_));
            for chunk in self.inner.chunks(segment) {
                self.send(chunk).await?;
            }
            if last {
                return self.flush().await;
            }
        }
    }

    /// Sends one chunk, waiting for capacity under the `Drain` bound.
    async fn send(&mut self, chunk: Segment) -> Result<(), Status> {
        let len = segment_len(&chunk);
        self.budget
            .spend(self.moved, self.inner.send(chunk))
            .await?
            .map_err(|_| Status::cancelled("the client dropped the call"))?;
        self.moved = self.moved.saturating_add(len);

        Ok(())
    }

    /// Waits, under the `Drain` bound, until the channel has capacity for
    /// [`BUFFERED_CHUNKS`] messages again, which is when the client has taken
    /// the last chunk.
    async fn flush(&mut self) -> Result<(), Status> {
        self.budget
            .spend(self.moved, self.inner.wait_for_capacity(BUFFERED_CHUNKS))
            .await?
            .map_err(|_| Status::cancelled("the client dropped the call"))?;

        Ok(())
    }
}

#[cfg(all(test, feature = "server"))]
mod tests {
    use core::{iter::once, time::Duration};

    use hardy_async::CancellationToken;
    use hardy_bpa::{Bytes, async_trait, stream::RecvError};
    use tokio::sync::mpsc::{self, OwnedPermit, error::TryRecvError};
    use tonic::Code;

    use super::*;
    use crate::{
        application::{ReceiveResponse, receive_response},
        limits::Limits,
    };

    type Channel = (
        mpsc::Sender<Result<ReceiveResponse, Status>>,
        mpsc::Receiver<Result<ReceiveResponse, Status>>,
    );

    // Opens a channel of the shape a collection opens.
    fn collection_channel() -> Channel {
        mpsc::channel(BUFFERED_CHUNKS + 1)
    }

    // Reserves the permit a collection keeps for the message that ends the
    // call, which the sender may not use.
    fn reserve_ending(
        responses_tx: &mpsc::Sender<Result<ReceiveResponse, Status>>,
    ) -> OwnedPermit<Result<ReceiveResponse, Status>> {
        responses_tx
            .clone()
            .try_reserve_owned()
            .expect("a freshly created channel has spare capacity")
    }

    // The timeouts of a session a client has already outlasted, so the first
    // wait a sender makes is one too many.
    fn stalled_timeouts() -> Timeouts {
        Timeouts::new(
            Limits {
                idle: Duration::ZERO,
                grace: Duration::ZERO,
                ..Limits::default()
            },
            CancellationToken::new(),
        )
    }

    // The timeouts of a session with time to spare.
    fn unhurried_timeouts() -> Timeouts {
        Timeouts::new(Limits::default(), CancellationToken::new())
    }

    // Asserts that `status` is what a sender the client outlasted breaks
    // with, and that `timeouts` recorded the stall at the drain stage.
    async fn assert_stalled_draining(status: &Status, timeouts: &Timeouts) {
        assert_eq!(status.code(), Code::DeadlineExceeded);
        assert_eq!(timeouts.timed_out().await, Stage::Drain);
    }

    struct EndedStream;

    #[async_trait]
    impl Receiver<Segment> for EndedStream {
        async fn recv(&mut self) -> Result<Segment, RecvError> {
            Err(RecvError)
        }
    }

    // Yields the segments in order, then ends.
    struct Segments(Vec<Segment>);

    #[async_trait]
    impl Receiver<Segment> for Segments {
        async fn recv(&mut self) -> Result<Segment, RecvError> {
            if self.0.is_empty() {
                Err(RecvError)
            } else {
                Ok(self.0.remove(0))
            }
        }
    }

    #[tokio::test]
    async fn a_stream_that_ends_early_aborts_the_transfer() {
        let (responses_tx, mut responses_rx) = collection_channel();
        let timeouts = unhurried_timeouts();
        let mut stream = EndedStream;
        let mut sender = BoundedChunkSender::new(
            responses_tx.clone(),
            &timeouts,
            &mut stream,
            MaxChunkSize::default(),
        );

        let status = sender
            .send_all()
            .await
            .expect_err("a stream that ends early must break the transfer");
        assert_eq!(status.code(), Code::Aborted);

        assert!(
            matches!(responses_rx.try_recv(), Err(TryRecvError::Empty)),
            "the status is the exchange's to send, through the permit it holds"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_that_stops_reading_stalls_at_the_drain_stage() {
        let (responses_tx, mut responses_rx) = collection_channel();
        let _ending = reserve_ending(&responses_tx);
        let mut stream = Segments(
            (0..BUFFERED_CHUNKS)
                .map(|_| Segment::Next(Bytes::from_static(b"fits")))
                .chain(once(Segment::Final(Bytes::from_static(b"stalls"))))
                .collect(),
        );
        let timeouts = stalled_timeouts();
        let mut sender = BoundedChunkSender::new(
            responses_tx.clone(),
            &timeouts,
            &mut stream,
            MaxChunkSize::default(),
        );

        let status = sender
            .send_all()
            .await
            .expect_err("a chunk the channel cannot take must break as stalled");
        assert_stalled_draining(&status, &timeouts).await;

        for _ in 0..BUFFERED_CHUNKS {
            let Some(Ok(ReceiveResponse {
                response: Some(receive_response::Response::Chunk(chunk)),
            })) = responses_rx.recv().await
            else {
                panic!("expected the sent chunk");
            };
            assert_eq!(chunk, Bytes::from_static(b"fits"));
        }

        assert!(
            matches!(responses_rx.try_recv(), Err(TryRecvError::Empty)),
            "the stall is the exchange's to send, through the permit it holds"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_that_leaves_the_tail_unread_stalls_at_the_drain_stage() {
        let (responses_tx, mut responses_rx) = collection_channel();
        let _ending = reserve_ending(&responses_tx);
        let mut stream = Segments(vec![Segment::Final(Bytes::from_static(b"tail"))]);
        let timeouts = stalled_timeouts();
        let mut sender = BoundedChunkSender::new(
            responses_tx.clone(),
            &timeouts,
            &mut stream,
            MaxChunkSize::default(),
        );

        let status = sender
            .send_all()
            .await
            .expect_err("a last chunk nobody reads must break as stalled");
        assert_stalled_draining(&status, &timeouts).await;

        let Some(Ok(ReceiveResponse {
            response: Some(receive_response::Response::LastChunk(chunk)),
        })) = responses_rx.recv().await
        else {
            panic!("expected the sent last chunk");
        };
        assert_eq!(chunk, Bytes::from_static(b"tail"));
    }

    #[tokio::test]
    async fn a_transfer_completes_once_the_client_has_taken_the_last_chunk() {
        let (responses_tx, mut responses_rx) = collection_channel();
        let _ending = reserve_ending(&responses_tx);
        let mut stream = Segments(vec![
            Segment::Next(Bytes::from_static(b"head")),
            Segment::Final(Bytes::from_static(b"tail")),
        ]);
        let timeouts = unhurried_timeouts();
        let mut sender = BoundedChunkSender::new(
            responses_tx.clone(),
            &timeouts,
            &mut stream,
            MaxChunkSize::default(),
        );

        let handle = tokio::spawn(async move {
            let mut chunks = Vec::new();
            for _ in 0..2 {
                let Some(Ok(ReceiveResponse {
                    response: Some(chunk),
                })) = responses_rx.recv().await
                else {
                    panic!("expected a chunk");
                };
                chunks.push(chunk);
            }
            (chunks, responses_rx)
        });

        sender
            .send_all()
            .await
            .expect("a transfer the client reads must complete");

        let (chunks, mut responses_rx) = handle.await.expect("the reader must not panic");
        assert_eq!(
            chunks,
            [
                receive_response::Response::Chunk(Bytes::from_static(b"head")),
                receive_response::Response::LastChunk(Bytes::from_static(b"tail")),
            ]
        );
        assert!(
            matches!(responses_rx.try_recv(), Err(TryRecvError::Empty)),
            "nothing follows the last chunk on the sender's side"
        );
    }
}
