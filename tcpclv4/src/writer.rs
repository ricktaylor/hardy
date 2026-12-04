use core::{fmt::Debug, future::pending, time::Duration};
use std::ops::ControlFlow;

use futures::{Sink, SinkExt as _};
use tokio::{
    sync::{
        mpsc::{self, error::TryRecvError},
        oneshot,
    },
    time::{Instant, sleep},
};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use crate::codec::Message;

/// Failure modes of [`WriterHandle::send`]. Two variants instead of a
/// tri-state `Result<bool, E>`: a closed writer cannot be mistaken for
/// success by a caller that only propagates the error case.
#[derive(Debug, thiserror::Error)]
pub enum SendError<E> {
    /// The writer has closed; the message was not sent.
    #[error("the writer has closed")]
    Closed,
    /// The transport write failed.
    #[error("transport write failed")]
    Transport(E),
}

// Commands sent to the session writer task.
pub enum WriteCommand<E> {
    // Send a message, flush, and report the result.
    Send {
        msg: Message,
        result: oneshot::Sender<Result<(), E>>,
    },
    // Queue a message for transmission without waiting for completion. The
    // writer flushes once its command queue runs dry; a write failure closes
    // the writer, which later commands observe as a closed channel.
    Feed {
        msg: Message,
    },
    // Close the writer.
    Close,
}

// Handle for sending commands to the writer task.
pub struct WriterHandle<E> {
    tx: mpsc::Sender<WriteCommand<E>>,
}

impl<E> Clone for WriterHandle<E> {
    fn clone(&self) -> Self {
        Self {
            tx: self.tx.clone(),
        }
    }
}

// Reserved space for feeding a single message, obtained via
// [WriterHandle::reserve].
pub struct FeedPermit<'a, E>(mpsc::Permit<'a, WriteCommand<E>>);

impl<E> FeedPermit<'_, E> {
    // Queue the message on the reserved slot. Never blocks.
    pub fn feed(self, msg: Message) {
        self.0.send(WriteCommand::Feed { msg });
    }
}

impl<E> WriterHandle<E> {
    pub fn new(tx: mpsc::Sender<WriteCommand<E>>) -> Self {
        Self { tx }
    }

    // Send a message, wait for it to be written and flushed.
    pub async fn send(&self, msg: Message) -> Result<(), SendError<E>> {
        let (result_tx, result_rx) = oneshot::channel();
        if self
            .tx
            .send(WriteCommand::Send {
                msg,
                result: result_tx,
            })
            .await
            .is_err()
        {
            return Err(SendError::Closed);
        }
        match result_rx.await {
            // The writer died before reporting
            Err(_) => Err(SendError::Closed),
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(SendError::Transport(e)),
        }
    }

    // Queue a message without waiting for the write to complete. Write errors
    // surface as a closed writer on a later command.
    // Returns false if the writer has closed.
    pub async fn feed(&self, msg: Message) -> bool {
        self.tx.send(WriteCommand::Feed { msg }).await.is_ok()
    }

    // Reserve space for one message, waiting until the writer has room.
    // Returns None if the writer has closed.
    //
    // Reservation is cancel-safe and the returned permit queues its message
    // without blocking, so a caller can reserve inside a select that
    // concurrently processes inbound messages.
    pub async fn reserve(&self) -> Option<FeedPermit<'_, E>> {
        self.tx.reserve().await.ok().map(FeedPermit)
    }

    // Request the writer to close.
    pub async fn close(&self) {
        _ = self.tx.send(WriteCommand::Close).await;
    }
}

// Session writer that handles keepalives independently of the main session
// loop.
//
// This runs in its own task so that keepalives are sent even when the session
// is busy elsewhere, and so the session can apply backpressure at the command
// channel rather than blocking on transport writes.
pub struct SessionWriter<W>
where
    W: Sink<Message> + Unpin,
{
    writer: W,
    from_session: mpsc::Receiver<WriteCommand<W::Error>>,
    keepalive_interval: Option<Duration>,
    cancel_token: CancellationToken,
}

impl<W> SessionWriter<W>
where
    W: Sink<Message> + Unpin,
    W::Error: Debug,
{
    pub fn new(
        writer: W,
        from_session: mpsc::Receiver<WriteCommand<W::Error>>,
        keepalive_interval: Option<Duration>,
        cancel_token: CancellationToken,
    ) -> Self {
        Self {
            writer,
            from_session,
            keepalive_interval,
            cancel_token,
        }
    }

    // Runs the writer task, flushing once the command queue runs dry so that
    // consecutive `Feed`s stream into the transport without a flush between
    // them.
    pub async fn run(mut self) {
        let mut last_sent = Instant::now();
        let mut needs_flush = false;

        loop {
            // Drain any queued commands before flushing fed messages. The
            // drain checks cancellation itself: under sustained feeds it
            // never reaches the select below, and every socket write inside
            // handle_command is raced against the token.
            if needs_flush {
                if self.cancel_token.is_cancelled() {
                    debug!("Writer cancelled");
                    break;
                }
                match self.from_session.try_recv() {
                    Ok(cmd) => {
                        if self
                            .handle_command(cmd, &mut last_sent, &mut needs_flush)
                            .await
                            .is_break()
                        {
                            break;
                        }
                    }
                    Err(TryRecvError::Empty) => {
                        let cancel_token = self.cancel_token.clone();
                        let flushed = tokio::select! {
                            biased;
                            _ = cancel_token.cancelled() => {
                                debug!("Writer cancelled");
                                break;
                            }
                            r = self.writer.flush() => r,
                        };
                        if flushed.is_err() {
                            debug!("Failed to flush, closing writer");
                            break;
                        }
                        needs_flush = false;
                    }
                    Err(TryRecvError::Disconnected) => break,
                }
                continue;
            }

            let keepalive_sleep = if let Some(interval) = self.keepalive_interval {
                let elapsed = last_sent.elapsed();
                if elapsed >= interval {
                    // Send keepalive immediately, raced against cancellation
                    // like every other socket write
                    let cancel_token = self.cancel_token.clone();
                    let sent = tokio::select! {
                        biased;
                        _ = cancel_token.cancelled() => {
                            debug!("Writer cancelled");
                            break;
                        }
                        r = self.writer.send(Message::Keepalive) => r,
                    };
                    if sent.is_err() {
                        debug!("Failed to send keepalive, closing writer");
                        break;
                    }
                    last_sent = Instant::now();
                    continue;
                }
                Some(interval - elapsed)
            } else {
                None
            };

            tokio::select! {
                biased;

                _ = self.cancel_token.cancelled() => {
                    debug!("Writer cancelled");
                    break;
                }

                cmd = self.from_session.recv() => {
                    let Some(cmd) = cmd else {
                        debug!("Writer command channel closed");
                        break;
                    };
                    if self.handle_command(cmd, &mut last_sent, &mut needs_flush).await.is_break() {
                        break;
                    }
                }

                _ = async {
                    if let Some(sleep_duration) = keepalive_sleep {
                        sleep(sleep_duration).await
                    } else {
                        pending::<()>().await
                    }
                } => {
                    let cancel_token = self.cancel_token.clone();
                    let sent = tokio::select! {
                        biased;
                        _ = cancel_token.cancelled() => {
                            debug!("Writer cancelled");
                            break;
                        }
                        r = self.writer.send(Message::Keepalive) => r,
                    };
                    if sent.is_err() {
                        debug!("Failed to send keepalive, closing writer");
                        break;
                    }
                    last_sent = Instant::now();
                }
            }
        }

        // Best-effort close, flushing anything still buffered. A failure here
        // drops fed-but-unflushed messages; safety holds via retransmission,
        // but leave the breadcrumb for whoever debugs the peer's retry.
        if self.writer.close().await.is_err() {
            debug!("Failed to close writer transport; unflushed messages dropped");
        }
    }

    async fn handle_command(
        &mut self,
        cmd: WriteCommand<W::Error>,
        last_sent: &mut Instant,
        needs_flush: &mut bool,
    ) -> ControlFlow<()> {
        let cancel_token = self.cancel_token.clone();
        match cmd {
            WriteCommand::Send { msg, result } => {
                let msg_type = msg.message_type();
                let r = tokio::select! {
                    biased;
                    _ = cancel_token.cancelled() => {
                        debug!("Writer cancelled");
                        // Dropping the result reports Closed to the caller
                        drop(result);
                        return ControlFlow::Break(());
                    }
                    r = self.writer.send(msg) => r,
                };
                // After a failed transport write the sink is almost certainly
                // dead: close, like the Feed path, rather than feeding frames
                // into a broken sink
                let failed = r.is_err();
                if failed {
                    debug!("Failed to send {msg_type:?}, closing writer");
                } else {
                    *last_sent = Instant::now();
                    // SinkExt::send flushes
                    *needs_flush = false;
                }
                _ = result.send(r);
                if failed {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            }
            WriteCommand::Feed { msg } => {
                let msg_type = msg.message_type();
                let r = tokio::select! {
                    biased;
                    _ = cancel_token.cancelled() => {
                        debug!("Writer cancelled");
                        return ControlFlow::Break(());
                    }
                    r = self.writer.feed(msg) => r,
                };
                if r.is_err() {
                    debug!("Failed to feed {msg_type:?}, closing writer");
                    return ControlFlow::Break(());
                }
                *last_sent = Instant::now();
                *needs_flush = true;
                ControlFlow::Continue(())
            }
            WriteCommand::Close => {
                debug!("Writer received close command");
                ControlFlow::Break(())
            }
        }
    }
}

// Creates a writer task and returns its handle. Setup is split from running
// so the caller spawns the writer in its own task pool.
pub fn create_writer<W>(
    writer: W,
    keepalive_interval: Option<Duration>,
    cancel_token: CancellationToken,
) -> (WriterHandle<W::Error>, SessionWriter<W>)
where
    W: Sink<Message> + Unpin,
    W::Error: Debug,
{
    // Bounded to 16 to provide backpressure while allowing segments to
    // stream. The buffered bytes scale with segment size: 16 x segment_mtu
    // per session (256 KiB at the default MRU, 16 MiB at a 1 MiB
    // segment-mru).
    let (tx, rx) = mpsc::channel(16);

    let handle = WriterHandle::new(tx);
    let writer_task = SessionWriter::new(writer, rx, keepalive_interval, cancel_token);

    (handle, writer_task)
}

#[cfg(test)]
mod tests {
    use core::{
        pin::Pin,
        task::{Context, Poll},
    };
    use std::io;

    use futures::Sink;
    use tokio::{
        sync::mpsc::{UnboundedReceiver, UnboundedSender, channel, unbounded_channel},
        time::{Duration, Instant},
    };
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::codec::{Error, Message, SessionTermMessage};

    #[tokio::test]
    async fn send_reports_closed_writer() {
        let (tx, rx) = channel::<WriteCommand<Error>>(1);
        drop(rx);
        let handle = WriterHandle::new(tx);
        assert!(matches!(
            handle.send(Message::Keepalive).await,
            Err(SendError::Closed)
        ));
    }

    // What the transport observed, in order.
    #[derive(Debug)]
    enum SinkEvent {
        Msg(Message),
        Flush,
        Close,
    }

    // A `Sink` that reports each operation on a channel the test awaits.
    struct RecordingSink {
        events: UnboundedSender<SinkEvent>,
        fail_send: bool,
    }

    fn recording_sink(fail_send: bool) -> (RecordingSink, UnboundedReceiver<SinkEvent>) {
        let (events, events_rx) = unbounded_channel();
        (RecordingSink { events, fail_send }, events_rx)
    }

    impl Sink<Message> for RecordingSink {
        type Error = Error;

        fn poll_ready(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
            Poll::Ready(Ok(()))
        }

        fn start_send(self: Pin<&mut Self>, item: Message) -> Result<(), Error> {
            if self.fail_send {
                return Err(Error::Io(io::Error::other("sink failed")));
            }
            _ = self.events.send(SinkEvent::Msg(item));
            Ok(())
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
            _ = self.events.send(SinkEvent::Flush);
            Poll::Ready(Ok(()))
        }

        fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
            _ = self.events.send(SinkEvent::Close);
            Poll::Ready(Ok(()))
        }
    }

    // On the paused clock the runtime advances to the next timer whenever
    // every task is blocked, so the keepalive schedule is exact.
    #[tokio::test(start_paused = true)]
    async fn run_emits_keepalives_when_idle_and_resets_on_send() {
        let interval = Duration::from_secs(5);
        let start = Instant::now();
        let (sink, mut events) = recording_sink(false);
        let (handle, writer) = create_writer(sink, Some(interval), CancellationToken::new());
        let task = tokio::spawn(writer.run());

        assert!(matches!(
            events.recv().await,
            Some(SinkEvent::Msg(Message::Keepalive))
        ));
        assert!(matches!(events.recv().await, Some(SinkEvent::Flush)));
        assert_eq!(start.elapsed(), interval);

        handle
            .send(Message::SessionTerm(SessionTermMessage::default()))
            .await
            .expect("send must succeed");
        let sent_at = Instant::now();
        assert!(matches!(
            events.recv().await,
            Some(SinkEvent::Msg(Message::SessionTerm(_)))
        ));
        assert!(matches!(events.recv().await, Some(SinkEvent::Flush)));

        assert!(matches!(
            events.recv().await,
            Some(SinkEvent::Msg(Message::Keepalive))
        ));
        assert_eq!(
            sent_at.elapsed(),
            interval,
            "the send must reset the idle clock"
        );

        // Dropping the last handle closes the command channel.
        drop(handle);
        assert!(matches!(events.recv().await, Some(SinkEvent::Flush)));
        assert!(matches!(events.recv().await, Some(SinkEvent::Close)));
        task.await.unwrap();
    }

    #[tokio::test]
    async fn run_flushes_once_when_feed_queue_runs_dry() {
        let (tx, rx) = channel(16);
        // Both feeds are queued before the writer starts so the drain sees
        // them back to back.
        for _ in 0..2 {
            tx.send(WriteCommand::Feed {
                msg: Message::Keepalive,
            })
            .await
            .unwrap();
        }

        let (sink, mut events) = recording_sink(false);
        let writer = SessionWriter::new(sink, rx, None, CancellationToken::new());
        let task = tokio::spawn(writer.run());

        assert!(matches!(events.recv().await, Some(SinkEvent::Msg(_))));
        assert!(matches!(events.recv().await, Some(SinkEvent::Msg(_))));
        assert!(matches!(events.recv().await, Some(SinkEvent::Flush)));

        WriterHandle::new(tx).close().await;
        assert!(matches!(events.recv().await, Some(SinkEvent::Close)));
        task.await.unwrap();
    }

    #[tokio::test]
    async fn run_reports_transport_failure_and_closes() {
        let (sink, mut events) = recording_sink(true);
        let (handle, writer) = create_writer(sink, None, CancellationToken::new());
        let task = tokio::spawn(writer.run());

        assert!(matches!(
            handle.send(Message::Keepalive).await,
            Err(SendError::Transport(_))
        ));
        task.await.unwrap();
        assert!(!handle.feed(Message::Keepalive).await);
        assert!(matches!(events.recv().await, Some(SinkEvent::Close)));
    }

    #[tokio::test]
    async fn run_stops_on_cancellation() {
        let token = CancellationToken::new();
        let (sink, mut events) = recording_sink(false);
        let (_handle, writer) = create_writer(sink, None, token.clone());
        let task = tokio::spawn(writer.run());

        token.cancel();
        task.await.unwrap();
        assert!(matches!(events.recv().await, Some(SinkEvent::Close)));
    }
}
