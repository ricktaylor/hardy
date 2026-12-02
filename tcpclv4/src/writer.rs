use std::{fmt::Debug, future::pending, ops::ControlFlow, time::Duration};

use futures::{Sink, SinkExt};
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

pub enum WriteCommand<E> {
    /// The message is flushed before the result is reported.
    Send {
        msg: Message,
        result: oneshot::Sender<Result<(), E>>,
    },
    /// Not flushed until the command queue runs dry. A failed write closes the
    /// writer, which later commands observe as a closed channel.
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

    pub async fn feed(&self, msg: Message) -> bool {
        self.tx.send(WriteCommand::Feed { msg }).await.is_ok()
    }

    pub async fn reserve(&self) -> Option<FeedPermit<'_, E>> {
        self.tx.reserve().await.ok().map(FeedPermit)
    }

    pub async fn close(&self) {
        _ = self.tx.send(WriteCommand::Close).await;
    }
}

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

    pub async fn run(mut self) {
        let mut last_sent = Instant::now();
        let mut needs_flush = false;

        loop {
            // The drain checks cancellation itself because under sustained
            // feeds the select below is never reached.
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

        // A failed close loses fed-but-unflushed messages. Retransmission
        // covers the loss, so it is only logged.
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
                let sent = tokio::select! {
                    biased;
                    _ = cancel_token.cancelled() => {
                        debug!("Writer cancelled");
                        // Dropping `result` reports `Closed` to the caller.
                        drop(result);
                        return ControlFlow::Break(());
                    }
                    r = self.writer.send(msg) => r,
                };
                // A failed write leaves the sink unusable. The writer closes as
                // it does after a failed feed.
                let failed = sent.is_err();
                if failed {
                    debug!("Failed to send {msg_type:?}, closing writer");
                } else {
                    *last_sent = Instant::now();
                    // `SinkExt::send` flushes.
                    *needs_flush = false;
                }
                _ = result.send(sent);
                if failed {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            }
            WriteCommand::Feed { msg } => {
                let msg_type = msg.message_type();
                let fed = tokio::select! {
                    biased;
                    _ = cancel_token.cancelled() => {
                        debug!("Writer cancelled");
                        return ControlFlow::Break(());
                    }
                    r = self.writer.feed(msg) => r,
                };
                if fed.is_err() {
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

pub fn create_writer<W>(
    writer: W,
    keepalive_interval: Option<Duration>,
    cancel_token: CancellationToken,
) -> (WriterHandle<W::Error>, SessionWriter<W>)
where
    W: Sink<Message> + Unpin,
    W::Error: Debug,
{
    // The bound is the backpressure point: at most 16 segments per session
    // are buffered, 256 KiB at the default segment MRU.
    let (tx, rx) = mpsc::channel(16);

    let handle = WriterHandle::new(tx);
    let writer_task = SessionWriter::new(writer, rx, keepalive_interval, cancel_token);

    (handle, writer_task)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn send_reports_closed_writer() {
        let (tx, rx) = mpsc::channel::<WriteCommand<crate::codec::Error>>(1);
        drop(rx);
        let handle = WriterHandle::new(tx);
        assert!(matches!(
            handle.send(Message::Keepalive).await,
            Err(SendError::Closed)
        ));
    }
}
