use core::{future::pending, time::Duration};

use futures::{Sink, SinkExt as _};
use tokio::{
    sync::{mpsc, oneshot},
    time::{Instant, Interval, MissedTickBehavior, interval_at},
};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use crate::codec::{Error, Message};

/// Two variants rather than `Result<bool, E>`, so a closed writer cannot be
/// mistaken for success.
#[derive(Debug, thiserror::Error)]
pub enum SendError {
    /// The writer has closed, so the message was not sent.
    #[error("the writer has closed")]
    Closed,
    /// The transport write failed.
    #[error("transport write failed")]
    Transport(Error),
}

pub enum WriteCommand {
    Send {
        msg: Message,
        result: oneshot::Sender<Result<(), Error>>,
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

#[derive(Clone)]
pub struct WriterHandle {
    tx: mpsc::Sender<WriteCommand>,
}

pub struct FeedPermit<'a>(mpsc::Permit<'a, WriteCommand>);

impl FeedPermit<'_> {
    /// Never blocks.
    pub fn feed(self, msg: Message) {
        self.0.send(WriteCommand::Feed { msg });
    }
}

impl WriterHandle {
    pub fn new(tx: mpsc::Sender<WriteCommand>) -> Self {
        Self { tx }
    }

    /// A handle and the writer it feeds, split so the caller spawns the
    /// writer in its own task pool.
    pub fn with_writer<W>(
        writer: W,
        keepalive_interval: Option<Duration>,
        cancel_token: CancellationToken,
    ) -> (Self, SessionWriter<W>)
    where
        W: Sink<Message, Error = Error> + Unpin,
    {
        // 16 bounds the buffer at 16 × segment MTU per session (256 KiB at
        // the default MRU).
        let (tx, rx) = mpsc::channel(16);
        (
            Self::new(tx),
            SessionWriter::new(writer, rx, keepalive_interval, cancel_token),
        )
    }

    pub async fn send(&self, msg: Message) -> Result<(), SendError> {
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

    /// Queues `msg` without waiting for it to be written.
    ///
    /// A write error surfaces as [`SendError::Closed`] on a later command.
    pub async fn feed(&self, msg: Message) -> Result<(), SendError> {
        self.tx
            .send(WriteCommand::Feed { msg })
            .await
            .map_err(|_| SendError::Closed)
    }

    /// Returns `None` if the writer has closed.
    ///
    /// Reservation is cancel-safe and the permit queues without blocking, so a
    /// caller can reserve inside a select that processes inbound messages.
    pub async fn reserve(&self) -> Option<FeedPermit<'_>> {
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
    W: Sink<Message, Error = Error> + Unpin,
{
    writer: W,
    from_session: mpsc::Receiver<WriteCommand>,
    keepalive_interval: Option<Duration>,
    cancel_token: CancellationToken,
}

impl<W> SessionWriter<W>
where
    W: Sink<Message, Error = Error> + Unpin,
{
    fn new(
        writer: W,
        from_session: mpsc::Receiver<WriteCommand>,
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

    pub async fn run(mut self) {
        let cancel_token = self.cancel_token.clone();
        if cancel_token
            .run_until_cancelled(self.write_until_closed())
            .await
            .is_none()
        {
            debug!("Writer cancelled");
        }

        // A failed close drops fed-but-unflushed messages; retransmission
        // covers them, and the log line helps whoever debugs the peer's retry.
        if self.writer.close().await.is_err() {
            debug!("Failed to close writer transport; unflushed messages dropped");
        }
    }

    /// Flushes once the queue runs dry, so consecutive `Feed`s stream without
    /// a flush between.
    ///
    /// A write failure ends the loop: the sink is unusable after one, and
    /// later commands see a closed channel.
    async fn write_until_closed(&mut self) {
        // RFC 9174 Section 5.1.1: a keepalive goes out once the session has
        // been quiet for the interval, so any write pushes the next one back.
        let mut keepalive = self.keepalive_interval.map(|period| {
            let mut interval = interval_at(Instant::now() + period, period);
            interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
            interval
        });

        loop {
            let cmd = tokio::select! {
                biased;
                cmd = self.from_session.recv() => cmd,
                _ = tick(keepalive.as_mut()) => {
                    if self.writer.send(Message::Keepalive).await.is_err() {
                        debug!("Failed to send keepalive, closing writer");
                        return;
                    }
                    continue;
                }
            };

            let Some(cmd) = cmd else {
                debug!("Writer command channel closed");
                return;
            };
            match cmd {
                WriteCommand::Send { msg, result } => {
                    let msg_type = msg.message_type();
                    let r = self.writer.send(msg).await;
                    let failed = r.is_err();
                    _ = result.send(r);
                    if failed {
                        debug!("Failed to send {msg_type:?}, closing writer");
                        return;
                    }
                }
                WriteCommand::Feed { msg } => {
                    let msg_type = msg.message_type();
                    if self.writer.feed(msg).await.is_err() {
                        debug!("Failed to feed {msg_type:?}, closing writer");
                        return;
                    }
                    if self.from_session.is_empty() && self.writer.flush().await.is_err() {
                        debug!("Failed to flush, closing writer");
                        return;
                    }
                }
                WriteCommand::Close => {
                    debug!("Writer received close command");
                    return;
                }
            }
            if let Some(interval) = &mut keepalive {
                interval.reset();
            }
        }
    }
}

async fn tick(keepalive: Option<&mut Interval>) {
    match keepalive {
        Some(interval) => {
            interval.tick().await;
        }
        None => pending().await,
    }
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
        time::{Duration, Instant, sleep},
    };
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::codec::{Message, SessionTermMessage};

    #[tokio::test]
    async fn send_reports_closed_writer() {
        let (tx, rx) = channel::<WriteCommand>(1);
        drop(rx);
        let handle = WriterHandle::new(tx);
        assert!(matches!(
            handle.send(Message::Keepalive).await,
            Err(SendError::Closed)
        ));
    }

    #[derive(Debug, PartialEq)]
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

    // On the paused clock the runtime advances to the next timer once every
    // task is blocked, so the schedule is exact. The send lands strictly
    // between two keepalives, where resetting the timer is observable.
    #[tokio::test(start_paused = true)]
    async fn run_emits_keepalives_when_idle_and_resets_on_send() {
        let interval = Duration::from_secs(5);
        let start = Instant::now();
        let (sink, mut events) = recording_sink(false);
        let (handle, writer) =
            WriterHandle::with_writer(sink, Some(interval), CancellationToken::new());
        let task = spawn(writer.run());

        assert_eq!(
            events.recv().await,
            Some(SinkEvent::Msg(Message::Keepalive))
        );
        assert_eq!(events.recv().await, Some(SinkEvent::Flush));
        assert_eq!(start.elapsed(), interval);

        sleep(Duration::from_secs(2)).await;
        handle
            .send(Message::SessionTerm(SessionTermMessage::default()))
            .await
            .expect("send must succeed");
        let sent_at = Instant::now();
        assert_eq!(
            events.recv().await,
            Some(SinkEvent::Msg(Message::SessionTerm(
                SessionTermMessage::default()
            )))
        );
        assert_eq!(events.recv().await, Some(SinkEvent::Flush));

        assert_eq!(
            events.recv().await,
            Some(SinkEvent::Msg(Message::Keepalive))
        );
        assert_eq!(
            sent_at.elapsed(),
            interval,
            "the send must reset the idle clock"
        );

        drop(handle);
        assert_eq!(events.recv().await, Some(SinkEvent::Flush));
        assert_eq!(events.recv().await, Some(SinkEvent::Close));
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

        assert_eq!(
            events.recv().await,
            Some(SinkEvent::Msg(Message::Keepalive))
        );
        assert_eq!(
            events.recv().await,
            Some(SinkEvent::Msg(Message::Keepalive))
        );
        assert_eq!(events.recv().await, Some(SinkEvent::Flush));

        WriterHandle::new(tx).close().await;
        assert_eq!(events.recv().await, Some(SinkEvent::Close));
        task.await.unwrap();
    }

    #[tokio::test]
    async fn run_reports_transport_failure_and_closes() {
        let (sink, mut events) = recording_sink(true);
        let (handle, writer) = WriterHandle::with_writer(sink, None, CancellationToken::new());
        let task = spawn(writer.run());

        assert!(matches!(
            handle.send(Message::Keepalive).await,
            Err(SendError::Transport(_))
        ));
        task.await.unwrap();
        assert!(matches!(
            handle.feed(Message::Keepalive).await,
            Err(SendError::Closed)
        ));
        assert_eq!(events.recv().await, Some(SinkEvent::Close));
    }

    #[tokio::test]
    async fn run_stops_on_cancellation() {
        let token = CancellationToken::new();
        let (sink, mut events) = recording_sink(false);
        let (_handle, writer) = WriterHandle::with_writer(sink, None, token.clone());
        let task = spawn(writer.run());

        token.cancel();
        task.await.unwrap();
        assert_eq!(events.recv().await, Some(SinkEvent::Close));
    }
}
