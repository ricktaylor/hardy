use std::{
    fmt::{self, Debug, Formatter},
    net::SocketAddr,
    sync::Arc,
    time::Duration,
};

use futures::{SinkExt, StreamExt};
use hardy_async::TaskPool;
use hardy_bpa::cla::ClaAddress;
use rustls::pki_types::ServerName;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::TcpStream,
    sync::mpsc::channel,
    time::timeout,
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
        Connection,
        context::{ConnectionContext, negotiate_segment_mtu},
    },
    session::{self, Session},
    tls::Tls,
    transport::{next_with_timeout, terminate},
    writer::create_writer,
};

pub struct Connector {
    pub tasks: Arc<TaskPool>,
    pub ctx: ConnectionContext,
}

impl Debug for Connector {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("Connector")
            .field("ctx", &self.ctx)
            .finish_non_exhaustive()
    }
}

impl Connector {
    #[cfg_attr(feature = "instrument", instrument)]
    pub async fn connect(self, remote_addr: &SocketAddr) -> Result<(), session::Error> {
        // Bound the connect itself: a silently dropped SYN otherwise hangs
        // for the OS connect timeout (minutes at Linux defaults), and the
        // dial-before-queueing preference makes that stall a forward
        let mut stream = timeout(
            self.ctx.contact_timeout_duration(),
            TcpStream::connect(remote_addr),
        )
        .await
        .map_err(|_| {
            debug!("Timed out TCP connecting to {remote_addr}");
            session::Error::PeerTimeout
        })?
        .inspect_err(|e| debug!("Failed to TCP connect to {remote_addr}: {e}"))?;

        // Disable Nagle's algorithm to ensure timely delivery of small messages
        // like XFER_ACK, KEEPALIVE, and SESS_TERM
        stream
            .set_nodelay(true)
            .inspect_err(|e| debug!("Failed to set TCP_NODELAY: {e}"))
            .ok();

        let local_addr = stream
            .local_addr()
            .trace_expect("Failed to get socket local address");

        // Send contact header
        stream
            .write_all(&self.ctx.dialing_contact_header())
            .await
            .inspect_err(
                |e| debug!(%local_addr, %remote_addr, "Failed to send contact header: {e}"),
            )?;

        // Receive contact header
        let mut buffer = [0u8; 6];
        timeout(
            self.ctx.contact_timeout_duration(),
            stream.read_exact(&mut buffer),
        )
        .await
        .map_err(|_| session::Error::PeerTimeout)
        .inspect_err(|_| debug!(%local_addr, %remote_addr, "Connection timed out"))?
        .inspect_err(|e| debug!(%local_addr, %remote_addr, "Read failed: {e}"))?;

        // Parse contact header
        if buffer[0..4] != *b"dtn!" {
            debug!(%local_addr, %remote_addr, "Contact header isn't: 'dtn!'");
            return Err(session::Error::InvalidProtocol);
        }

        debug!(%local_addr, %remote_addr, "Contact header received");

        if buffer[4] != 4 {
            debug!(%local_addr, %remote_addr, "Unsupported protocol version {}", buffer[4]);

            if buffer[4] == 3 {
                debug!(%local_addr, %remote_addr, "Sending TCPCLv3 SHUTDOWN message");

                // Send a TCPCLv3 SHUTDOWN message
                stream.write_all(&[0x45, 0x01]).await.inspect_err(
                    |e| debug!(%local_addr, %remote_addr, "Failed to send TCPv3 SHUTDOWN message: {e}"),
                )?;
                stream.shutdown().await?;
            } else {
                // Terminate session
                terminate(
                    MessageCodec::new_framed(stream),
                    SessionTermReasonCode::VersionMismatch,
                    Duration::from_secs(self.ctx.contact_timeout.get().into()),
                    &self.ctx.task_cancel_token,
                )
                .await;
            }
            return Err(session::Error::InvalidProtocol);
        }

        if buffer[5] & 0xFE != 0 {
            debug!(%local_addr, %remote_addr, "Reserved flags {:#x} set in contact header", buffer[5]);
        }

        if buffer[5] & 1 != 0 {
            if let Some(tls_config) = self.ctx.tls.clone() {
                debug!(%local_addr, %remote_addr, "Initiating TLS handshake");
                return self
                    .tls_handshake(stream, remote_addr, local_addr, tls_config)
                    .await
                    .inspect_err(|e| {
                        debug!(%local_addr, %remote_addr, "TLS session negotiation failed: {e}")
                    });
            }
            debug!(%local_addr, %remote_addr, "TLS requested by peer but no TLS configuration provided");
        } else if self.ctx.tls.as_ref().is_some_and(|tls| tls.is_required()) {
            debug!(%local_addr, %remote_addr, "Peer does not support TLS, but TLS is required by configuration");
            terminate(
                MessageCodec::new_framed(stream),
                SessionTermReasonCode::ContactFailure,
                Duration::from_secs(self.ctx.contact_timeout.get().into()),
                &self.ctx.task_cancel_token,
            )
            .await;

            return Err(session::Error::InvalidProtocol);
        }

        debug!(%local_addr, %remote_addr, "New TCP (NO-TLS) connection connected");
        self.new_active(
            local_addr,
            remote_addr,
            None,
            MessageCodec::new_framed(stream),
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
    ) -> Result<(), session::Error> {
        // Priority: configured name > localhost (loopback) > IP address
        let server_name = if let Some(configured_name) = tls_config.server_name() {
            // Use the configured server name (for certificates issued to domain names)
            ServerName::try_from(configured_name.to_string()).map_err(|e| {
                error!("Invalid configured server name for TLS: {e}");
                session::Error::InvalidProtocol
            })?
        } else if remote_addr.ip().is_loopback() {
            // Fallback: localhost for loopback connections
            ServerName::try_from("localhost").map_err(|e| {
                error!("Invalid server name for TLS: {e}");
                session::Error::InvalidProtocol
            })?
        } else {
            // Fallback: IP address (may fail if certificate is for a domain name)
            ServerName::from(remote_addr.ip())
        };

        let connector = tls_config.connector();
        let tls_stream = connector.connect(server_name, stream).await.map_err(|e| {
            debug!(%local_addr, %remote_addr, "TLS session key negotiation failed: {e}");
            session::Error::InvalidProtocol
        })?;

        // A configured identity was presented if the peer requested client
        // authentication; a rejected certificate fails the handshake above
        debug!(%local_addr, %remote_addr, "TLS session key negotiation completed");

        self.new_active(
            local_addr,
            remote_addr,
            None,
            MessageCodec::new_framed(tls_stream),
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
    ) -> Result<(), session::Error>
    where
        T: StreamExt<Item = Result<Message, codec::Error>>
            + SinkExt<Message, Error = codec::Error>
            + Unpin
            + Send
            + 'static,
    {
        debug!(%local_addr, %remote_addr, "Sending SESS_INIT");

        // Send our SESS_INIT message
        transport
            .send(Message::SessionInit(SessionInitMessage {
                keepalive_interval: self.ctx.keepalive_interval.get(),
                segment_mru: self.ctx.segment_mru.get(),
                transfer_mru: self.ctx.transfer_mru.get(),
                node_id: self.ctx.first_node_id(),
                ..Default::default()
            }))
            .await
            .inspect_err(
                |e| debug!(%local_addr, %remote_addr, "Failed to send SESS_INIT message: {e:?}"),
            )?;

        debug!(%local_addr, %remote_addr, "Reading SESS_INIT");

        // Read the SESS_INIT message with timeout
        let peer_init = loop {
            match next_with_timeout(
                &mut transport,
                Duration::from_secs(self.ctx.contact_timeout.get().into()),
                &self.ctx.task_cancel_token,
            )
            .await
            .inspect_err(
                |e| debug!(%local_addr, %remote_addr, "Failed to receive SESS_INIT message: {e:?}"),
            )? {
                Message::SessionInit(init) => break init,
                msg => {
                    debug!(%local_addr, %remote_addr, "Unexpected message while waiting for SESS_INIT: {msg:?}");

                    // Send a MSG_REJECT/Unexpected message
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

        // Negotiated KeepAlive - See RFC9174 Section 5.1.1
        let keepalive_interval = self
            .ctx
            .keepalive_interval
            .negotiate(peer_init.keepalive_interval)
            .get();

        // Check peer init
        for i in &peer_init.session_extensions {
            if i.flags.critical {
                // We just don't support extensions!
                terminate(
                    transport,
                    SessionTermReasonCode::ContactFailure,
                    Duration::from_secs(u64::from(keepalive_interval) * 2),
                    &self.ctx.task_cancel_token,
                )
                .await;
                return Err(session::Error::InvalidProtocol);
            }
        }

        let (tx, rx) = channel(1);
        let peer_node = peer_init.node_id.clone();
        let peer_addr = Some(ClaAddress::Tcp(*remote_addr));
        let cancel_token = self.ctx.session_cancel_token.clone();
        let keepalive_duration = ConnectionContext::keepalive_as_duration(keepalive_interval);

        // Split the transport into reader and writer halves
        // This allows the writer task to send keepalives independently of the
        // session loop, preventing session timeout when dispatch() blocks.
        let (transport_writer, transport_reader) = transport.split();

        // Create the writer task (handles keepalives independently)
        let (writer_handle, writer_task) =
            create_writer(transport_writer, keepalive_duration, cancel_token.clone());

        let (session, ingest_rx) = Session::new(
            transport_reader,
            writer_handle,
            self.ctx.sink.clone(),
            peer_node,
            peer_addr,
            keepalive_duration,
            negotiate_segment_mtu(segment_mtu, peer_init.segment_mru),
            // Clamped in the u64 domain to the allocator's addressable
            // bound, not usize::MAX, so the session's accumulation guard
            // stays satisfiable.
            usize::try_from(self.ctx.transfer_mru.get().min(isize::MAX as u64))
                .expect("clamped into the addressable range"),
            rx,
            cancel_token,
        );

        // Kick off the run() as a background task
        // Extract what we need to avoid capturing `self` (which has Arc<TaskPool>)
        let registry = self.ctx.registry.clone();
        let sink = self.ctx.sink.clone();
        let remote_addr = *remote_addr;

        // Spawn the writer task first
        hardy_async::spawn!(self.tasks, "active_session_writer", async move {
            writer_task.run().await;
        });

        // Register before returning: the dialing forward re-checks the pool
        // as soon as connect() returns, and registration inside the spawned
        // task would let that same forward miss its own fresh session and
        // dial again
        registry
            .register_session(
                sink,
                Connection { tx, local_addr },
                remote_addr,
                peer_init.node_id,
            )
            .await;

        metrics::counter!("tcpclv4.session.established").increment(1);

        hardy_async::spawn!(self.tasks, "active_session_task", async move {
            session.run(ingest_rx).await;

            debug!(%local_addr, %remote_addr, "Session closed");

            // Unregister the session for addr, whatever happens
            registry.unregister_session(&local_addr, &remote_addr).await
        });

        Ok(())
    }
}
