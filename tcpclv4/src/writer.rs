use core::{error::Error, fmt::Debug, future::pending, time::Duration};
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
use tracing::{debug, trace};

use crate::codec::Message;

/// Two variants rather than `Result<bool, E>`, so a closed writer cannot be
/// mistaken for success.
#[derive(Debug, thiserror::Error)]
pub enum SendError<E> {
    /// The writer has closed, so the message was not sent.
    #[error("the writer has closed")]
    Closed,
    /// The transport write failed.
    #[error("transport write failed")]
    Transport(E),
}

pub enum WriteCommand<E> {
    Send {
        msg: Message,
        result: oneshot::Sender<Result<(), E>>,
    },
    /// The writer flushes once its queue runs dry.
    ///
    /// A write failure closes the writer, which later commands see as a closed
    /// channel.
    Feed {
        msg: Message,
    },
    Close,
}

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

pub struct FeedPermit<'a, E>(mpsc::Permit<'a, WriteCommand<E>>);

impl<E> FeedPermit<'_, E> {
    /// Never blocks.
    pub fn feed(self, msg: Message) {
        self.0.send(WriteCommand::Feed { msg });
    }
}

impl<E> WriterHandle<E> {
    pub fn new(tx: mpsc::Sender<WriteCommand<E>>) -> Self {
        Self { tx }
    }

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
            Err(_) => Err(SendError::Closed),
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(SendError::Transport(e)),
        }
    }

    /// Returns `false` if the writer has closed.
    ///
    /// A write error surfaces as a closed writer on a later command.
    pub async fn feed(&self, msg: Message) -> bool {
        self.tx.send(WriteCommand::Feed { msg }).await.is_ok()
    }

    /// Returns `None` if the writer has closed.
    ///
    /// Reservation is cancel-safe and the permit queues without blocking, so a
    /// caller can reserve inside a select that processes inbound messages.
    pub async fn reserve(&self) -> Option<FeedPermit<'_, E>> {
        self.tx.reserve().await.ok().map(FeedPermit)
    }

    pub async fn close(&self) {
        _ = self.tx.send(WriteCommand::Close).await;
    }
}

/// Runs in its own task so keepalives are sent while the session is busy and
/// backpressure lands on the command channel, not on transport writes.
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
    W::Error: Error + 'static,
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

    /// Flushes once the queue runs dry, so consecutive `Feed`s stream without
    /// a flush between.
    pub async fn run(mut self) {
        let mut last_sent = Instant::now();
        let mut needs_flush = false;

        loop {
            // The drain checks cancellation itself: under sustained feeds it
            // never reaches the select below.
            if needs_flush {
                if self.cancel_token.is_cancelled() {
                    trace!("writer cancelled");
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
                        let res = tokio::select! {
                            biased;
                            _ = cancel_token.cancelled() => {
                                trace!("writer cancelled");
                                break;
                            }
                            r = self.writer.flush() => r,
                        };
                        if let Err(e) = res {
                            debug!(
                                error = &e as &dyn Error,
                                "session flush failed, writer closing"
                            );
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
                    let cancel_token = self.cancel_token.clone();
                    let res = tokio::select! {
                        biased;
                        _ = cancel_token.cancelled() => {
                            trace!("writer cancelled");
                            break;
                        }
                        r = self.writer.send(Message::Keepalive) => r,
                    };
                    if let Err(e) = res {
                        debug!(
                            error = &e as &dyn Error,
                            "KEEPALIVE send failed, writer closing"
                        );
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
                    trace!("writer cancelled");
                    break;
                }

                cmd = self.from_session.recv() => {
                    let Some(cmd) = cmd else {
                        trace!("writer command channel closed");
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
                    let res = tokio::select! {
                        biased;
                        _ = cancel_token.cancelled() => {
                            trace!("writer cancelled");
                            break;
                        }
                        r = self.writer.send(Message::Keepalive) => r,
                    };
                    if let Err(e) = res {
                        debug!(error = &e as &dyn Error, "KEEPALIVE send failed, writer closing");
                        break;
                    }
                    last_sent = Instant::now();
                }
            }
        }

        // A failed close drops fed-but-unflushed messages; retransmission
        // covers them, and the log line helps whoever debugs the peer's retry.
        if let Err(e) = self.writer.close().await {
            debug!(
                error = &e as &dyn Error,
                "transport close failed, unflushed messages dropped"
            );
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
                        trace!("writer cancelled");
                        // Dropping the result reports Closed to the caller.
                        drop(result);
                        return ControlFlow::Break(());
                    }
                    r = self.writer.send(msg) => r,
                };
                // After a failed write the sink is almost certainly dead, so
                // close rather than feed a broken sink.
                let flow = match &r {
                    Err(e) => {
                        debug!(tcpcl.message = ?msg_type, error = e as &dyn Error, "message send failed, writer closing");
                        ControlFlow::Break(())
                    }
                    Ok(()) => {
                        *last_sent = Instant::now();
                        // SinkExt::send flushes.
                        *needs_flush = false;
                        ControlFlow::Continue(())
                    }
                };
                _ = result.send(r);
                flow
            }
            WriteCommand::Feed { msg } => {
                let msg_type = msg.message_type();
                let r = tokio::select! {
                    biased;
                    _ = cancel_token.cancelled() => {
                        trace!("writer cancelled");
                        return ControlFlow::Break(());
                    }
                    r = self.writer.feed(msg) => r,
                };
                if let Err(e) = r {
                    debug!(tcpcl.message = ?msg_type, error = &e as &dyn Error, "message send failed, writer closing");
                    return ControlFlow::Break(());
                }
                *last_sent = Instant::now();
                *needs_flush = true;
                ControlFlow::Continue(())
            }
            WriteCommand::Close => {
                trace!("writer close command received");
                ControlFlow::Break(())
            }
        }
    }
}

/// Split from running so the caller spawns the writer in its own task pool.
pub fn create_writer<W>(
    writer: W,
    keepalive_interval: Option<Duration>,
    cancel_token: CancellationToken,
) -> (WriterHandle<W::Error>, SessionWriter<W>)
where
    W: Sink<Message> + Unpin,
    W::Error: Error + 'static,
{
    // 16 bounds the buffer at 16 × segment MTU per session (256 KiB at the
    // default MRU).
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
        spawn,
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

    #[derive(Debug)]
    enum SinkEvent {
        Msg(Message),
        Flush,
        Close,
    }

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
    // every task is blocked, so the schedule is exact.
    #[tokio::test(start_paused = true)]
    async fn run_emits_keepalives_when_idle_and_resets_on_send() {
        let interval = Duration::from_secs(5);
        let start = Instant::now();
        let (sink, mut events) = recording_sink(false);
        let (handle, writer) = create_writer(sink, Some(interval), CancellationToken::new());
        let task = spawn(writer.run());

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

        drop(handle);
        assert!(matches!(events.recv().await, Some(SinkEvent::Flush)));
        assert!(matches!(events.recv().await, Some(SinkEvent::Close)));
        task.await.unwrap();
    }

    #[tokio::test]
    async fn run_flushes_once_when_feed_queue_runs_dry() {
        let (tx, rx) = channel(16);
        // Both feeds are queued before the writer starts so the drain sees them
        // back to back.
        for _ in 0..2 {
            tx.send(WriteCommand::Feed {
                msg: Message::Keepalive,
            })
            .await
            .unwrap();
        }

        let (sink, mut events) = recording_sink(false);
        let writer = SessionWriter::new(sink, rx, None, CancellationToken::new());
        let task = spawn(writer.run());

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
        let task = spawn(writer.run());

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
        let task = spawn(writer.run());

        token.cancel();
        task.await.unwrap();
        assert!(matches!(events.recv().await, Some(SinkEvent::Close)));
    }
}
