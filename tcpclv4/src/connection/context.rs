use core::{
    fmt::{self, Debug, Formatter},
    time::Duration,
};
use std::{net::SocketAddr, num::NonZeroU64, sync::Arc};

use futures::{SinkExt, StreamExt};
use hardy_bpa::cla::{ClaAddress, Sink};
use hardy_bpv7::eid::NodeId;
use rustls::pki_types::CertificateDer;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::TcpStream,
    spawn,
    sync::mpsc::channel,
    time::{Instant, timeout_at},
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
    connection::{Connection, ConnectionRegistry, ConnectionTx, Origin},
    session::Session,
    tls::{
        NodeIdAuth, Tls,
        node_id::{Authentication, authenticate},
        peer::{PeerPath, PeerRole},
    },
    transport::{next_with_deadline, terminate},
    writer::create_writer,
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
        // Small messages must not wait on Nagle's algorithm.
        stream
            .set_nodelay(true)
            .inspect_err(|e| debug!("Failed to set TCP_NODELAY: {e}"))
            .ok();

        let local_addr = stream
            .local_addr()
            .trace_expect("Failed to get socket local address");

        // RFC 9174 Section 4.1 bounds the wait for the contact header from
        // the established connection. The same deadline covers the TLS
        // handshake and SESS_INIT, which the RFC leaves unbounded, so a
        // peer cannot renew the wait at every step and hold its connection
        // permit for a multiple of the configured timeout.
        let deadline = Instant::now() + self.contact_timeout_duration();

        let mut buffer = [0u8; 6];
        match timeout_at(deadline, stream.read_exact(&mut buffer)).await {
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
        // sees this side's header.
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
                    .tls_accept(stream, remote_addr, local_addr, tls_config, deadline)
                    .await;
            }
            // RFC 9174 Section 4.2: TLS needs both flags, and the accepting
            // header did not advertise it.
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
            None,
            deadline,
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
        peer_path: Option<PeerPath>,
        deadline: Instant,
        mut transport: T,
    ) where
        T: StreamExt<Item = Result<Message, Error>>
            + SinkExt<Message, Error = Error>
            + Unpin
            + Send
            + 'static,
    {
        let peer_init = loop {
            match next_with_deadline(&mut transport, deadline, &self.task_cancel_token).await {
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

        // RFC 9174 Section 4.7: the keepalive is the minimum of the two
        // SESS_INIT values.
        let keepalive_interval = self
            .keepalive_interval
            .negotiate(peer_init.keepalive_interval)
            .get();

        let authentication = match authenticate_node_id(
            self.tls.as_deref(),
            peer_path.as_ref().map(PeerPath::end_entity),
            &peer_init,
            remote_addr,
        ) {
            Ok(authentication) if session_init_acceptable(&peer_init) => authentication,
            _ => {
                return terminate(
                    transport,
                    SessionTermReasonCode::ContactFailure,
                    Duration::from_secs(u64::from(keepalive_interval) * 2),
                    &self.task_cancel_token,
                )
                .await;
            }
        };

        let (tx, rx) = channel(1);
        let peer_node = peer_init.node_id.clone();
        let peer_addr = Some(ClaAddress::Tcp(remote_addr));
        let cancel_token = self.session_cancel_token.clone();
        let keepalive_duration = Self::keepalive_as_duration(keepalive_interval);

        // Split so the writer task can send keepalives while `dispatch()`
        // blocks the loop.
        let (transport_writer, transport_reader) = transport.split();

        let (writer_handle, writer_task) =
            create_writer(transport_writer, keepalive_duration, cancel_token.clone());

        // Outside the `TaskPool`: the session owns the writer through
        // `WriteCommand::Close` and the token.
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
            peer_path,
            cancel_token,
        );

        self.registry
            .register_session(
                self.sink.clone(),
                Connection {
                    tx: ConnectionTx::new(tx, peer_init.transfer_mru),
                    local_addr,
                },
                remote_addr,
                Origin::Accepted,
                peer_init.node_id,
                authentication,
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
        deadline: Instant,
    ) {
        let crl_reloads = tls_config.crl_reloads();
        // `has_identity()` was checked before `tls_accept`.
        let acceptor = tls_config
            .acceptor()
            .trace_expect("TLS server config not available");

        // Under the contact deadline: a peer that stalls mid-handshake would
        // otherwise hold its connection permit indefinitely.
        let tls_stream = match timeout_at(deadline, acceptor.accept(stream)).await {
            Err(_) => {
                debug!(%local_addr, %remote_addr, "TLS handshake timed out");
                return;
            }
            Ok(Err(e)) => {
                debug!(%local_addr, %remote_addr, "TLS session key negotiation failed: {e}");
                return;
            }
            Ok(Ok(tls_stream)) => tls_stream,
        };

        debug!(%local_addr, %remote_addr, "TLS session key negotiation completed");
        let peer_path = PeerPath::new(
            tls_config,
            tls_stream.get_ref().1.peer_certificates(),
            PeerRole::Client,
            crl_reloads,
        );
        let segment_mru = self.segment_mru.get();
        self.new_passive(
            local_addr,
            remote_addr,
            None,
            peer_path,
            deadline,
            MessageCodec::new_framed(tls_stream, segment_mru),
        )
        .await;
    }
}

/// Returns `true` if a peer's SESS_INIT can open a session.
///
/// RFC 9174 Section 4.7 ends the session with Contact Failure for an
/// unacceptable Segment MRU or Transfer MRU, and Section 4.8 for a critical
/// extension item the entity does not support. No segment or transfer fits an
/// MRU of zero, and no extension item is supported.
pub fn session_init_acceptable(peer_init: &SessionInitMessage) -> bool {
    peer_init.segment_mru != 0
        && peer_init.transfer_mru != 0
        && !peer_init
            .session_extensions
            .iter()
            .any(|item| item.item_flags.critical)
}

/// Authenticates the node ID in a peer's SESS_INIT under the node ID
/// authentication policy of `tls` (RFC 9174 Section 4.4.4.3).
///
/// Returns the outcome if the policy admits the session, `None` under
/// [`NodeIdAuth::Off`], which checks nothing, and `Err` with the outcome if
/// the policy refuses it. `peer_cert` is the peer's end-entity certificate,
/// `None` for a session without TLS or a dialer that presented none.
pub fn authenticate_node_id(
    tls: Option<&Tls>,
    peer_cert: Option<&CertificateDer<'_>>,
    peer_init: &SessionInitMessage,
    remote_addr: SocketAddr,
) -> Result<Option<Authentication>, Authentication> {
    let policy = tls.map_or(NodeIdAuth::Off, Tls::node_id_auth);
    if policy == NodeIdAuth::Off {
        return Ok(None);
    }
    let outcome = authenticate(peer_cert, peer_init.node_id.as_ref());
    let result = if policy.admits(outcome) {
        Ok(Some(outcome))
    } else {
        Err(outcome)
    };
    let peer_addr = ClaAddress::Tcp(remote_addr);
    let peer_node = peer_init
        .node_id
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_default();
    match result {
        Ok(Some(Authentication::Success)) => {
            debug!(peer.addr = %peer_addr, peer.node = %peer_node, "peer node ID authenticated");
        }
        Ok(_) => {
            debug!(peer.addr = %peer_addr, peer.node = %peer_node, "peer node ID not authenticated: no NODE-ID to check");
        }
        // Not L7's `debug!`: the certificate verified against the operator's
        // own trust anchors, so the operator issued the credential that
        // claims another node, and can revoke it.
        Err(Authentication::Failure) => {
            warn!(peer.addr = %peer_addr, peer.node = %peer_node, "peer node ID refused: no NODE-ID in its certificate matches");
        }
        Err(_) => {
            debug!(peer.addr = %peer_addr, peer.node = %peer_node, "peer node ID refused: no NODE-ID to check");
        }
    }
    if let Err(outcome) = result {
        // A refusal is never `Success`.
        let outcome = if outcome == Authentication::Failure {
            "failure"
        } else {
            "absent"
        };
        metrics::counter!("tcpclv4.session.node_id_refused", "outcome" => outcome).increment(1);
    }
    result
}

/// The configured MTU capped by the peer's segment MRU, clamped in u64 to the
/// allocator's bound: `as usize` could truncate a large MRU to 0 and spin the
/// segmentation loop on empty segments.
pub fn negotiate_segment_mtu(local_mtu: Option<usize>, peer_segment_mru: u64) -> usize {
    let peer_segment_mru = usize::try_from(peer_segment_mru.min(isize::MAX as u64))
        .expect("clamped into the addressable range");
    local_mtu
        .map(|mtu| mtu.min(peer_segment_mru))
        .unwrap_or(peer_segment_mru)
}

#[cfg(test)]
pub mod tests {
    use core::{
        num::NonZeroUsize,
        sync::atomic::{AtomicU64, Ordering},
    };
    use std::{collections::HashMap, fs, path::PathBuf, sync::Mutex};

    use metrics::{
        Counter, Gauge, Histogram, Key, KeyName, Label, Metadata, Recorder, SharedString, Unit,
        with_local_recorder,
    };
    use rcgen::{CertificateParams, KeyPair};
    use rustls::pki_types::ServerName;
    use tempfile::tempdir;
    use time::OffsetDateTime;
    use tokio::{
        net::TcpListener,
        time::{sleep, timeout},
    };
    use x509_cert::der::Tag;

    use super::*;
    use crate::{
        codec::{SessionTermMessage, SessionTermMessageFlags},
        session::tests::MockSink,
        tls::{ClientAuth, node_id::tests::claiming, tests::Pki},
    };

    // Shared with the connector tests (T17).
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

    // UT-TCP-03
    #[test]
    fn negotiate_segment_mtu_cases() {
        assert_eq!(negotiate_segment_mtu(Some(8192), 16384), 8192);
        assert_eq!(negotiate_segment_mtu(None, 16384), 16384);
        assert_eq!(negotiate_segment_mtu(None, u64::MAX), isize::MAX as usize);
        assert_eq!(negotiate_segment_mtu(Some(8192), u64::MAX), 8192);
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

    async fn socket_pair() -> (TcpStream, TcpStream, SocketAddr) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (client, (server, peer_addr)) = tokio::join!(TcpStream::connect(addr), async {
            listener.accept().await.unwrap()
        });
        (client.unwrap(), server, peer_addr)
    }

    // UT-TCP-02, RFC 9174 Section 4.1.
    #[tokio::test]
    async fn passive_rejects_bad_magic_without_a_reply() {
        let (mut client, server, peer_addr) = socket_pair().await;
        let contact = spawn(test_context(None).new_contact(server, peer_addr));

        client.write_all(b"xxx!\x04\x00").await.unwrap();
        let mut reply = Vec::new();
        let n = client.read_to_end(&mut reply).await.unwrap();
        assert_eq!(n, 0, "a bad magic must be dropped without a reply");
        contact.await.unwrap();
    }

    // UT-TCP-02, RFC 9174 Section 4.3.
    #[tokio::test]
    async fn passive_version_mismatch_terminates() {
        let (mut client, server, peer_addr) = socket_pair().await;
        let contact = spawn(test_context(None).new_contact(server, peer_addr));

        client.write_all(b"dtn!\x05\x00").await.unwrap();

        let mut reply = [0u8; 6];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply, *b"dtn!\x04\x00");

        // Header, flags (not a reply), reason.
        let mut term = [0u8; 3];
        client.read_exact(&mut term).await.unwrap();
        assert_eq!(term, [0x05, 0x00, 0x02]);

        client.write_all(&[0x05, 0x01, 0x02]).await.unwrap();
        contact.await.unwrap();
    }

    // UT-TCP-02, RFC 9174 Section 4.1.
    #[tokio::test(start_paused = true)]
    async fn the_contact_deadline_spans_every_step() {
        let (mut client, server, peer_addr) = socket_pair().await;
        let contact = spawn(test_context(None).new_contact(server, peer_addr));

        // Three of the five seconds go on the contact header, so a timeout
        // per step and one deadline part company over what is left. The
        // paused clock advances only once the contact is waiting on its
        // own deadline, so this orders nothing.
        sleep(Duration::from_secs(3)).await;
        client.write_all(b"dtn!\x04\x00").await.unwrap();
        let mut reply = [0u8; 6];
        client.read_exact(&mut reply).await.unwrap();

        // No SESS_INIT follows, so the contact ends on the two seconds left
        // of the deadline rather than on a fresh five.
        let waiting_since = Instant::now();
        assert_eq!(client.read(&mut [0u8; 1]).await.unwrap(), 0);
        assert_eq!(waiting_since.elapsed(), Duration::from_secs(2));
        contact.await.unwrap();
    }

    // UT-TCP-02, RFC 9174 Section 4.3.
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
        let contact = spawn(test_context(Some(tls)).new_contact(server, peer_addr));

        client.write_all(b"dtn!\x04\x00").await.unwrap();

        let mut reply = [0u8; 6];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply, *b"dtn!\x04\x00");

        // Header, flags (not a reply), reason.
        let mut term = [0u8; 3];
        client.read_exact(&mut term).await.unwrap();
        assert_eq!(term, [0x05, 0x00, 0x04]);

        client.write_all(&[0x05, 0x01, 0x04]).await.unwrap();
        contact.await.unwrap();
    }

    // RFC 9174 Section 4.7.
    #[tokio::test]
    async fn passive_terminates_a_peer_announcing_a_zero_mru() {
        for (segment_mru, transfer_mru) in [(0, 0x4000), (0x4000, 0)] {
            let (mut client, server, peer_addr) = socket_pair().await;
            let contact = spawn(test_context(None).new_contact(server, peer_addr));

            client.write_all(b"dtn!\x04\x00").await.unwrap();
            let mut reply = [0u8; 6];
            client.read_exact(&mut reply).await.unwrap();
            let mut client = MessageCodec::new_framed(client, 16384);
            client
                .send(Message::SessionInit(SessionInitMessage {
                    segment_mru,
                    transfer_mru,
                    ..Default::default()
                }))
                .await
                .unwrap();

            let Some(Ok(Message::SessionInit(_))) = client.next().await else {
                panic!("expected the entity's SESS_INIT");
            };
            // A generous regression bound: without the refusal the session
            // stays up and sends nothing more.
            let term = timeout(Duration::from_secs(10), client.next())
                .await
                .expect("no SESS_TERM within the bound");
            assert_eq!(
                term.unwrap().unwrap(),
                Message::SessionTerm(SessionTermMessage {
                    reason_code: SessionTermReasonCode::ContactFailure,
                    ..Default::default()
                }),
                "segment_mru {segment_mru}, transfer_mru {transfer_mru}"
            );
            contact.await.unwrap();
        }
    }

    // The SESS_TERM an established session answers a peer's SESS_TERM
    // with.
    pub fn session_term_reply() -> Message {
        Message::SessionTerm(SessionTermMessage {
            message_flags: SessionTermMessageFlags {
                reply: true,
                ..Default::default()
            },
            ..Default::default()
        })
    }

    // The SESS_TERM an entity ends a session with in place of negotiating
    // it.
    pub fn contact_failure() -> Message {
        Message::SessionTerm(SessionTermMessage {
            reason_code: SessionTermReasonCode::ContactFailure,
            ..Default::default()
        })
    }

    // A listener at `policy`, with client-auth optional, accepts a TLS
    // dialer presenting `client` and naming `node_id` in its SESS_INIT.
    // Returns the listener's own SESS_TERM if it refused the session.
    // Otherwise, once the session's adjacency is added, the dialer reads the
    // authentication its pool recorded and sends SESS_TERM, and returns the
    // session's reply with that authentication.
    async fn accepted_session_answer(
        pki: &Pki,
        policy: NodeIdAuth,
        client: Option<(PathBuf, PathBuf)>,
        node_id: &str,
    ) -> (Message, Option<Authentication>) {
        let (cert, key) = pki.identity("listener", "localhost");
        let tls = Tls::builder()
            .ca_certs(pki.ca_certs("p"))
            .identity(cert, key)
            .client_auth(ClientAuth::Optional)
            .node_id_auth(policy)
            .build()
            .unwrap();
        let (mut stream, server, peer_addr) = socket_pair().await;
        let (sink, mut added) = MockSink::reporting_adds();
        let mut context = test_context(Some(Arc::new(tls)));
        context.sink = sink;
        let registry = context.registry.clone();
        let contact = spawn(context.new_contact(server, peer_addr));

        stream.write_all(b"dtn!\x04\x01").await.unwrap();
        let mut reply = [0u8; 6];
        stream.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply, *b"dtn!\x04\x01");

        let dialer = Tls::builder().ca_certs(pki.ca_certs("p"));
        let dialer = match client {
            Some((cert, key)) => dialer.identity(cert, key),
            None => dialer,
        };
        let stream = dialer
            .build()
            .unwrap()
            .connector()
            .connect(ServerName::try_from("localhost").unwrap(), stream)
            .await
            .unwrap();
        let mut peer = MessageCodec::new_framed(stream, 16384);
        peer.send(Message::SessionInit(SessionInitMessage {
            segment_mru: 16384,
            transfer_mru: 16384,
            node_id: Some(node_id.parse().unwrap()),
            ..Default::default()
        }))
        .await
        .unwrap();
        let Some(Ok(Message::SessionInit(_))) = peer.next().await else {
            panic!("expected the entity's SESS_INIT");
        };

        // The timeout only bounds a regression; correct code answers at once.
        let answer = timeout(Duration::from_secs(10), async {
            tokio::select! {
                Some(_) = added.recv() => {
                    let authentication = registry.pools.lock().unwrap()[&peer_addr]
                        .inner
                        .lock()
                        .unwrap()
                        .authentication;
                    peer.send(Message::SessionTerm(SessionTermMessage::default()))
                        .await
                        .unwrap();
                    (peer.next().await.unwrap().unwrap(), authentication)
                }
                msg = peer.next() => (msg.unwrap().unwrap(), None),
            }
        })
        .await
        .expect("no SESS_TERM within the bound");
        drop(peer);
        contact.await.unwrap();
        answer
    }

    // Counts the increments of each counter, by key.
    #[derive(Default)]
    struct CountingRecorder(Mutex<HashMap<Key, Arc<AtomicU64>>>);

    impl CountingRecorder {
        fn count(&self, name: &'static str, outcome: &'static str) -> u64 {
            let key = Key::from_parts(name, vec![Label::new("outcome", outcome)]);
            self.0
                .lock()
                .unwrap()
                .get(&key)
                .map_or(0, |count| count.load(Ordering::Relaxed))
        }
    }

    impl Recorder for CountingRecorder {
        fn describe_counter(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
        fn describe_gauge(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
        fn describe_histogram(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}

        fn register_counter(&self, key: &Key, _: &Metadata<'_>) -> Counter {
            Counter::from_arc(
                self.0
                    .lock()
                    .unwrap()
                    .entry(key.clone())
                    .or_default()
                    .clone(),
            )
        }

        fn register_gauge(&self, _: &Key, _: &Metadata<'_>) -> Gauge {
            Gauge::noop()
        }

        fn register_histogram(&self, _: &Key, _: &Metadata<'_>) -> Histogram {
            Histogram::noop()
        }
    }

    // L7: each node ID a policy refuses is counted under its outcome, and
    // one it admits is not counted.
    #[test]
    fn refused_node_ids_are_counted_by_outcome() {
        const REFUSED: &str = "tcpclv4.session.node_id_refused";
        let pki = Pki::new("p");
        let own = claiming(&[(Tag::Ia5String, "ipn:2.0")]);
        let other = claiming(&[(Tag::Ia5String, "ipn:3.0")]);
        let peer_init = SessionInitMessage {
            node_id: Some("ipn:2.0".parse().unwrap()),
            ..Default::default()
        };
        for (case, policy, cert, absent, failure) in [
            ("required, no certificate", NodeIdAuth::Required, None, 1, 0),
            (
                "required, another node",
                NodeIdAuth::Required,
                Some(&other),
                0,
                1,
            ),
            ("required, a match", NodeIdAuth::Required, Some(&own), 0, 0),
            ("optional, no certificate", NodeIdAuth::Optional, None, 0, 0),
            (
                "optional, another node",
                NodeIdAuth::Optional,
                Some(&other),
                0,
                1,
            ),
        ] {
            let tls = Tls::builder()
                .ca_certs(pki.ca_certs("p"))
                .node_id_auth(policy)
                .build()
                .unwrap();
            let recorder = CountingRecorder::default();
            with_local_recorder(&recorder, || {
                _ = authenticate_node_id(
                    Some(&tls),
                    cert,
                    &peer_init,
                    "127.0.0.1:4556".parse().unwrap(),
                );
            });
            assert_eq!(
                (
                    recorder.count(REFUSED, "absent"),
                    recorder.count(REFUSED, "failure")
                ),
                (absent, failure),
                "{case}"
            );
        }
    }

    // RFC 9174 Section 4.4.4.1: a CRL loaded while an accepted session is
    // up, revoking the dialer's certificate, ends the session with SESS_TERM.
    #[tokio::test]
    async fn an_accepted_session_ends_when_its_peer_is_revoked() {
        let pki = Pki::new("p");
        let (cert, key) = pki.identity("listener", "localhost");
        let (client_cert, client_key) = pki.identity("dialer", "dialer.dtn.example.com");
        let crls = tempdir().unwrap();
        let next_update = OffsetDateTime::now_utc() + time::Duration::days(1);
        pki.crl(&crls.path().join("ca.crl"), &[], next_update);
        let tls = Arc::new(
            Tls::builder()
                .ca_certs(pki.ca_certs("p"))
                .identity(cert, key)
                .client_auth(ClientAuth::Required)
                .crls(crls.path().to_path_buf())
                .build()
                .unwrap(),
        );
        let (mut stream, server, peer_addr) = socket_pair().await;
        let contact = spawn(test_context(Some(tls.clone())).new_contact(server, peer_addr));

        stream.write_all(b"dtn!\x04\x01").await.unwrap();
        let mut reply = [0u8; 6];
        stream.read_exact(&mut reply).await.unwrap();
        let stream = Tls::builder()
            .ca_certs(pki.ca_certs("p"))
            .identity(client_cert.clone(), client_key)
            .build()
            .unwrap()
            .connector()
            .connect(ServerName::try_from("localhost").unwrap(), stream)
            .await
            .unwrap();
        let mut peer = MessageCodec::new_framed(stream, 16384);
        peer.send(Message::SessionInit(SessionInitMessage {
            segment_mru: 16384,
            transfer_mru: 16384,
            ..Default::default()
        }))
        .await
        .unwrap();
        let Some(Ok(Message::SessionInit(_))) = peer.next().await else {
            panic!("expected the entity's SESS_INIT");
        };
        pki.crl(&crls.path().join("ca.crl"), &[&client_cert], next_update);
        tls.reload_crls().unwrap();

        // A generous regression bound: the session ends as soon as the
        // reload is loaded.
        let answer = timeout(Duration::from_secs(10), peer.next())
            .await
            .expect("no SESS_TERM within the bound")
            .unwrap()
            .unwrap();
        assert_eq!(
            answer,
            Message::SessionTerm(SessionTermMessage {
                reason_code: SessionTermReasonCode::Unknown,
                ..Default::default()
            })
        );
        drop(peer);
        contact.await.unwrap();
    }

    // RFC 9174 Section 4.4.4.3, on the accepting side.
    #[tokio::test]
    async fn passive_node_id_authentication_follows_policy() {
        // The recorded authentication of an established session, `None` for
        // a refused one.
        let (success, absent) = (Some(Authentication::Success), Some(Authentication::Absent));
        for (policy, claim, node_id, established) in [
            (
                NodeIdAuth::Required,
                Some("ipn:1.0"),
                "ipn:1.0",
                Some(success),
            ),
            (NodeIdAuth::Required, Some("ipn:1.0"), "ipn:2.0", None),
            (NodeIdAuth::Required, None, "ipn:1.0", None),
            (NodeIdAuth::Optional, None, "ipn:1.0", Some(absent)),
            (NodeIdAuth::Optional, Some("ipn:1.0"), "ipn:2.0", None),
            (NodeIdAuth::Off, Some("ipn:1.0"), "ipn:2.0", Some(None)),
        ] {
            let pki = Pki::new("p");
            let client = claim.map(|claim| {
                pki.identity_claiming(
                    "dialer",
                    "dialer.dtn.example.com",
                    &[(Tag::Ia5String, claim)],
                )
            });
            let expected = match established {
                Some(authentication) => (session_term_reply(), authentication),
                None => (contact_failure(), None),
            };
            assert_eq!(
                accepted_session_answer(&pki, policy, client, node_id).await,
                expected,
                "{policy:?}, certificate claiming {claim:?}, SESS_INIT naming {node_id}"
            );
        }
    }
}
