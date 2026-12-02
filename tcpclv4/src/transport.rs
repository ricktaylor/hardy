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
    dur: Duration,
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

    // Send the SESS_TERM message
    if transport
        .send(Message::SessionTerm(msg))
        .await
        .inspect_err(|e| {
            debug!("Failed to send session terminate message: {e:?}");
        })
        .is_ok()
    {
        // Read the SESS_TERM reply message with timeout
        loop {
            match next_with_timeout(&mut transport, dur, cancel_token).await {
                Err(e) => {
                    debug!("Failed to read next message: {e:?}");
                    break;
                }
                Ok(Message::SessionTerm(mut msg)) => {
                    if !msg.message_flags.reply {
                        // Terminations pass in the night...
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

                    // Send a MSG_REJECT/Unexpected message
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
    dur: Duration,
    cancel_token: &CancellationToken,
) -> Result<Message, session::Error>
where
    T: StreamExt<Item = Result<Message, codec::Error>> + Unpin,
{
    // Read the next message with timeout
    tokio::select! {
        r = timeout(dur, transport.next()) => match r {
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
