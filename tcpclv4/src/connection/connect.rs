use core::{
    fmt::{self, Debug, Formatter},
    time::Duration,
};
use std::{io, net::SocketAddr, sync::Arc};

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
use tracing::debug;
#[cfg(feature = "instrument")]
use tracing::instrument;

use crate::{
    codec::{
        self, Message, MessageCodec, MessageRejectMessage, MessageRejectionReasonCode,
        SessionInitMessage, SessionTermReasonCode,
    },
    connection::{
        Connection, ConnectionTx, Origin,
        context::{ConnectionContext, negotiate_segment_mtu, session_init_acceptable},
    },
    session::{Error, Ingest, Session},
    tls::Tls,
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

            return Err(Error::TlsRequired);
        }

        debug!(%local_addr, %remote_addr, "New TCP (NO-TLS) connection connected");
        let segment_mru = self.context.segment_mru.get();
        self.new_active(
            local_addr,
            remote_addr,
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
            ServerName::try_from(configured_name.to_string()).map_err(Error::InvalidServerName)?
        } else if remote_addr.ip().is_loopback() {
            ServerName::try_from("localhost").map_err(Error::InvalidServerName)?
        } else {
            // A certificate naming a domain rejects an IP.
            ServerName::from(remote_addr.ip())
        };

        let connector = tls_config.connector();
        // Under the contact deadline: a peer that stalls mid-handshake would
        // otherwise hold the dial open indefinitely.
        let tls_stream = timeout_at(deadline, connector.connect(server_name, stream))
            .await
            .map_err(|_| {
                debug!(%local_addr, %remote_addr, "TLS handshake timed out");
                Error::PeerTimeout
            })?
            .map_err(|e| {
                debug!(%local_addr, %remote_addr, error = %e, "TLS session key negotiation failed");
                handshake_error(e)
            })?;

        debug!(%local_addr, %remote_addr, "TLS session key negotiation completed");

        let segment_mru = self.context.segment_mru.get();
        self.new_active(
            local_addr,
            remote_addr,
            None,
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

        if !session_init_acceptable(&peer_init) {
            terminate(
                transport,
                SessionTermReasonCode::ContactFailure,
                Duration::from_secs(u64::from(keepalive_interval) * 2),
                &self.context.task_cancel_token,
            )
            .await;
            return Err(Error::ContactFailure);
        }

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
                .register_session(sink, connection, remote_addr, Origin::Dialled, node_id)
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

// tokio-rustls returns a TLS failure as an `io::Error` that wraps the
// `rustls::Error`; any other failure of the handshake is transport I/O.
fn handshake_error(e: io::Error) -> Error {
    match e.downcast::<rustls::Error>() {
        Ok(e) => Error::TlsHandshake(e),
        Err(e) => Error::Io(e),
    }
}

#[cfg(test)]
mod tests {
    use rustls::CertificateError;
    use tokio::{net::TcpListener, spawn, time::sleep};

    use super::*;
    use crate::{
        codec::SessionTermMessage, connection::context::tests::test_context, tls::tests::Pki,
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
            assert!(matches!(r, Err(Error::ContactFailure)), "{r:?}");
        }
    }

    // A dialer that trusts only `trusted`'s CA reaches a TLS listener whose
    // certificate another CA issued, and the dial fails with the verifier's
    // error rather than as a protocol error.
    #[tokio::test]
    async fn active_reports_an_untrusted_peer_certificate() {
        let trusted = Pki::new("trusted");
        let other = Pki::new("other");
        let (cert, key) = other.identity("listener", "localhost");
        let acceptor = Tls::builder()
            .ca_certs(other.ca_certs("other"))
            .identity(cert, key)
            .build()
            .unwrap()
            .acceptor()
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut header = [0u8; 6];
            stream.read_exact(&mut header).await.unwrap();
            stream.write_all(b"dtn!\x04\x01").await.unwrap();
            // The dialer aborts the handshake, so the accept fails.
            _ = acceptor.accept(stream).await;
        });

        let tls = Tls::builder()
            .ca_certs(trusted.ca_certs("trusted"))
            .build()
            .unwrap();
        let connector = Connector {
            tasks: Arc::new(TaskPool::new()),
            context: test_context(Some(Arc::new(tls))),
        };
        let r = connector.connect(&addr).await;
        // Both fixture CAs have the same empty subject, so the verifier takes
        // the trusted CA for the issuer and finds the signature does not
        // match.
        assert!(
            matches!(
                r,
                Err(Error::TlsHandshake(rustls::Error::InvalidCertificate(
                    CertificateError::BadSignature
                )))
            ),
            "{r:?}"
        );
        server.await.unwrap();
    }

    // RFC 9174 Section 4.3: a dialer that requires TLS ends the session with
    // Contact Failure when the peer does not set CAN_TLS, and says why.
    #[tokio::test]
    async fn active_reports_a_peer_without_tls_when_tls_is_required() {
        let pki = Pki::new("p");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut header = [0u8; 6];
            stream.read_exact(&mut header).await.unwrap();
            stream.write_all(b"dtn!\x04\x00").await.unwrap();
            let mut peer = MessageCodec::new_framed(stream, 16384);
            // A generous regression bound: the dialer sends SESS_TERM at
            // once.
            timeout(Duration::from_secs(10), peer.next())
                .await
                .expect("no SESS_TERM within the bound")
                .unwrap()
                .unwrap()
        });

        let tls = Tls::builder()
            .ca_certs(pki.ca_certs("p"))
            .required(true)
            .build()
            .unwrap();
        let connector = Connector {
            tasks: Arc::new(TaskPool::new()),
            context: test_context(Some(Arc::new(tls))),
        };
        let r = connector.connect(&addr).await;
        assert!(matches!(r, Err(Error::TlsRequired)), "{r:?}");
        assert_eq!(
            server.await.unwrap(),
            Message::SessionTerm(SessionTermMessage {
                reason_code: SessionTermReasonCode::ContactFailure,
                ..Default::default()
            })
        );
    }

    // A configured server name that is not a valid DNS name or IP address
    // fails the dial before the handshake starts.
    #[tokio::test]
    async fn active_reports_an_invalid_server_name() {
        let pki = Pki::new("p");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut header = [0u8; 6];
            stream.read_exact(&mut header).await.unwrap();
            stream.write_all(b"dtn!\x04\x01").await.unwrap();
            stream.read_to_end(&mut Vec::new()).await.unwrap();
        });

        let tls = Tls::builder()
            .ca_certs(pki.ca_certs("p"))
            .server_name("not a server name".to_string())
            .build()
            .unwrap();
        let connector = Connector {
            tasks: Arc::new(TaskPool::new()),
            context: test_context(Some(Arc::new(tls))),
        };
        let r = connector.connect(&addr).await;
        assert!(matches!(r, Err(Error::InvalidServerName(_))), "{r:?}");
        server.await.unwrap();
    }
}
