use core::{
    fmt::{self, Debug, Formatter},
    time::Duration,
};
use std::{net::SocketAddr, num::NonZeroU64, sync::Arc};

use futures::SinkExt;
use hardy_bpa::cla::Sink;
use hardy_bpv7::eid::NodeId;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::debug;

use crate::{
    ContactTimeout, KeepaliveInterval,
    codec::{
        Error, Message, MessageRejectMessage, MessageRejectionReasonCode, SessionInitMessage,
        SessionTermReasonCode,
    },
    error::ConnectError,
    registry::SessionRegistry,
    tls::Tls,
    transport::{MAX_UNEXPECTED_MESSAGES, Transport, recv_deadline, terminate},
};

/// Holds no [`TaskPool`](hardy_async::TaskPool), which would make an `Arc`
/// cycle.
#[derive(Clone)]
pub struct ConnectionContext {
    pub contact_timeout: ContactTimeout,
    pub keepalive_interval: KeepaliveInterval,
    pub segment_mru: NonZeroU64,
    pub transfer_mru: NonZeroU64,
    pub node_ids: Arc<[NodeId]>,
    pub sink: Arc<dyn Sink>,
    pub registry: Arc<SessionRegistry>,
    pub tls: Option<Arc<Tls>>,
    pub session_cancel_token: CancellationToken,
    pub task_cancel_token: CancellationToken,
}

impl Debug for ConnectionContext {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectionContext")
            .field("contact_timeout", &self.contact_timeout)
            .field("keepalive_interval", &self.keepalive_interval)
            .field("segment_mru", &self.segment_mru)
            .field("transfer_mru", &self.transfer_mru)
            .field("node_ids", &self.node_ids)
            .field("tls", &self.tls)
            .finish_non_exhaustive()
    }
}

impl ConnectionContext {
    pub fn contact_timeout_duration(&self) -> Duration {
        self.contact_timeout.into()
    }

    // RFC 9174 Section 4.2: the accepting side can serve TLS only with an
    // identity, so CAN_TLS is honest per role.
    fn contact_header(can_tls: bool) -> [u8; 6] {
        [b'd', b't', b'n', b'!', 4, u8::from(can_tls)]
    }

    /// The 6-byte contact header sent when dialing (RFC 9174 Section 4.2).
    pub fn dialing_contact_header(&self) -> [u8; 6] {
        Self::contact_header(self.tls.is_some())
    }

    /// The 6-byte contact header sent when accepting (RFC 9174 Section 4.2).
    pub fn accepting_contact_header(&self) -> [u8; 6] {
        Self::contact_header(self.tls.as_ref().is_some_and(|tls| tls.has_identity()))
    }

    // RFC 9174 Section 4.6: the node ID offered is one of this entity's own,
    // preferring the scheme the peer used where it named one.
    pub(crate) fn matching_node_id(&self, peer_node_id: Option<&NodeId>) -> Option<NodeId> {
        self.node_ids
            .iter()
            .find(|node_id| {
                matches!(
                    (peer_node_id, node_id),
                    (None, _)
                        | (Some(NodeId::Ipn(_)), NodeId::Ipn(_))
                        | (Some(NodeId::Dtn(_)), NodeId::Dtn(_))
                )
            })
            .or_else(|| self.node_ids.first())
            .cloned()
    }

    pub(crate) async fn send_session_init<T>(
        &self,
        transport: &mut T,
        peer_node_id: Option<&NodeId>,
        local_addr: SocketAddr,
        remote_addr: SocketAddr,
    ) -> Result<(), ConnectError>
    where
        T: SinkExt<Message, Error = Error> + Unpin,
    {
        transport
            .send(Message::SessionInit(SessionInitMessage {
                keepalive_interval: self.keepalive_interval.get(),
                segment_mru: self.segment_mru.get(),
                transfer_mru: self.transfer_mru.get(),
                node_id: self.matching_node_id(peer_node_id),
                ..Default::default()
            }))
            .await
            .inspect_err(
                |e| debug!(%local_addr, %remote_addr, "Failed to send SESS_INIT message: {e:?}"),
            )
            .map_err(Into::into)
    }

    pub(crate) async fn recv_session_init<T>(
        &self,
        transport: &mut T,
        local_addr: SocketAddr,
        remote_addr: SocketAddr,
    ) -> Result<SessionInitMessage, ConnectError>
    where
        T: Transport,
    {
        // One deadline for the phase, not one per message: a peer that sends
        // an unexpected message every few seconds would otherwise hold the
        // contact open indefinitely.
        let deadline = Instant::now() + self.contact_timeout_duration();
        for _ in 0..MAX_UNEXPECTED_MESSAGES {
            match recv_deadline(transport, deadline, &self.task_cancel_token)
                .await
                .inspect_err(
                    |e| debug!(%local_addr, %remote_addr, "Failed to receive SESS_INIT message: {e:?}"),
                )? {
                Message::SessionInit(init) => return Ok(init),
                msg => {
                    debug!(%local_addr, %remote_addr, "Unexpected message while waiting for SESS_INIT: {msg:?}");
                    transport
                        .send(Message::Reject(MessageRejectMessage {
                            reason_code: MessageRejectionReasonCode::Unexpected,
                            rejected_message: msg.message_type() as u8,
                        }))
                        .await
                        .inspect_err(
                            |e| debug!(%local_addr, %remote_addr, "Failed to send message: {e:?}"),
                        )?;
                }
            }
        }

        debug!(%local_addr, %remote_addr, "Peer sent {MAX_UNEXPECTED_MESSAGES} messages without a SESS_INIT");
        Err(ConnectError::InvalidProtocol)
    }

    pub(crate) async fn terminate_contact<T>(
        &self,
        transport: T,
        reason_code: SessionTermReasonCode,
    ) where
        T: Transport,
    {
        terminate(
            transport,
            reason_code,
            self.contact_timeout_duration(),
            &self.task_cancel_token,
        )
        .await
    }
}

#[cfg(test)]
pub mod tests {
    use core::num::NonZeroUsize;
    use std::fs;

    use rcgen::{CertificateParams, KeyPair};

    use super::*;
    use crate::session::tests::MockSink;

    // Shared with the connection and establishment tests (T17).
    pub fn test_context(tls: Option<Arc<Tls>>) -> ConnectionContext {
        ConnectionContext {
            contact_timeout: ContactTimeout::new(5).unwrap(),
            keepalive_interval: KeepaliveInterval::DISABLED,
            segment_mru: NonZeroU64::new(16384).unwrap(),
            transfer_mru: NonZeroU64::new(0x4000_0000).unwrap(),
            node_ids: Vec::new().into(),
            sink: Arc::new(MockSink::new(false, None)),
            registry: Arc::new(SessionRegistry::new(6, NonZeroUsize::new(16).unwrap())),
            tls,
            session_cancel_token: tokio_util::sync::CancellationToken::new(),
            task_cancel_token: hardy_async::CancellationToken::new(),
        }
    }

    // UT-TCP-02, RFC 9174 Section 4.2.
    #[test]
    fn contact_header_flags_are_role_honest() {
        let context = test_context(None);
        assert_eq!(context.dialing_contact_header(), *b"dtn!\x04\x00");
        assert_eq!(context.accepting_contact_header(), *b"dtn!\x04\x00");

        let tls = Arc::new(
            Tls::builder()
                .dangerous()
                .insecure_skip_verify()
                .build()
                .unwrap(),
        );
        let context = test_context(Some(tls));
        assert_eq!(context.dialing_contact_header(), *b"dtn!\x04\x01");
        assert_eq!(context.accepting_contact_header(), *b"dtn!\x04\x00");

        let dir = tempfile::tempdir().unwrap();
        let key = KeyPair::generate().unwrap();
        let cert = CertificateParams::new(vec!["localhost".to_string()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        let cert_path = dir.path().join("node.crt");
        let key_path = dir.path().join("node.key");
        fs::write(&cert_path, cert.pem()).unwrap();
        fs::write(&key_path, key.serialize_pem()).unwrap();
        let tls = Arc::new(
            Tls::builder()
                .dangerous()
                .insecure_skip_verify()
                .identity(cert_path, key_path)
                .build()
                .unwrap(),
        );
        let context = test_context(Some(tls));
        assert_eq!(context.dialing_contact_header(), *b"dtn!\x04\x01");
        assert_eq!(context.accepting_contact_header(), *b"dtn!\x04\x01");
    }
}
