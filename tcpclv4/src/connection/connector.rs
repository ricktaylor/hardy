use core::fmt::{self, Debug, Formatter};
use std::{net::SocketAddr, sync::Arc};

use hardy_async::TaskPool;
use rustls::pki_types::ServerName;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::TcpStream,
    sync::oneshot,
    time::timeout,
};
use trace_err::*;
#[cfg(feature = "instrument")]
use tracing::instrument;
use tracing::{debug, error};

use crate::{
    codec::{MessageCodec, SessionTermReasonCode},
    context::ConnectionContext,
    error::ConnectError,
    registry::Origin,
    session::establish::{Role, establish},
    tls::Tls,
    transport::Transport,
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
    pub async fn connect(self, remote_addr: SocketAddr) -> Result<(), ConnectError> {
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
            ConnectError::Timeout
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
        .map_err(|_| ConnectError::Timeout)
        .inspect_err(|_| debug!(%local_addr, %remote_addr, "Connection timed out"))?
        .inspect_err(|e| debug!(%local_addr, %remote_addr, "Read failed: {e}"))?;

        if buffer[0..4] != *b"dtn!" {
            debug!(%local_addr, %remote_addr, "Contact header isn't: 'dtn!'");
            return Err(ConnectError::InvalidProtocol);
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
                self.context
                    .terminate_contact(
                        MessageCodec::new_framed(stream, self.context.segment_mru.get()),
                        SessionTermReasonCode::VersionMismatch,
                    )
                    .await;
            }
            return Err(ConnectError::InvalidProtocol);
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
            self.context
                .terminate_contact(
                    MessageCodec::new_framed(stream, self.context.segment_mru.get()),
                    SessionTermReasonCode::ContactFailure,
                )
                .await;

            return Err(ConnectError::InvalidProtocol);
        }

        debug!(%local_addr, %remote_addr, "New TCP (NO-TLS) connection connected");
        let segment_mru = self.context.segment_mru.get();
        self.start_session(
            local_addr,
            remote_addr,
            MessageCodec::new_framed(stream, segment_mru),
        )
        .await
    }

    #[cfg_attr(feature = "instrument", instrument(skip(stream)))]
    async fn tls_handshake(
        self: Connector,
        stream: TcpStream,
        remote_addr: SocketAddr,
        local_addr: SocketAddr,
        tls_config: Arc<Tls>,
    ) -> Result<(), ConnectError> {
        let server_name = if let Some(configured_name) = tls_config.server_name() {
            ServerName::try_from(configured_name.to_string()).map_err(|e| {
                error!("Invalid configured server name for TLS: {e}");
                ConnectError::InvalidProtocol
            })?
        } else if remote_addr.ip().is_loopback() {
            ServerName::try_from("localhost").map_err(|e| {
                error!("Invalid server name for TLS: {e}");
                ConnectError::InvalidProtocol
            })?
        } else {
            // A certificate naming a domain rejects an IP.
            ServerName::from(remote_addr.ip())
        };

        // Bounded like the contact header: a peer that stalls mid-handshake
        // would otherwise hold the task and the socket indefinitely.
        let connector = tls_config.connector();
        let tls_stream = timeout(
            self.context.contact_timeout_duration(),
            connector.connect(server_name, stream),
        )
        .await
        .map_err(|_| {
            debug!(%local_addr, %remote_addr, "TLS handshake timed out");
            ConnectError::Timeout
        })?
        .map_err(|e| {
            debug!(%local_addr, %remote_addr, "TLS session key negotiation failed: {e}");
            ConnectError::InvalidProtocol
        })?;

        debug!(%local_addr, %remote_addr, "TLS session key negotiation completed");

        let segment_mru = self.context.segment_mru.get();
        self.start_session(
            local_addr,
            remote_addr,
            MessageCodec::new_framed(tls_stream, segment_mru),
        )
        .await
    }

    /// Returns once the session is registered, so the forward that asked for
    /// the dial finds it in the pool rather than dialling again.
    ///
    /// Registration belongs to the task, not to this future: a caller may drop
    /// `connect` at any await, and a session registered by a dropped future
    /// would stay in its pool with no task to remove it.
    #[cfg_attr(feature = "instrument", instrument(skip(transport)))]
    async fn start_session<T>(
        self,
        local_addr: SocketAddr,
        remote_addr: SocketAddr,
        transport: T,
    ) -> Result<(), ConnectError>
    where
        T: Transport + Send + 'static,
    {
        let established = establish(
            &self.context,
            Role::Active,
            local_addr,
            remote_addr,
            transport,
        )
        .await?;

        let (registered_tx, registered_rx) = oneshot::channel();
        let context = self.context;
        hardy_async::spawn!(self.tasks, "active_session_task", async move {
            established
                .run(&context, Origin::Dialled, Some(registered_tx))
                .await
        });

        // The task signals before it runs the session, so the signal is lost
        // only with the runtime.
        registered_rx.await.map_err(|_| ConnectError::ShuttingDown)
    }
}

#[cfg(test)]
mod tests {
    use tokio::{net::TcpListener, spawn};

    use super::*;
    use crate::context::tests::test_context;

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
            connector.connect(addr).await,
            Err(ConnectError::InvalidProtocol)
        ));
        server.await.unwrap();
    }
}
