use std::{fmt::Debug, time::Duration};

use futures::{Sink, SinkExt, StreamExt};
use tokio::time::timeout;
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

#[cfg_attr(feature = "instrument", instrument(skip(transport, cancel_token)))]
pub async fn terminate<T>(
    mut transport: T,
    reason_code: SessionTermReasonCode,
    read_timeout: Duration,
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

    if transport
        .send(Message::SessionTerm(msg))
        .await
        .inspect_err(|e| {
            debug!("Failed to send session terminate message: {e:?}");
        })
        .is_ok()
    {
        loop {
            match next_with_timeout(&mut transport, read_timeout, cancel_token).await {
                Err(e) => {
                    debug!("Failed to read next message: {e:?}");
                    break;
                }
                Ok(Message::SessionTerm(mut msg)) => {
                    if !msg.message_flags.reply {
                        // A SESS_TERM without REPLY crossed the one sent. It is
                        // acknowledged anyway, although RFC 9174 Section 6.1
                        // requires a reply only when none was sent.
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
pub async fn next_with_timeout<T>(
    transport: &mut T,
    read_timeout: Duration,
    cancel_token: &CancellationToken,
) -> Result<Message, session::Error>
where
    T: StreamExt<Item = Result<Message, codec::Error>> + Unpin,
{
    tokio::select! {
        r = timeout(read_timeout, transport.next()) => match r {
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
