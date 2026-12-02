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
    pub async fn connect(self, remote_addr: &SocketAddr) -> Result<(), session::Error> {
        // The connect is bounded because a silently dropped SYN otherwise
        // hangs for the OS connect timeout, minutes at Linux defaults, and
        // that stalls the forward that is dialing.
        let mut stream = timeout(
            self.context.contact_timeout_duration(),
            TcpStream::connect(remote_addr),
        )
        .await
        .map_err(|_| {
            debug!("Timed out TCP connecting to {remote_addr}");
            session::Error::PeerTimeout
        })?
        .inspect_err(|e| debug!("Failed to TCP connect to {remote_addr}: {e}"))?;

        // Nagle's algorithm would delay XFER_ACK, KEEPALIVE and SESS_TERM.
        stream
            .set_nodelay(true)
            .inspect_err(|e| debug!("Failed to set TCP_NODELAY: {e}"))
            .ok();

        let local_addr = stream
            .local_addr()
            .trace_expect("Failed to get socket local address");

        stream
            .write_all(&self.context.dialing_contact_header())
            .await
            .inspect_err(
                |e| debug!(%local_addr, %remote_addr, "Failed to send contact header: {e}"),
            )?;

        let mut buffer = [0u8; 6];
        timeout(
            self.context.contact_timeout_duration(),
            stream.read_exact(&mut buffer),
        )
        .await
        .map_err(|_| session::Error::PeerTimeout)
        .inspect_err(|_| debug!(%local_addr, %remote_addr, "Connection timed out"))?
        .inspect_err(|e| debug!(%local_addr, %remote_addr, "Read failed: {e}"))?;

        if buffer[0..4] != *b"dtn!" {
            debug!(%local_addr, %remote_addr, "Contact header isn't: 'dtn!'");
            return Err(session::Error::InvalidProtocol);
        }

        debug!(%local_addr, %remote_addr, "Contact header received");

        if buffer[4] != 4 {
            debug!(%local_addr, %remote_addr, "Unsupported protocol version {}", buffer[4]);

            if buffer[4] == 3 {
                debug!(%local_addr, %remote_addr, "Sending TCPCLv3 SHUTDOWN message");

                // A TCPCLv3 SHUTDOWN lets a legacy peer close cleanly.
                stream.write_all(&[0x45, 0x01]).await.inspect_err(
                    |e| debug!(%local_addr, %remote_addr, "Failed to send TCPv3 SHUTDOWN message: {e}"),
                )?;
                stream.shutdown().await?;
            } else {
                terminate(
                    MessageCodec::new_framed(stream),
                    SessionTermReasonCode::VersionMismatch,
                    Duration::from_secs(self.context.contact_timeout.get().into()),
                    &self.context.task_cancel_token,
                )
                .await;
            }
            return Err(session::Error::InvalidProtocol);
        }

        if buffer[5] & 0xFE != 0 {
            debug!(%local_addr, %remote_addr, "Reserved flags {:#x} set in contact header", buffer[5]);
        }

        if buffer[5] & 1 != 0 {
            if let Some(tls_config) = self.context.tls.clone() {
                debug!(%local_addr, %remote_addr, "Initiating TLS handshake");
                return self
                    .tls_handshake(stream, remote_addr, local_addr, tls_config)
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
                MessageCodec::new_framed(stream),
                SessionTermReasonCode::ContactFailure,
                Duration::from_secs(self.context.contact_timeout.get().into()),
                &self.context.task_cancel_token,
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
        let server_name = if let Some(configured_name) = tls_config.server_name() {
            ServerName::try_from(configured_name.to_string()).map_err(|e| {
                error!("Invalid configured server name for TLS: {e}");
                session::Error::InvalidProtocol
            })?
        } else if remote_addr.ip().is_loopback() {
            ServerName::try_from("localhost").map_err(|e| {
                error!("Invalid server name for TLS: {e}");
                session::Error::InvalidProtocol
            })?
        } else {
            ServerName::from(remote_addr.ip())
        };

        let connector = tls_config.connector();
        let tls_stream = connector.connect(server_name, stream).await.map_err(|e| {
            debug!(%local_addr, %remote_addr, "TLS session key negotiation failed: {e}");
            session::Error::InvalidProtocol
        })?;

        // Client authentication, when the peer requests it, is part of the
        // handshake above. A rejected identity has already failed by this
        // point.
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
            match next_with_timeout(
                &mut transport,
                Duration::from_secs(self.context.contact_timeout.get().into()),
                &self.context.task_cancel_token,
            )
            .await
            .inspect_err(
                |e| debug!(%local_addr, %remote_addr, "Failed to receive SESS_INIT message: {e:?}"),
            )? {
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

        let keepalive_interval = self
            .context
            .keepalive_interval
            .negotiate(peer_init.keepalive_interval)
            .get();

        for extension in &peer_init.session_extensions {
            if extension.flags.critical {
                // No session extension is supported. A critical one fails the
                // contact (RFC 9174 Section 4.8).
                terminate(
                    transport,
                    SessionTermReasonCode::ContactFailure,
                    Duration::from_secs(u64::from(keepalive_interval) * 2),
                    &self.context.task_cancel_token,
                )
                .await;
                return Err(session::Error::InvalidProtocol);
            }
        }

        let (tx, rx) = channel(1);
        let peer_node = peer_init.node_id.clone();
        let peer_addr = Some(ClaAddress::Tcp(*remote_addr));
        let cancel_token = self.context.session_cancel_token.clone();
        let keepalive_duration = ConnectionContext::keepalive_as_duration(keepalive_interval);

        // The writer runs as its own task, so keepalives continue while the
        // session loop is blocked in `dispatch`.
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
            // Clamped in `u64` to `isize::MAX`, the allocator's addressable
            // bound, rather than `usize::MAX`: the session compares bundle
            // lengths against this value.
            usize::try_from(self.context.transfer_mru.get().min(isize::MAX as u64))
                .expect("clamped into the addressable range"),
            rx,
            cancel_token,
        );

        // The tasks capture clones rather than `self`, whose `Arc<TaskPool>`
        // would otherwise be held by a task on that pool.
        let registry = self.context.registry.clone();
        let sink = self.context.sink.clone();
        let remote_addr = *remote_addr;

        hardy_async::spawn!(self.tasks, "active_session_writer", async move {
            writer_task.run().await;
        });

        // The session is registered before `connect` returns, because the
        // dialing forward re-checks the pool as soon as it does. Registering in
        // the spawned task would let that forward miss it and dial again.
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

            registry.unregister_session(&local_addr, &remote_addr).await
        });

        Ok(())
    }
}
