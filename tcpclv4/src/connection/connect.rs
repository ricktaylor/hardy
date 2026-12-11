use core::{
    fmt::{self, Debug, Formatter},
    time::Duration,
};
use std::error;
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
    time::timeout,
};
use trace_err::*;
#[cfg(feature = "instrument")]
use tracing::instrument;
use tracing::{
    Instrument as _, Span, debug, error,
    field::{Empty, display},
    info_span, trace,
};

use crate::{
    codec::{
        self, Message, MessageCodec, MessageRejectMessage, MessageRejectionReasonCode,
        SessionInitMessage, SessionTermReasonCode,
    },
    connection::{
        Connection, Origin,
        context::{ConnectionContext, negotiate_segment_mtu},
    },
    session::{Error, Ingest, Session},
    tls::Tls,
    transport::{next_with_timeout, terminate},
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
    pub async fn connect(self, remote_addr: &SocketAddr) -> Result<(), Error> {
        // A root span: the session outlives the transfer that may dial it.
        let span = info_span!(
            parent: None,
            "session",
            peer.addr = %ClaAddress::Tcp(*remote_addr),
            local.addr = Empty,
        );
        span.follows_from(Span::current());
        self.dial(remote_addr).instrument(span).await
    }

    // No `#[instrument]`: `Span::current()` must be the session span, which
    // declares `local.addr`.
    async fn dial(self, remote_addr: &SocketAddr) -> Result<(), Error> {
        // A silently dropped SYN otherwise hangs for the OS connect timeout,
        // minutes at Linux defaults, and the dial-before-queueing preference
        // turns that stall into a stalled forward.
        let mut stream = timeout(
            self.context.contact_timeout_duration(),
            TcpStream::connect(remote_addr),
        )
        .await
        .map_err(|_| {
            debug!("TCP connection not established within the contact timeout");
            Error::PeerTimeout
        })?
        .inspect_err(|e| debug!(error = e as &dyn error::Error, "TCP connection failed"))?;

        // Small messages must not wait on Nagle's algorithm.
        stream
            .set_nodelay(true)
            .inspect_err(|e| debug!(error = e as &dyn error::Error, "TCP_NODELAY not set"))
            .ok();

        let local_addr = stream
            .local_addr()
            .trace_expect("Failed to get socket local address");
        Span::current().record("local.addr", display(local_addr));

        stream
            .write_all(&self.context.dialing_contact_header())
            .await
            .inspect_err(|e| {
                debug!(error = e as &dyn error::Error, "contact header send failed")
            })?;

        let mut buffer = [0u8; 6];
        timeout(
            self.context.contact_timeout_duration(),
            stream.read_exact(&mut buffer),
        )
        .await
        .map_err(|_| Error::PeerTimeout)
        .inspect_err(|_| debug!("contact header not received within the contact timeout"))?
        .inspect_err(|e| debug!(error = e as &dyn error::Error, "contact header read failed"))?;

        if buffer[0..4] != *b"dtn!" {
            debug!("contact header refused, bad magic");
            metrics::counter!("tcpclv4.contact_headers.refused", "reason" => "bad_magic")
                .increment(1);
            return Err(Error::InvalidProtocol);
        }

        trace!("contact header received");

        if buffer[4] != 4 {
            debug!(
                tcpcl.version = buffer[4],
                "contact header refused, unsupported version"
            );
            metrics::counter!("tcpclv4.contact_headers.refused", "reason" => "unsupported_version")
                .increment(1);

            if buffer[4] == 3 {
                trace!("TCPCLv3 SHUTDOWN sending");

                stream.write_all(&[0x45, 0x01]).await.inspect_err(|e| {
                    debug!(
                        error = e as &dyn error::Error,
                        "TCPCLv3 SHUTDOWN send failed"
                    )
                })?;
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
            debug!(tcpcl.flags = %format_args!("{:#x}", buffer[5]), "contact header has reserved flags set");
        }

        if buffer[5] & 1 != 0 {
            if let Some(tls_config) = self.context.tls.clone() {
                trace!("TLS handshake starting");
                return self
                    .tls_handshake(stream, remote_addr, local_addr, tls_config)
                    .await;
            }
            debug!("TLS requested by peer, not used, no TLS configured");
        } else if self
            .context
            .tls
            .as_ref()
            .is_some_and(|tls| tls.is_required())
        {
            debug!("contact header refused, TLS required and not offered by peer");
            metrics::counter!("tcpclv4.contact_headers.refused", "reason" => "tls_required")
                .increment(1);
            terminate(
                MessageCodec::new_framed(stream, self.context.segment_mru.get()),
                SessionTermReasonCode::ContactFailure,
                self.context.contact_timeout_duration(),
                &self.context.task_cancel_token,
            )
            .await;

            return Err(Error::InvalidProtocol);
        }

        debug!("contact header accepted without TLS");
        let segment_mru = self.context.segment_mru.get();
        self.new_active(
            local_addr,
            remote_addr,
            None,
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
    ) -> Result<(), Error> {
        let server_name = if let Some(configured_name) = tls_config.server_name() {
            ServerName::try_from(configured_name.to_string()).map_err(|e| {
                error!(
                    error = &e as &dyn error::Error,
                    "TLS server name in the configuration is not valid"
                );
                Error::InvalidProtocol
            })?
        } else if remote_addr.ip().is_loopback() {
            ServerName::try_from("localhost").map_err(|e| {
                error!(
                    error = &e as &dyn error::Error,
                    "TLS server name is not valid"
                );
                Error::InvalidProtocol
            })?
        } else {
            // A certificate naming a domain rejects an IP.
            ServerName::from(remote_addr.ip())
        };

        let connector = tls_config.connector();
        let tls_stream = connector
            .connect(server_name, stream)
            .await
            .map_err(Error::TlsHandshake)?;

        debug!("TLS handshake completed");

        let segment_mru = self.context.segment_mru.get();
        self.new_active(
            local_addr,
            remote_addr,
            None,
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
        mut transport: T,
    ) -> Result<(), Error>
    where
        T: StreamExt<Item = Result<Message, codec::Error>>
            + SinkExt<Message, Error = codec::Error>
            + Unpin
            + Send
            + 'static,
    {
        trace!("SESS_INIT sending");

        transport
            .send(Message::SessionInit(SessionInitMessage {
                keepalive_interval: self.context.keepalive_interval.get(),
                segment_mru: self.context.segment_mru.get(),
                transfer_mru: self.context.transfer_mru.get(),
                node_id: self.context.first_node_id(),
                ..Default::default()
            }))
            .await
            .inspect_err(|e| debug!(error = e as &dyn error::Error, "SESS_INIT send failed"))?;

        trace!("SESS_INIT reading");

        let peer_init = loop {
            match next_with_timeout(
                &mut transport,
                self.context.contact_timeout_duration(),
                &self.context.task_cancel_token,
            )
            .await
            .inspect_err(|e| debug!(error = e as &dyn error::Error, "SESS_INIT not received"))?
            {
                Message::SessionInit(init) => break init,
                msg => {
                    debug!(tcpcl.message = ?msg.message_type(), "message rejected, SESS_INIT expected");
                    metrics::counter!("tcpclv4.messages.rejected", "reason" => "unexpected")
                        .increment(1);

                    transport
                        .send(Message::Reject(MessageRejectMessage {
                            reason_code: MessageRejectionReasonCode::Unexpected,
                            rejected_message: msg.message_type() as u8,
                        }))
                        .await
                        .inspect_err(|e| {
                            debug!(error = e as &dyn error::Error, "MSG_REJECT send failed")
                        })?;
                }
            };
        };

        // RFC 9174 Section 4.7: the keepalive is the minimum of the two
        // SESS_INIT values.
        let keepalive_interval = self
            .context
            .keepalive_interval
            .negotiate(peer_init.keepalive_interval)
            .get();

        debug!(
            peer.node = peer_init.node_id.as_ref().map(display),
            tcpcl.keepalive = keepalive_interval,
            tcpcl.segment_mru = peer_init.segment_mru,
            tcpcl.transfer_mru = peer_init.transfer_mru,
            "SESS_INIT received"
        );

        for i in &peer_init.session_extensions {
            if i.item_flags.critical {
                // No extension is supported, so a critical one ends the
                // session.
                debug!(
                    peer.node = peer_init.node_id.as_ref().map(display),
                    tcpcl.extension = i.item_type,
                    "SESS_INIT refused, unsupported critical extension"
                );
                metrics::counter!("tcpclv4.session.refused", "reason" => "critical_extension")
                    .increment(1);
                terminate(
                    transport,
                    SessionTermReasonCode::ContactFailure,
                    Duration::from_secs(u64::from(keepalive_interval) * 2),
                    &self.context.task_cancel_token,
                )
                .await;
                return Err(Error::InvalidProtocol);
            }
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

        hardy_async::spawn!(
            self.tasks,
            "active_session_writer",
            async move {
                writer_task.run().await;
            }
            .in_current_span()
        );

        self.spawn_session(
            session,
            ingest_rx,
            Connection { tx, local_addr },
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

        hardy_async::spawn!(
            self.tasks,
            "active_session_task",
            async move {
                debug!(
                    peer.addr = %ClaAddress::Tcp(remote_addr),
                    peer.node = node_id.as_ref().map(display),
                    local.addr = %local_addr,
                    "session established"
                );

                registry
                    .register_session(sink, connection, remote_addr, Origin::Dialled, node_id)
                    .await;

                metrics::counter!("tcpclv4.session.established").increment(1);

                // Nobody is waiting if the dial was dropped.
                _ = registered_tx.send(());

                session.run(ingest_rx).await;

                registry.unregister_session(&local_addr, &remote_addr).await
            }
            .in_current_span()
        );

        // The task signals before it runs the session, so the signal is lost
        // only with the runtime.
        registered_rx.await.map_err(|_| Error::ShuttingDown)
    }
}

#[cfg(test)]
mod tests {
    use tokio::{net::TcpListener, spawn};

    use super::*;
    use crate::connection::context::tests::test_context;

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

    // A handshake the peer answers with bytes that are not TLS returns its
    // cause, so the dialler's log names TLS rather than the contact header.
    #[tokio::test]
    async fn a_failed_tls_handshake_returns_its_cause() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut header = [0u8; 6];
            stream.read_exact(&mut header).await.unwrap();
            stream.write_all(b"dtn!\x04\x01").await.unwrap();
            stream.write_all(b"not a TLS server hello").await.unwrap();
            stream.shutdown().await.unwrap();
        });

        let tls = Tls::builder()
            .dangerous()
            .insecure_skip_verify()
            .build()
            .unwrap();
        let connector = Connector {
            tasks: Arc::new(TaskPool::new()),
            context: test_context(Some(Arc::new(tls))),
        };
        assert!(matches!(
            connector.connect(&addr).await,
            Err(Error::TlsHandshake(_))
        ));
        server.await.unwrap();
    }
}
