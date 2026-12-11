use core::{fmt::Debug, time::Duration};

use futures::{Sink, SinkExt, StreamExt};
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
    session,
};

/// RFC 9174 sets no limit on the messages a peer may send out of turn, and
/// each draws a `MSG_REJECT`, so a phase is bounded in replies as in time.
pub const MAX_UNEXPECTED_MESSAGES: usize = 8;

#[cfg_attr(feature = "instrument", instrument(skip(transport, cancel_token)))]
pub async fn terminate<T>(
    mut transport: T,
    reason_code: SessionTermReasonCode,
    reply_timeout: Duration,
    cancel_token: &CancellationToken,
) where
    T: StreamExt<Item = Result<Message, codec::Error>> + SinkExt<Message> + Unpin,
    <T as Sink<Message>>::Error: Debug,
{
    let msg = SessionTermMessage {
        reason_code,
        ..Default::default()
    };
    let mut expected_reply = msg.clone();
    expected_reply.message_flags.reply = true;

    // One deadline for the exchange: a per-message timeout lets a peer
    // sending unexpected messages renew the wait at every turn of the loop.
    let deadline = Instant::now() + reply_timeout;

    if transport
        .send(Message::SessionTerm(msg))
        .await
        .inspect_err(|e| {
            debug!("Failed to send session terminate message: {e:?}");
        })
        .is_ok()
    {
        for _ in 0..MAX_UNEXPECTED_MESSAGES {
            match next_with_deadline(&mut transport, deadline, cancel_token).await {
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

#[cfg_attr(feature = "instrument", instrument(skip(transport, cancel_token)))]
pub async fn next_with_deadline<T>(
    transport: &mut T,
    deadline: Instant,
    cancel_token: &CancellationToken,
) -> Result<Message, session::Error>
where
    T: StreamExt<Item = Result<Message, codec::Error>> + Unpin,
{
    tokio::select! {
        r = timeout_at(deadline, transport.next()) => match r {
            Ok(Some(Ok(m))) => {
                Ok(m)
            }
            Ok(Some(Err(e))) => {
                Err(e.into())
            }
            Ok(None) => Err(session::Error::PeerHangup),
            Err(_) => Err(session::Error::PeerTimeout)
        },
        _ = cancel_token.cancelled() => Err(session::Error::ShuttingDown)
    }
}

#[cfg(test)]
mod tests {
    use tokio::{io::duplex, spawn, time::sleep};

    use super::*;
    use crate::codec::MessageCodec;

    // RFC 9174 Section 6.1: a peer that sends other messages instead of the
    // SESS_TERM reply does not renew the wait for it.
    #[tokio::test(start_paused = true)]
    async fn unexpected_messages_do_not_renew_the_reply_wait() {
        let (local, peer) = duplex(1024);
        let started = Instant::now();
        let terminating = spawn(async move {
            terminate(
                MessageCodec::new_framed(local, 16384),
                SessionTermReasonCode::Unknown,
                Duration::from_secs(5),
                &CancellationToken::new(),
            )
            .await;
            started.elapsed()
        });

        // Two KEEPALIVEs inside the five seconds: a wait restarted by each
        // would end at nine seconds.
        let mut peer = MessageCodec::new_framed(peer, 16384);
        for _ in 0..2 {
            sleep(Duration::from_secs(2)).await;
            peer.send(Message::Keepalive).await.unwrap();
        }
        assert_eq!(terminating.await.unwrap(), Duration::from_secs(5));
    }
}
