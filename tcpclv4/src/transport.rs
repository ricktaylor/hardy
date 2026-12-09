use core::time::Duration;

use futures::{SinkExt, StreamExt};
use tokio::time::{Instant, timeout_at};
use tokio_util::sync::CancellationToken;
use tracing::debug;
#[cfg(feature = "instrument")]
use tracing::instrument;

use crate::{
    codec::{
        self, Message, MessageRejectMessage, MessageRejectionReasonCode, SessionTermMessage,
        SessionTermReasonCode,
    },
    error::ConnectError,
};

// RFC 9174 sets no limit on how many messages a peer may send out of turn,
// and each draws a reply, so a phase that rejects and reads again bounds the
// count as well as the time.
pub const MAX_UNEXPECTED_MESSAGES: usize = 8;

/// A bidirectional, framed stream of TCPCLv4 [`Message`]s.
///
/// Blanket-implemented, so one bound stands where the `Stream` and `Sink`
/// pair would otherwise be spelled out at every signature.
pub trait Transport:
    StreamExt<Item = Result<Message, codec::Error>> + SinkExt<Message, Error = codec::Error> + Unpin
{
}

impl<T> Transport for T where
    T: StreamExt<Item = Result<Message, codec::Error>>
        + SinkExt<Message, Error = codec::Error>
        + Unpin
{
}

/// Sends SESS_TERM, waits out the peer's reply, then closes `transport`.
#[cfg_attr(feature = "instrument", instrument(skip(transport, cancel_token)))]
pub async fn terminate<T: Transport>(
    mut transport: T,
    reason_code: SessionTermReasonCode,
    reply_timeout: Duration,
    cancel_token: &CancellationToken,
) {
    let msg = SessionTermMessage {
        reason_code,
        ..Default::default()
    };
    let mut expected_reply = msg.clone();
    expected_reply.message_flags.reply = true;

    if transport
        .send(Message::SessionTerm(msg))
        .await
        .inspect_err(|e| {
            debug!("Failed to send session terminate message: {e:?}");
        })
        .is_ok()
    {
        // The deadline covers the exchange, not each read: a peer that keeps
        // sending other messages would otherwise never let it expire.
        let deadline = Instant::now() + reply_timeout;
        for _ in 0..MAX_UNEXPECTED_MESSAGES {
            match recv_deadline(&mut transport, deadline, cancel_token).await {
                Err(e) => {
                    debug!("Failed to read next message: {e:?}");
                    break;
                }
                Ok(Message::SessionTerm(mut msg)) => {
                    if !msg.message_flags.reply {
                        // The peer sent its own SESS_TERM rather than a
                        // reply to this one, so this one acknowledges it.
                        msg.message_flags.reply = true;
                        transport
                            .send(Message::SessionTerm(msg))
                            .await
                            .unwrap_or_else(|e| {
                                debug!("Failed to send termination message to peer: {e:?}");
                            });
                    } else if msg != expected_reply {
                        debug!(
                            "Mismatched SESS_TERM message: {msg:?}, expected {expected_reply:?}",
                        );
                    }
                    break;
                }
                Ok(msg) => {
                    debug!("Unexpected message while waiting for SESS_TERM reply: {msg:?}");

                    if let Err(e) = transport
                        .send(Message::Reject(MessageRejectMessage {
                            reason_code: MessageRejectionReasonCode::Unexpected,
                            rejected_message: msg.message_type() as u8,
                        }))
                        .await
                    {
                        debug!("Failed to send rejection message to peer: {e:?}");
                        break;
                    }
                }
            }
        }
    }

    transport.close().await.unwrap_or_else(|e| {
        debug!("Failed to cleanly close transport: {e:?}");
    })
}

/// The next message from `transport`, or [`ConnectError::Timeout`] once
/// `deadline` has passed.
///
/// The deadline belongs to a whole handshake phase. Restarting a per-read
/// timeout each time around a loop bounds the gap between messages instead,
/// which a peer defeats by sending one message every few seconds.
#[cfg_attr(feature = "instrument", instrument(skip(transport, cancel_token)))]
pub async fn recv_deadline<T: Transport>(
    transport: &mut T,
    deadline: Instant,
    cancel_token: &CancellationToken,
) -> Result<Message, ConnectError> {
    tokio::select! {
        r = timeout_at(deadline, transport.next()) => match r {
            Ok(Some(Ok(m))) => {
                Ok(m)
            }
            Ok(Some(Err(e))) => {
                Err(e.into())
            }
            Ok(None) => Err(ConnectError::PeerHangup),
            Err(_) => Err(ConnectError::Timeout)
        },
        _ = cancel_token.cancelled() => Err(ConnectError::ShuttingDown)
    }
}
