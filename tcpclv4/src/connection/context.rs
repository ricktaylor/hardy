use core::{
    fmt::{self, Debug, Formatter},
    time::Duration,
};
use std::{net::SocketAddr, num::NonZeroU64, sync::Arc};

use futures::{SinkExt, StreamExt};
use hardy_bpa::cla::{ClaAddress, Sink};
use hardy_bpv7::eid::NodeId;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::TcpStream,
    spawn,
    sync::mpsc::channel,
    time::timeout,
};
use tokio_util::sync::CancellationToken;
use trace_err::*;
#[cfg(feature = "instrument")]
use tracing::{Instrument, Span, instrument};
use tracing::{debug, warn};

use crate::{
    ContactTimeout, KeepaliveInterval,
    codec::{
        Error, Message, MessageCodec, MessageRejectMessage, MessageRejectionReasonCode,
        SessionInitMessage, SessionTermReasonCode,
    },
    connection::{Connection, ConnectionRegistry, Origin},
    session::Session,
    tls::Tls,
    transport::{next_with_timeout, terminate},
    writer::create_writer,
};

/// Shared by the dialling and accepting sides. It holds no
/// [`TaskPool`](hardy_async::TaskPool), which would make an `Arc` cycle when
/// spawning tasks.
#[derive(Clone)]
pub struct ConnectionContext {
    pub contact_timeout: ContactTimeout,
    pub keepalive_interval: KeepaliveInterval,
    pub segment_mru: NonZeroU64,
    pub transfer_mru: NonZeroU64,
    pub node_ids: Arc<[NodeId]>,
    pub sink: Arc<dyn Sink>,
    pub registry: Arc<ConnectionRegistry>,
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
        Duration::from_secs(u64::from(self.contact_timeout.get()))
    }

    // The CAN_TLS flag must be honest per role (RFC 9174 Section 4.2:
    // TLS is used only when both peers set it): the dialing side can
    // always play the TLS client when material is configured, but the
    // accepting side can only serve TLS with an identity.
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

    pub fn first_node_id(&self) -> Option<NodeId> {
        self.node_ids.first().cloned()
    }

    /// `None` for an interval of 0, which disables keepalives.
    pub fn keepalive_as_duration(interval_secs: u16) -> Option<Duration> {
        if interval_secs != 0 {
            Some(Duration::from_secs(interval_secs as u64))
        } else {
            None
        }
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self)))]
    pub async fn new_contact(self, mut stream: TcpStream, remote_addr: SocketAddr) {
        // Small messages (XFER_ACK, KEEPALIVE, SESS_TERM) must not wait on
        // Nagle's algorithm.
        stream
            .set_nodelay(true)
            .inspect_err(|e| debug!("Failed to set TCP_NODELAY: {e}"))
            .ok();

        let local_addr = stream
            .local_addr()
            .trace_expect("Failed to get socket local address");

        let mut buffer = [0u8; 6];
        match timeout(
            self.contact_timeout_duration(),
            stream.read_exact(&mut buffer),
        )
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => {
                debug!(%local_addr, %remote_addr, "Read failed: {e}");
                return;
            }
            Err(_) => {
                debug!(%local_addr, %remote_addr, "Connection timed out");
                return;
            }
        }

        if buffer[0..4] != *b"dtn!" {
            debug!(%local_addr, %remote_addr, "Contact header isn't: 'dtn!'");
            return;
        }

        debug!(%local_addr, %remote_addr, "Contact header received");

        // Sent before the version check, so a peer on another version still
        // sees ours.
        if let Err(e) = stream.write_all(&self.accepting_contact_header()).await {
            debug!(%local_addr, %remote_addr, "Failed to send contact header: {e}");
            return;
        }

        if buffer[4] != 4 {
            debug!(%local_addr, %remote_addr, "Unsupported protocol version {}", buffer[4]);

            return terminate(
                MessageCodec::new_framed(stream, self.segment_mru.get()),
                SessionTermReasonCode::VersionMismatch,
                self.contact_timeout_duration(),
                &self.task_cancel_token,
            )
            .await;
        }

        if buffer[5] & 0xFE != 0 {
            debug!(%local_addr, %remote_addr, "Reserved flags {:#x} set in contact header", buffer[5]);
        }

        if buffer[5] & 1 != 0 {
            if let Some(tls_config) = self.tls.clone()
                && tls_config.has_identity()
            {
                debug!(%local_addr, %remote_addr, "TLS connection received");
                return self
                    .tls_accept(stream, remote_addr, local_addr, tls_config)
                    .await;
            }
            // The accepting header did not advertise TLS, so a peer flag
            // here does not commit the session to it (RFC 9174 Section
            // 4.2: TLS is used only when both peers set the flag).
            debug!(%local_addr, %remote_addr, "TLS requested by peer, but this listener cannot serve TLS (no identity configured)");
        } else if self.tls.as_ref().is_some_and(|tls| tls.is_required()) {
            warn!(%local_addr, %remote_addr, "Peer does not support TLS, but TLS is required by configuration");
            return terminate(
                MessageCodec::new_framed(stream, self.segment_mru.get()),
                SessionTermReasonCode::ContactFailure,
                self.contact_timeout_duration(),
                &self.task_cancel_token,
            )
            .await;
        }

        debug!(%local_addr, %remote_addr, "New TCP (NO-TLS) connection accepted");
        let segment_mru = self.segment_mru.get();
        self.new_passive(
            local_addr,
            remote_addr,
            None,
            MessageCodec::new_framed(stream, segment_mru),
        )
        .await
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self, transport)))]
    pub async fn new_passive<T>(
        self,
        local_addr: SocketAddr,
        remote_addr: SocketAddr,
        segment_mtu: Option<usize>,
        mut transport: T,
    ) where
        T: StreamExt<Item = Result<Message, Error>>
            + SinkExt<Message, Error = Error>
            + Unpin
            + Send
            + 'static,
    {
        let peer_init = loop {
            match next_with_timeout(
                &mut transport,
                self.contact_timeout_duration(),
                &self.task_cancel_token,
            )
            .await
            {
                Err(e) => {
                    debug!(%local_addr, %remote_addr, "Failed to receive SESS_INIT message: {e:?}");
                    return;
                }
                Ok(Message::SessionInit(init)) => break init,
                Ok(msg) => {
                    debug!(%local_addr, %remote_addr, "Unexpected message while waiting for SESS_INIT: {msg:?}");

                    if let Err(e) = transport
                        .send(Message::Reject(MessageRejectMessage {
                            reason_code: MessageRejectionReasonCode::Unexpected,
                            rejected_message: msg.message_type() as u8,
                        }))
                        .await
                    {
                        debug!(%local_addr, %remote_addr, "Failed to send message: {e:?}");
                        return;
                    }
                }
            };
        };

        let node_id = {
            self.node_ids
                .iter()
                .find(|node_id| {
                    matches!(
                        (&peer_init.node_id, node_id),
                        (None, _)
                            | (Some(NodeId::Ipn(_)), NodeId::Ipn(_))
                            | (Some(NodeId::Dtn(_)), NodeId::Dtn(_))
                    )
                })
                .or_else(|| self.node_ids.first())
        };

        if let Err(e) = transport
            .send(Message::SessionInit(SessionInitMessage {
                keepalive_interval: self.keepalive_interval.get(),
                segment_mru: self.segment_mru.get(),
                transfer_mru: self.transfer_mru.get(),
                node_id: node_id.cloned(),
                ..Default::default()
            }))
            .await
        {
            debug!(%local_addr, %remote_addr, "Failed to send SESS_INIT message: {e:?}");
            return;
        }

        // RFC 9174 Section 4.7: the negotiated keepalive is the minimum of
        // the two SESS_INIT values.
        let keepalive_interval = self
            .keepalive_interval
            .negotiate(peer_init.keepalive_interval)
            .get();

        for i in &peer_init.session_extensions {
            if i.flags.critical {
                // No extension is supported, so a critical one ends the
                // session.
                return terminate(
                    transport,
                    SessionTermReasonCode::ContactFailure,
                    Duration::from_secs(u64::from(keepalive_interval) * 2),
                    &self.task_cancel_token,
                )
                .await;
            }
        }

        let (tx, rx) = channel(1);
        let peer_node = peer_init.node_id.clone();
        let peer_addr = Some(ClaAddress::Tcp(remote_addr));
        let cancel_token = self.session_cancel_token.clone();
        let keepalive_duration = Self::keepalive_as_duration(keepalive_interval);

        // The transport is split so the writer task can send keepalives while
        // `dispatch()` blocks the session loop.
        let (transport_writer, transport_reader) = transport.split();

        let (writer_handle, writer_task) =
            create_writer(transport_writer, keepalive_duration, cancel_token.clone());

        // The writer runs outside the `TaskPool`: the session owns its
        // lifecycle through `WriteCommand::Close` and the cancellation token.
        let task = async move {
            writer_task.run().await;
        };
        #[cfg(feature = "instrument")]
        let task = {
            let span = tracing::trace_span!(parent: None, "passive_session_writer");
            span.follows_from(Span::current());
            Instrument::instrument(task, span)
        };
        spawn(task);

        let (session, ingest_rx) = Session::new(
            transport_reader,
            writer_handle,
            self.sink.clone(),
            peer_node,
            peer_addr,
            keepalive_duration,
            negotiate_segment_mtu(segment_mtu, peer_init.segment_mru),
            usize::try_from(self.transfer_mru.get()).unwrap_or(usize::MAX),
            rx,
            cancel_token,
        );

        self.registry
            .register_session(
                self.sink.clone(),
                Connection { tx, local_addr },
                remote_addr,
                Origin::Accepted,
                peer_init.node_id,
            )
            .await;

        metrics::counter!("tcpclv4.session.established").increment(1);

        session.run(ingest_rx).await;

        debug!(%local_addr, %remote_addr, "Session closed");

        self.registry
            .unregister_session(&local_addr, &remote_addr)
            .await
    }

    #[cfg_attr(feature = "instrument", instrument(skip(self, stream)))]
    async fn tls_accept(
        self,
        stream: TcpStream,
        remote_addr: SocketAddr,
        local_addr: SocketAddr,
        tls_config: Arc<Tls>,
    ) {
        // Guarded by the has_identity() check before tls_accept is called
        let acceptor = tls_config
            .acceptor()
            .trace_expect("TLS server config not available");

        match acceptor.accept(stream).await {
            Ok(tls_stream) => {
                // Client certificates are requested and verified inside the
                // handshake, per the configured client-auth policy, so a
                // verified peer holds a certificate from a trusted CA.
                // TODO(RFC 9174 Section 4.4.4.3): bind the certificate to
                // the peer's Node ID (match the SESS_INIT NODE-ID against
                // the certificate), so a verified peer is the node it
                // claims to be, not merely a member of the PKI.
                debug!(%local_addr, %remote_addr, "TLS session key negotiation completed");
                let segment_mru = self.segment_mru.get();
                self.new_passive(
                    local_addr,
                    remote_addr,
                    None,
                    MessageCodec::new_framed(tls_stream, segment_mru),
                )
                .await;
            }
            Err(e) => {
                debug!(%local_addr, %remote_addr, "TLS session key negotiation failed: {e}");
            }
        }
    }
}

// Negotiate the outbound segment MTU: the configured MTU capped by the
// peer's advertised segment MRU. The wire-derived u64 is clamped, not
// truncated: on a 32-bit target `as usize` can truncate a large MRU to 0,
// turning the sender's segmentation loop into an infinite empty-segment
// spin. The clamp is taken in the u64 domain and lands on the allocator's
// addressable bound (`isize::MAX`) rather than `usize::MAX`, so downstream
// size arithmetic against the MTU stays satisfiable.
pub fn negotiate_segment_mtu(local_mtu: Option<usize>, peer_segment_mru: u64) -> usize {
    let peer_segment_mru = usize::try_from(peer_segment_mru.min(isize::MAX as u64))
        .expect("clamped into the addressable range");
    local_mtu
        .map(|mtu| mtu.min(peer_segment_mru))
        .unwrap_or(peer_segment_mru)
}

#[cfg(test)]
pub mod tests {
    use core::num::NonZeroUsize;
    use std::fs;

    use rcgen::{CertificateParams, KeyPair};
    use tokio::net::TcpListener;

    use super::*;
    use crate::session::tests::MockSink;

    // A context with builder defaults, keepalives disabled and a recording
    // sink, shared with the connector tests (T17).
    pub fn test_context(tls: Option<Arc<Tls>>) -> ConnectionContext {
        ConnectionContext {
            contact_timeout: ContactTimeout::new(5).unwrap(),
            keepalive_interval: KeepaliveInterval::DISABLED,
            segment_mru: NonZeroU64::new(16384).unwrap(),
            transfer_mru: NonZeroU64::new(0x4000_0000).unwrap(),
            node_ids: Vec::new().into(),
            sink: MockSink::new(false, None),
            registry: Arc::new(ConnectionRegistry::new(6, NonZeroUsize::new(16).unwrap())),
            tls,
            session_cancel_token: tokio_util::sync::CancellationToken::new(),
            task_cancel_token: hardy_async::CancellationToken::new(),
        }
    }

    // UT-TCP-03: segment MTU negotiation, including the 32-bit clamp.
    #[test]
    fn negotiate_segment_mtu_cases() {
        assert_eq!(negotiate_segment_mtu(Some(8192), 16384), 8192);
        assert_eq!(negotiate_segment_mtu(None, 16384), 16384);
        assert_eq!(negotiate_segment_mtu(None, u64::MAX), isize::MAX as usize);
        assert_eq!(negotiate_segment_mtu(Some(8192), u64::MAX), 8192);
    }

    // UT-TCP-02, RFC 9174 Section 4.2: the dialling side offers TLS with any
    // material, the accepting side only with an identity to serve it.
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

    // A connected loopback pair, with the acceptor's view of the client's
    // address.
    async fn socket_pair() -> (TcpStream, TcpStream, SocketAddr) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (client, (server, peer_addr)) = tokio::join!(TcpStream::connect(addr), async {
            listener.accept().await.unwrap()
        });
        (client.unwrap(), server, peer_addr)
    }

    // UT-TCP-02, RFC 9174 Section 4.1: a failed contact header negotiation
    // drops the connection without a reply.
    #[tokio::test]
    async fn passive_rejects_bad_magic_without_a_reply() {
        let (mut client, server, peer_addr) = socket_pair().await;
        let contact = tokio::spawn(test_context(None).new_contact(server, peer_addr));

        client.write_all(b"xxx!\x04\x00").await.unwrap();
        let mut reply = Vec::new();
        let n = client.read_to_end(&mut reply).await.unwrap();
        assert_eq!(n, 0, "a bad magic must be dropped without a reply");
        contact.await.unwrap();
    }

    // UT-TCP-02, RFC 9174 Section 4.3: the local contact header is sent
    // before the version is judged, then SESS_TERM with Version Mismatch.
    #[tokio::test]
    async fn passive_version_mismatch_terminates() {
        let (mut client, server, peer_addr) = socket_pair().await;
        let contact = tokio::spawn(test_context(None).new_contact(server, peer_addr));

        client.write_all(b"dtn!\x05\x00").await.unwrap();

        let mut reply = [0u8; 6];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply, *b"dtn!\x04\x00");

        // SESS_TERM: header, flags (not a reply), reason VersionMismatch
        let mut term = [0u8; 3];
        client.read_exact(&mut term).await.unwrap();
        assert_eq!(term, [0x05, 0x00, 0x02]);

        client.write_all(&[0x05, 0x01, 0x02]).await.unwrap();
        contact.await.unwrap();
    }

    // UT-TCP-02, RFC 9174 Section 4.3: a plaintext peer under required TLS
    // is terminated with Contact Failure instead of downgraded.
    #[tokio::test]
    async fn passive_required_tls_terminates_plaintext_peer() {
        let (mut client, server, peer_addr) = socket_pair().await;
        let tls = Arc::new(
            Tls::builder()
                .dangerous()
                .insecure_skip_verify()
                .required(true)
                .build()
                .unwrap(),
        );
        let contact = tokio::spawn(test_context(Some(tls)).new_contact(server, peer_addr));

        client.write_all(b"dtn!\x04\x00").await.unwrap();

        let mut reply = [0u8; 6];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply, *b"dtn!\x04\x00");

        // SESS_TERM: header, flags (not a reply), reason ContactFailure
        let mut term = [0u8; 3];
        client.read_exact(&mut term).await.unwrap();
        assert_eq!(term, [0x05, 0x00, 0x04]);

        client.write_all(&[0x05, 0x01, 0x04]).await.unwrap();
        contact.await.unwrap();
    }
}
