use core::{error::Error, time::Duration};

use futures::{Sink, SinkExt, StreamExt};
use hardy_bpv7::ErrorReport;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
#[cfg(feature = "instrument")]
use tracing::instrument;
use tracing::{debug, trace};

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
    reply_timeout: Duration,
    cancel_token: &CancellationToken,
) where
    T: StreamExt<Item = Result<Message, codec::Error>> + SinkExt<Message> + Unpin,
    <T as Sink<Message>>::Error: Error + 'static,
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
            debug!(error = %ErrorReport(e), "SESS_TERM send failed");
        })
        .is_ok()
    {
        loop {
            match next_with_timeout(&mut transport, reply_timeout, cancel_token).await {
                Err(e) => {
                    debug!(error = %ErrorReport(&e), "SESS_TERM reply not received");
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
                                debug!(error = %ErrorReport(&e), "SESS_TERM reply send failed");
                            });
                    } else if msg != expected_reply {
                        debug!(
                            tcpcl.reason = ?msg.reason_code,
                            "SESS_TERM reply does not match the SESS_TERM sent"
                        );
                    }
                    break;
                }
                Ok(msg) => {
                    debug!(tcpcl.message = ?msg.message_type(), "message rejected, SESS_TERM reply expected");

                    if let Err(e) = transport
                        .send(Message::Reject(MessageRejectMessage {
                            reason_code: MessageRejectionReasonCode::Unexpected,
                            rejected_message: msg.message_type() as u8,
                        }))
                        .await
                    {
                        debug!(error = %ErrorReport(&e), "MSG_REJECT send failed");
                        break;
                    }
                }
            }
        }
    }

    transport.close().await.unwrap_or_else(|e| {
        trace!(error = %ErrorReport(&e), "transport close failed");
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
