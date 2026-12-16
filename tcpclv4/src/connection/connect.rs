use core::{
    fmt::{self, Debug, Formatter},
    time::Duration,
};
use std::{net::SocketAddr, sync::Arc};

use futures::{SinkExt, Stream, StreamExt};
use hardy_async::TaskPool;
use hardy_bpa::cla::ClaAddress;
use hardy_bpv7::eid::NodeId;
use rustls::pki_types::ServerName;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::TcpStream,
    sync::{
        mpsc::{self, Receiver},
        oneshot,
    },
    time::{Instant, timeout, timeout_at},
};
use trace_err::*;
#[cfg(feature = "instrument")]
use tracing::instrument;
use tracing::{debug, error};

use crate::{
    codec::{
        self, Message, MessageCodec, MessageRejectMessage, MessageRejectionReasonCode,
        SessionInitMessage, SessionTermReasonCode,
    },
    connection::{
        Connection, ConnectionTx, Origin,
        context::{
            ConnectionContext, authenticate_node_id, negotiate_segment_mtu, session_init_acceptable,
        },
    },
    session::{Error, Ingest, Session},
    tls::{
        Tls,
        node_id::Authentication,
        peer::{PeerPath, PeerRole},
    },
    transport::{next_with_deadline, terminate},
    writer::create_writer,
};

pub struct Connector {
    pub tasks: Arc<TaskPool>,
    pub context: ConnectionContext,
}

impl Debug for Connector {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("Connector")
            .field("context", &self.context)
            .finish_non_exhaustive()
    }
}

impl Connector {
    #[cfg_attr(feature = "instrument", instrument)]
    pub async fn connect(self, remote_addr: &SocketAddr) -> Result<(), Error> {
        // A silently dropped SYN otherwise hangs for the OS connect timeout,
        // minutes at Linux defaults, and the dial-before-queueing preference
        // turns that stall into a stalled forward.
        let mut stream = timeout(
            self.context.contact_timeout_duration(),
            TcpStream::connect(remote_addr),
        )
        .await
        .map_err(|_| {
            debug!("Timed out TCP connecting to {remote_addr}");
            Error::PeerTimeout
        })?
        .inspect_err(|e| debug!("Failed to TCP connect to {remote_addr}: {e}"))?;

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
        // peer cannot renew the wait at every step.
        let deadline = Instant::now() + self.context.contact_timeout_duration();

        stream
            .write_all(&self.context.dialing_contact_header())
            .await
            .inspect_err(
                |e| debug!(%local_addr, %remote_addr, "Failed to send contact header: {e}"),
            )?;

        let mut buffer = [0u8; 6];
        timeout_at(deadline, stream.read_exact(&mut buffer))
            .await
            .map_err(|_| Error::PeerTimeout)
            .inspect_err(|_| debug!(%local_addr, %remote_addr, "Connection timed out"))?
            .inspect_err(|e| debug!(%local_addr, %remote_addr, "Read failed: {e}"))?;

        if buffer[0..4] != *b"dtn!" {
            debug!(%local_addr, %remote_addr, "Contact header isn't: 'dtn!'");
            return Err(Error::InvalidProtocol);
        }

        debug!(%local_addr, %remote_addr, "Contact header received");

        if buffer[4] != 4 {
            debug!(%local_addr, %remote_addr, "Unsupported protocol version {}", buffer[4]);

            if buffer[4] == 3 {
                debug!(%local_addr, %remote_addr, "Sending TCPCLv3 SHUTDOWN message");

                stream.write_all(&[0x45, 0x01]).await.inspect_err(
                    |e| debug!(%local_addr, %remote_addr, "Failed to send TCPv3 SHUTDOWN message: {e}"),
                )?;
                stream.shutdown().await?;
            } else {
                terminate(
                    MessageCodec::new_framed(stream, self.context.segment_mru.get()),
                    SessionTermReasonCode::VersionMismatch,
                    self.context.contact_timeout_duration(),
                    &self.context.task_cancel_token,
                )
                .await;
            }
            return Err(Error::InvalidProtocol);
        }

        if buffer[5] & 0xFE != 0 {
            debug!(%local_addr, %remote_addr, "Reserved flags {:#x} set in contact header", buffer[5]);
        }

        if buffer[5] & 1 != 0 {
            if let Some(tls_config) = self.context.tls.clone() {
                debug!(%local_addr, %remote_addr, "Initiating TLS handshake");
                return self
                    .tls_handshake(stream, remote_addr, local_addr, tls_config, deadline)
                    .await
                    .inspect_err(|e| {
                        debug!(%local_addr, %remote_addr, "TLS session negotiation failed: {e}")
                    });
            }
            debug!(%local_addr, %remote_addr, "TLS requested by peer but no TLS configuration provided");
        } else if self
            .context
            .tls
            .as_ref()
            .is_some_and(|tls| tls.is_required())
        {
            debug!(%local_addr, %remote_addr, "Peer does not support TLS, but TLS is required by configuration");
            terminate(
                MessageCodec::new_framed(stream, self.context.segment_mru.get()),
                SessionTermReasonCode::ContactFailure,
                self.context.contact_timeout_duration(),
                &self.context.task_cancel_token,
            )
            .await;

            return Err(Error::InvalidProtocol);
        }

        debug!(%local_addr, %remote_addr, "New TCP (NO-TLS) connection connected");
        let segment_mru = self.context.segment_mru.get();
        self.new_active(
            local_addr,
            remote_addr,
            None,
            None,
            deadline,
            MessageCodec::new_framed(stream, segment_mru),
        )
        .await
    }

    #[cfg_attr(feature = "instrument", instrument(skip(stream)))]
    async fn tls_handshake(
        self: Connector,
        stream: TcpStream,
        remote_addr: &SocketAddr,
        local_addr: SocketAddr,
        tls_config: Arc<Tls>,
        deadline: Instant,
    ) -> Result<(), Error> {
        let server_name = if let Some(configured_name) = tls_config.server_name() {
            ServerName::try_from(configured_name.to_string()).map_err(|e| {
                error!("Invalid configured server name for TLS: {e}");
                Error::InvalidProtocol
            })?
        } else if remote_addr.ip().is_loopback() {
            ServerName::try_from("localhost").map_err(|e| {
                error!("Invalid server name for TLS: {e}");
                Error::InvalidProtocol
            })?
        } else {
            // A certificate naming a domain rejects an IP.
            ServerName::from(remote_addr.ip())
        };

        let crl_reloads = tls_config.crl_reloads();
        let connector = tls_config.connector();
        // Under the contact deadline: a peer that stalls mid-handshake would
        // otherwise hold the dial open indefinitely.
        let tls_stream = timeout_at(deadline, connector.connect(server_name.clone(), stream))
            .await
            .map_err(|_| {
                debug!(%local_addr, %remote_addr, "TLS handshake timed out");
                Error::PeerTimeout
            })?
            .map_err(|e| {
                debug!(%local_addr, %remote_addr, "TLS session key negotiation failed: {e}");
                Error::InvalidProtocol
            })?;

        debug!(%local_addr, %remote_addr, "TLS session key negotiation completed");

        let peer_path = PeerPath::new(
            tls_config,
            tls_stream.get_ref().1.peer_certificates(),
            PeerRole::Server(server_name),
            crl_reloads,
        );
        let segment_mru = self.context.segment_mru.get();
        self.new_active(
            local_addr,
            remote_addr,
            None,
            peer_path,
            deadline,
            MessageCodec::new_framed(tls_stream, segment_mru),
        )
        .await
    }

    #[cfg_attr(feature = "instrument", instrument(skip(transport)))]
    async fn new_active<T>(
        self,
        local_addr: SocketAddr,
        remote_addr: &SocketAddr,
        segment_mtu: Option<usize>,
        peer_path: Option<PeerPath>,
        deadline: Instant,
        mut transport: T,
    ) -> Result<(), Error>
    where
        T: StreamExt<Item = Result<Message, codec::Error>>
            + SinkExt<Message, Error = codec::Error>
            + Unpin
            + Send
            + 'static,
    {
        debug!(%local_addr, %remote_addr, "Sending SESS_INIT");

        transport
            .send(Message::SessionInit(SessionInitMessage {
                keepalive_interval: self.context.keepalive_interval.get(),
                segment_mru: self.context.segment_mru.get(),
                transfer_mru: self.context.transfer_mru.get(),
                node_id: self.context.first_node_id(),
                ..Default::default()
            }))
            .await
            .inspect_err(
                |e| debug!(%local_addr, %remote_addr, "Failed to send SESS_INIT message: {e:?}"),
            )?;

        debug!(%local_addr, %remote_addr, "Reading SESS_INIT");

        let peer_init = loop {
            let msg = next_with_deadline(&mut transport, deadline, &self.context.task_cancel_token)
                .await
                .inspect_err(
                    |e| debug!(%local_addr, %remote_addr, "Failed to receive SESS_INIT message: {e:?}"),
                )?;
            match msg {
                Message::SessionInit(init) => break init,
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
            };
        };

        debug!(%local_addr, %remote_addr, "Received SESS_INIT {peer_init:?}");

        // RFC 9174 Section 4.7: the keepalive is the minimum of the two
        // SESS_INIT values.
        let keepalive_interval = self
            .context
            .keepalive_interval
            .negotiate(peer_init.keepalive_interval)
            .get();

        let authentication = match authenticate_node_id(
            self.context.tls.as_deref(),
            peer_path.as_ref().map(PeerPath::end_entity),
            &peer_init,
            *remote_addr,
        ) {
            Ok(authentication) if session_init_acceptable(&peer_init) => Ok(authentication),
            Ok(_) => Err(Error::InvalidProtocol),
            Err(_) => Err(Error::NodeIdRefused),
        };
        let authentication = match authentication {
            Ok(authentication) => authentication,
            Err(e) => {
                terminate(
                    transport,
                    SessionTermReasonCode::ContactFailure,
                    Duration::from_secs(u64::from(keepalive_interval) * 2),
                    &self.context.task_cancel_token,
                )
                .await;
                return Err(e);
            }
        };

        let (tx, rx) = mpsc::channel(1);
        let peer_node = peer_init.node_id.clone();
        let peer_addr = Some(ClaAddress::Tcp(*remote_addr));
        let cancel_token = self.context.session_cancel_token.clone();
        let keepalive_duration = ConnectionContext::keepalive_as_duration(keepalive_interval);

        // Split so the writer task can send keepalives while `dispatch()`
        // blocks the loop.
        let (transport_writer, transport_reader) = transport.split();

        let (writer_handle, writer_task) =
            create_writer(transport_writer, keepalive_duration, cancel_token.clone());

        let (session, ingest_rx) = Session::new(
            transport_reader,
            writer_handle,
            self.context.sink.clone(),
            peer_node,
            peer_addr,
            keepalive_duration,
            negotiate_segment_mtu(segment_mtu, peer_init.segment_mru),
            // Clamped to the allocator's bound in u64, so the accumulation
            // guard stays satisfiable.
            usize::try_from(self.context.transfer_mru.get().min(isize::MAX as u64))
                .expect("clamped into the addressable range"),
            rx,
            peer_path,
            cancel_token,
        );

        hardy_async::spawn!(self.tasks, "active_session_writer", async move {
            writer_task.run().await;
        });

        self.spawn_session(
            session,
            ingest_rx,
            Connection {
                tx: ConnectionTx::new(tx, peer_init.transfer_mru),
                local_addr,
            },
            *remote_addr,
            peer_init.node_id,
            authentication,
        )
        .await
    }

    /// Returns once the session is registered, so the dialling forward finds
    /// it in the pool rather than dialling again.
    ///
    /// Registration belongs to the task, not to this future: a caller may drop
    /// `connect` at any await, and a session registered by a dropped future
    /// would stay in its pool with no task to remove it.
    #[cfg_attr(feature = "instrument", instrument(skip_all))]
    async fn spawn_session<R>(
        self,
        session: Session<R>,
        ingest_rx: Receiver<Ingest>,
        connection: Connection,
        remote_addr: SocketAddr,
        node_id: Option<NodeId>,
        authentication: Option<Authentication>,
    ) -> Result<(), Error>
    where
        R: Stream<Item = Result<Message, codec::Error>> + Unpin + Send + 'static,
    {
        let registry = self.context.registry.clone();
        let sink = self.context.sink.clone();
        let local_addr = connection.local_addr;
        let (registered_tx, registered_rx) = oneshot::channel();

        hardy_async::spawn!(self.tasks, "active_session_task", async move {
            registry
                .register_session(
                    sink,
                    connection,
                    remote_addr,
                    Origin::Dialled,
                    node_id,
                    authentication,
                )
                .await;

            metrics::counter!("tcpclv4.session.established").increment(1);

            // Nobody is waiting if the dial was dropped.
            _ = registered_tx.send(());

            session.run(ingest_rx).await;

            debug!(%local_addr, %remote_addr, "Session closed");

            registry.unregister_session(&local_addr, &remote_addr).await
        });

        // The task signals before it runs the session, so the signal is lost
        // only with the runtime.
        registered_rx.await.map_err(|_| Error::ShuttingDown)
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;
    use time::OffsetDateTime;
    use tokio::{net::TcpListener, spawn, time::sleep};
    use x509_cert::der::Tag;

    use super::*;
    use crate::{
        codec::SessionTermMessage,
        connection::context::tests::{contact_failure, session_term_reply, test_context},
        tls::{NodeIdAuth, tests::Pki},
    };

    // UT-TCP-02, RFC 9174 Section 4.3.
    #[tokio::test]
    async fn active_v3_peer_gets_tcpclv3_shutdown() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut header = [0u8; 6];
            stream.read_exact(&mut header).await.unwrap();
            assert_eq!(header, *b"dtn!\x04\x00");

            stream.write_all(b"dtn!\x03\x00").await.unwrap();

            let mut reply = Vec::new();
            stream.read_to_end(&mut reply).await.unwrap();
            assert_eq!(reply, [0x45, 0x01]);
        });

        let connector = Connector {
            tasks: Arc::new(TaskPool::new()),
            context: test_context(None),
        };
        assert!(matches!(
            connector.connect(&addr).await,
            Err(Error::InvalidProtocol)
        ));
        server.await.unwrap();
    }

    // UT-TCP-02, RFC 9174 Section 4.1: the dialling side carries one
    // deadline through the contact procedure too.
    #[tokio::test(start_paused = true)]
    async fn the_dialled_contact_deadline_spans_every_step() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut header = [0u8; 6];
            stream.read_exact(&mut header).await.unwrap();
            // Three of the five seconds go on the contact header. The paused
            // clock advances only once the dial is waiting on its own
            // deadline, so this orders nothing.
            sleep(Duration::from_secs(3)).await;
            stream.write_all(b"dtn!\x04\x00").await.unwrap();

            // No SESS_INIT follows, so the dial ends on the two seconds left
            // of the deadline rather than on a fresh five.
            let waiting_since = Instant::now();
            stream.read_to_end(&mut Vec::new()).await.unwrap();
            waiting_since.elapsed()
        });

        let connector = Connector {
            tasks: Arc::new(TaskPool::new()),
            context: test_context(None),
        };
        assert!(matches!(
            connector.connect(&addr).await,
            Err(Error::PeerTimeout)
        ));
        assert_eq!(server.await.unwrap(), Duration::from_secs(2));
    }

    // RFC 9174 Section 4.7.
    #[tokio::test]
    async fn active_terminates_a_peer_announcing_a_zero_mru() {
        for (segment_mru, transfer_mru) in [(0, 0x4000), (0x4000, 0)] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();

            let server = spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut header = [0u8; 6];
                stream.read_exact(&mut header).await.unwrap();
                stream.write_all(b"dtn!\x04\x00").await.unwrap();
                let mut peer = MessageCodec::new_framed(stream, 16384);
                let Some(Ok(Message::SessionInit(_))) = peer.next().await else {
                    panic!("expected the entity's SESS_INIT");
                };
                peer.send(Message::SessionInit(SessionInitMessage {
                    segment_mru,
                    transfer_mru,
                    ..Default::default()
                }))
                .await
                .unwrap();
                // A generous regression bound: without the refusal the
                // session stays up and sends nothing more.
                timeout(Duration::from_secs(10), peer.next())
                    .await
                    .expect("no SESS_TERM within the bound")
                    .unwrap()
                    .unwrap()
            });

            let connector = Connector {
                tasks: Arc::new(TaskPool::new()),
                context: test_context(None),
            };
            let r = connector.connect(&addr).await;
            assert_eq!(
                server.await.unwrap(),
                Message::SessionTerm(SessionTermMessage {
                    reason_code: SessionTermReasonCode::ContactFailure,
                    ..Default::default()
                }),
                "segment_mru {segment_mru}, transfer_mru {transfer_mru}"
            );
            assert!(matches!(r, Err(Error::InvalidProtocol)), "{r:?}");
        }
    }

    // A dialer at `policy` reaches a TLS listener whose certificate holds
    // `claims` and whose SESS_INIT names `node_id`. Once the dial returns,
    // the authentication the session's pool recorded is read, and the
    // listener sends SESS_TERM. Returns the dial's result, that
    // authentication, and the message that answers the SESS_TERM: the
    // session's reply if it was established, the dialer's own SESS_TERM if
    // it was refused.
    async fn dialled_session_answer(
        policy: NodeIdAuth,
        claims: &[(Tag, &str)],
        node_id: &str,
    ) -> (Result<(), Error>, Option<Authentication>, Message) {
        let pki = Pki::new("p");
        let (cert, key) = pki.identity_claiming("listener", "localhost", claims);
        let acceptor = Tls::builder()
            .ca_certs(pki.ca_certs("p"))
            .identity(cert, key)
            .build()
            .unwrap()
            .acceptor()
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let node_id = node_id.parse().unwrap();
        let (proceed_tx, proceed_rx) = oneshot::channel();

        let server = spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut header = [0u8; 6];
            stream.read_exact(&mut header).await.unwrap();
            assert_eq!(header, *b"dtn!\x04\x01");
            stream.write_all(b"dtn!\x04\x01").await.unwrap();
            let stream = acceptor.accept(stream).await.unwrap();
            let mut peer = MessageCodec::new_framed(stream, 16384);
            let Some(Ok(Message::SessionInit(_))) = peer.next().await else {
                panic!("expected the entity's SESS_INIT");
            };
            peer.send(Message::SessionInit(SessionInitMessage {
                segment_mru: 16384,
                transfer_mru: 16384,
                node_id: Some(node_id),
                ..Default::default()
            }))
            .await
            .unwrap();
            proceed_rx.await.unwrap();
            // A refusing dialer has closed the connection, so the send may
            // fail; its SESS_TERM is read all the same.
            _ = peer
                .send(Message::SessionTerm(SessionTermMessage::default()))
                .await;
            // The timeout only bounds a regression; correct code answers at
            // once.
            timeout(Duration::from_secs(10), peer.next())
                .await
                .expect("no answer to SESS_TERM within the bound")
                .unwrap()
                .unwrap()
        });

        let tls = Tls::builder()
            .ca_certs(pki.ca_certs("p"))
            .node_id_auth(policy)
            .build()
            .unwrap();
        // Held to the end: the dialled session's task runs on the pool.
        let tasks = Arc::new(TaskPool::new());
        let context = test_context(Some(Arc::new(tls)));
        let registry = context.registry.clone();
        let connector = Connector {
            tasks: tasks.clone(),
            context,
        };
        let r = connector.connect(&addr).await;
        let authentication = registry
            .pools
            .lock()
            .unwrap()
            .get(&addr)
            .and_then(|pool| pool.inner.lock().unwrap().authentication);
        proceed_tx.send(()).unwrap();
        let answer = server.await.unwrap();
        drop(tasks);
        (r, authentication, answer)
    }

    // RFC 9174 Section 4.4.4.1: a CRL loaded while a dialled session is up,
    // revoking the listener's certificate, ends the session with SESS_TERM.
    #[tokio::test]
    async fn a_dialled_session_ends_when_its_peer_is_revoked() {
        let pki = Pki::new("p");
        let (cert, key) = pki.identity("listener", "localhost");
        let crls = tempdir().unwrap();
        let next_update = OffsetDateTime::now_utc() + time::Duration::days(1);
        pki.crl(&crls.path().join("ca.crl"), &[], next_update);
        let acceptor = Tls::builder()
            .ca_certs(pki.ca_certs("p"))
            .identity(cert.clone(), key)
            .build()
            .unwrap()
            .acceptor()
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (up_tx, up_rx) = oneshot::channel();

        let server = spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut header = [0u8; 6];
            stream.read_exact(&mut header).await.unwrap();
            stream.write_all(b"dtn!\x04\x01").await.unwrap();
            let stream = acceptor.accept(stream).await.unwrap();
            let mut peer = MessageCodec::new_framed(stream, 16384);
            let Some(Ok(Message::SessionInit(_))) = peer.next().await else {
                panic!("expected the entity's SESS_INIT");
            };
            peer.send(Message::SessionInit(SessionInitMessage {
                segment_mru: 16384,
                transfer_mru: 16384,
                ..Default::default()
            }))
            .await
            .unwrap();
            up_tx.send(()).unwrap();
            // A generous regression bound: the session ends as soon as the
            // reload is loaded.
            timeout(Duration::from_secs(10), peer.next())
                .await
                .expect("no SESS_TERM within the bound")
                .unwrap()
                .unwrap()
        });

        let tls = Arc::new(
            Tls::builder()
                .ca_certs(pki.ca_certs("p"))
                .crls(crls.path().to_path_buf())
                .build()
                .unwrap(),
        );
        // Held to the end: the dialled session's task runs on the pool.
        let tasks = Arc::new(TaskPool::new());
        let connector = Connector {
            tasks: tasks.clone(),
            context: test_context(Some(tls.clone())),
        };
        connector.connect(&addr).await.unwrap();
        up_rx.await.unwrap();
        pki.crl(&crls.path().join("ca.crl"), &[&cert], next_update);
        tls.reload_crls().unwrap();

        assert_eq!(
            server.await.unwrap(),
            Message::SessionTerm(SessionTermMessage {
                reason_code: SessionTermReasonCode::Unknown,
                ..Default::default()
            })
        );
        drop(tasks);
    }

    // RFC 9174 Section 4.4.4.3, on the dialling side.
    #[tokio::test]
    async fn active_node_id_authentication_follows_policy() {
        // The recorded authentication of an established session, `None` for
        // a refused one.
        let (success, absent) = (Some(Authentication::Success), Some(Authentication::Absent));
        for (policy, claims, established) in [
            (
                NodeIdAuth::Required,
                &[(Tag::Ia5String, "ipn:2.0")][..],
                Some(success),
            ),
            (NodeIdAuth::Required, &[(Tag::Ia5String, "ipn:3.0")], None),
            (NodeIdAuth::Required, &[], None),
            (NodeIdAuth::Required, &[(Tag::Utf8String, "ipn:2.0")], None),
            (NodeIdAuth::Optional, &[], Some(absent)),
            (NodeIdAuth::Optional, &[(Tag::Ia5String, "ipn:3.0")], None),
            (NodeIdAuth::Off, &[(Tag::Ia5String, "ipn:3.0")], Some(None)),
        ] {
            let (r, authentication, answer) =
                dialled_session_answer(policy, claims, "ipn:2.0").await;
            match established {
                Some(expected) => {
                    assert!(r.is_ok(), "{policy:?}, {claims:?}: {r:?}");
                    assert_eq!(authentication, expected, "{policy:?}, {claims:?}");
                    assert_eq!(answer, session_term_reply(), "{policy:?}, {claims:?}");
                }
                None => {
                    assert!(
                        matches!(r, Err(Error::NodeIdRefused)),
                        "{policy:?}, {claims:?}: {r:?}"
                    );
                    assert_eq!(answer, contact_failure(), "{policy:?}, {claims:?}");
                }
            }
        }
    }
}
