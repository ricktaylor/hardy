use core::{
    fmt::{self, Debug, Formatter},
    num::NonZeroU32,
    time::Duration,
};
use std::{
    net::{SocketAddr, TcpListener as StdTcpListener},
    sync::Arc,
};

use hardy_async::TaskPool;
// Aliased beside tokio's `TcpListener`, which the service accepts from.
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpStream},
    sync::Semaphore,
    time::timeout,
};
use tower::{Service as _, ServiceBuilder, ServiceExt as _, service_fn};
use trace_err::*;
#[cfg(feature = "instrument")]
use tracing::instrument;
use tracing::{debug, error, info, warn};

use crate::{
    codec::{MessageCodec, SessionTermReasonCode},
    context::ConnectionContext,
    registry::Origin,
    session::establish::{Role, establish},
    tls::Tls,
    transport::Transport,
};

pub struct Listener {
    pub connection_rate_limit: NonZeroU32,
    pub session_permits: Arc<Semaphore>,
    pub context: ConnectionContext,
}

impl Debug for Listener {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("Listener")
            .field("connection_rate_limit", &self.connection_rate_limit)
            .field("context", &self.context)
            .finish_non_exhaustive()
    }
}

impl Listener {
    // The socket arrives already bound (and non-blocking) from the
    // builder; this task registers it with the runtime and accepts.
    #[cfg_attr(feature = "instrument", instrument(skip(tasks, socket)))]
    pub async fn listen(self, tasks: Arc<TaskPool>, socket: StdTcpListener) {
        let Ok(socket) = TcpListener::from_std(socket)
            .inspect_err(|e| error!("Failed to register the TCP listener with the runtime: {e:?}"))
        else {
            return;
        };

        match socket.local_addr() {
            Ok(address) => info!("TCP server listening on {address}"),
            Err(_) => info!("TCP server listening"),
        }

        let socket = Arc::new(socket);
        let mut accept = ServiceBuilder::new()
            .rate_limit(
                u64::from(self.connection_rate_limit.get()),
                Duration::from_secs(1),
            )
            .service(service_fn(move |()| {
                let socket = socket.clone();
                async move { socket.accept().await }
            }));

        let cancel_token = tasks.cancel_token();
        loop {
            // Held until the session ends. At the limit nothing is accepted,
            // so further peers wait in the kernel's backlog instead of each
            // holding a task, a socket and a reassembly buffer.
            let permit = tokio::select! {
                permit = self.session_permits.clone().acquire_owned() => {
                    permit.trace_expect("Session permit semaphore closed")
                }
                _ = cancel_token.cancelled() => break,
            };

            let accepted = tokio::select! {
                r = async { accept.ready().await?.call(()).await } => r,
                _ = cancel_token.cancelled() => break,
            };

            match accepted {
                Ok((stream, remote_addr)) => {
                    debug!(%remote_addr, "New TCP connection");
                    // Spawned at once, so one slow contact does not block the
                    // accept loop.
                    let context = self.context.clone();
                    hardy_async::spawn!(tasks, "passive_session_task", async move {
                        let _permit = permit;
                        context.accept_contact(stream, remote_addr).await
                    });
                }
                // EMFILE, ENFILE and ECONNABORTED are per-connection: the
                // listening socket remains usable, so the next accept is tried.
                Err(e) => warn!("Failed to accept connection: {e}"),
            }
        }
    }
}

impl ConnectionContext {
    #[cfg_attr(feature = "instrument", instrument(skip(self)))]
    pub(crate) async fn accept_contact(self, mut stream: TcpStream, remote_addr: SocketAddr) {
        // Small messages must not wait on Nagle's algorithm.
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
        // sees this side's header.
        if let Err(e) = stream.write_all(&self.accepting_contact_header()).await {
            debug!(%local_addr, %remote_addr, "Failed to send contact header: {e}");
            return;
        }

        if buffer[4] != 4 {
            debug!(%local_addr, %remote_addr, "Unsupported protocol version {}", buffer[4]);

            return self
                .terminate_contact(
                    MessageCodec::new_framed(stream, self.segment_mru.get()),
                    SessionTermReasonCode::VersionMismatch,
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
            // RFC 9174 Section 4.2: TLS needs both flags, and the accepting
            // header did not advertise it.
            debug!(%local_addr, %remote_addr, "TLS requested by peer, but this listener cannot serve TLS (no identity configured)");
        } else if self.tls.as_ref().is_some_and(|tls| tls.is_required()) {
            warn!(%local_addr, %remote_addr, "Peer does not support TLS, but TLS is required by configuration");
            return self
                .terminate_contact(
                    MessageCodec::new_framed(stream, self.segment_mru.get()),
                    SessionTermReasonCode::ContactFailure,
                )
                .await;
        }

        debug!(%local_addr, %remote_addr, "New TCP (NO-TLS) connection accepted");
        let segment_mru = self.segment_mru.get();
        self.run_session(
            local_addr,
            remote_addr,
            MessageCodec::new_framed(stream, segment_mru),
        )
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
        // `has_identity()` was checked before `tls_accept`.
        let acceptor = tls_config
            .acceptor()
            .trace_expect("TLS server config not available");

        // Bounded like the contact header: a peer that stalls mid-handshake would
        // otherwise hold the task and the socket indefinitely.
        let Ok(accepted) = timeout(self.contact_timeout_duration(), acceptor.accept(stream)).await
        else {
            debug!(%local_addr, %remote_addr, "TLS handshake timed out");
            return;
        };
        match accepted {
            Ok(tls_stream) => {
                // A verified peer holds a certificate from a trusted CA, not one
                // bound to its Node ID (RFC 9174 Section 4.4.4.3): see Peer
                // identity in the design document.
                debug!(%local_addr, %remote_addr, "TLS session key negotiation completed");
                let segment_mru = self.segment_mru.get();
                self.run_session(
                    local_addr,
                    remote_addr,
                    MessageCodec::new_framed(tls_stream, segment_mru),
                )
                .await;
            }
            Err(e) => {
                debug!(%local_addr, %remote_addr, "TLS session key negotiation failed: {e}");
            }
        }
    }

    /// Negotiates the session with the peer and runs it to its close.
    #[cfg_attr(feature = "instrument", instrument(skip(self, transport)))]
    async fn run_session<T>(self, local_addr: SocketAddr, remote_addr: SocketAddr, transport: T)
    where
        T: Transport + Send + 'static,
    {
        if let Ok(established) =
            establish(&self, Role::Passive, local_addr, remote_addr, transport).await
        {
            // Boxed to keep the accept chain's future shallow enough for
            // rustc's layout query depth limit.
            Box::pin(established.run(&self, Origin::Accepted, None)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use tokio::spawn;

    use super::*;
    use crate::{context::tests::test_context, transport::MAX_UNEXPECTED_MESSAGES};

    async fn socket_pair() -> (TcpStream, TcpStream, SocketAddr) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (client, (server, peer_addr)) = tokio::join!(TcpStream::connect(addr), async {
            listener.accept().await.unwrap()
        });
        (client.unwrap(), server, peer_addr)
    }

    // A SESS_INIT with no node ID and the given MRUs and extension list
    // (RFC 9174 Section 4.6).
    fn sess_init(segment_mru: u64, extensions: &[u8]) -> Vec<u8> {
        let mut msg = vec![0x07, 0x00, 0x00];
        msg.extend_from_slice(&segment_mru.to_be_bytes());
        msg.extend_from_slice(&0x4000_0000u64.to_be_bytes());
        msg.extend_from_slice(&0u16.to_be_bytes());
        msg.extend_from_slice(&(extensions.len() as u32).to_be_bytes());
        msg.extend_from_slice(extensions);
        msg
    }

    // The passive side's contact header and SESS_INIT, which carries no node
    // ID under `test_context`.
    async fn read_contact_and_sess_init(client: &mut TcpStream) {
        let mut reply = [0u8; 6];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply, *b"dtn!\x04\x00");
        let mut init = [0u8; 25];
        client.read_exact(&mut init).await.unwrap();
        assert_eq!(init[0], 0x07);
    }

    // UT-TCP-02, RFC 9174 Section 4.1.
    #[tokio::test]
    async fn passive_rejects_bad_magic_without_a_reply() {
        let (mut client, server, peer_addr) = socket_pair().await;
        let contact = spawn(test_context(None).accept_contact(server, peer_addr));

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
        let contact = spawn(test_context(None).accept_contact(server, peer_addr));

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
        let contact = spawn(test_context(Some(tls)).accept_contact(server, peer_addr));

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

    // RFC 9174 Section 4.7: a peer that can receive no segment at all gets
    // no session.
    #[tokio::test]
    async fn passive_refuses_a_zero_segment_mru() {
        let (mut client, server, peer_addr) = socket_pair().await;
        let contact = spawn(test_context(None).accept_contact(server, peer_addr));

        client.write_all(b"dtn!\x04\x00").await.unwrap();
        client.write_all(&sess_init(0, &[])).await.unwrap();
        read_contact_and_sess_init(&mut client).await;

        // Header, flags (not a reply), Contact Failure.
        let mut term = [0u8; 3];
        client.read_exact(&mut term).await.unwrap();
        assert_eq!(term, [0x05, 0x00, 0x04]);

        client.write_all(&[0x05, 0x01, 0x04]).await.unwrap();
        contact.await.unwrap();
    }

    // RFC 9174 Section 4.8: an unknown session extension item with the
    // CRITICAL flag ends the session.
    #[tokio::test]
    async fn passive_refuses_an_unknown_critical_session_extension() {
        let (mut client, server, peer_addr) = socket_pair().await;
        let contact = spawn(test_context(None).accept_contact(server, peer_addr));

        client.write_all(b"dtn!\x04\x00").await.unwrap();
        // Flags (CRITICAL), type, empty value.
        client
            .write_all(&sess_init(16384, &[0x01, 0xAB, 0xCD, 0x00, 0x00]))
            .await
            .unwrap();
        read_contact_and_sess_init(&mut client).await;

        // Header, flags (not a reply), Contact Failure.
        let mut term = [0u8; 3];
        client.read_exact(&mut term).await.unwrap();
        assert_eq!(term, [0x05, 0x00, 0x04]);

        client.write_all(&[0x05, 0x01, 0x04]).await.unwrap();
        contact.await.unwrap();
    }

    // A peer that never sends SESS_INIT is answered MSG_REJECT a bounded
    // number of times, then dropped.
    #[tokio::test]
    async fn passive_gives_up_after_a_run_of_unexpected_messages() {
        let (mut client, server, peer_addr) = socket_pair().await;
        let contact = spawn(test_context(None).accept_contact(server, peer_addr));

        client.write_all(b"dtn!\x04\x00").await.unwrap();
        let mut reply = [0u8; 6];
        client.read_exact(&mut reply).await.unwrap();

        // KEEPALIVE is valid only once the session is established.
        client
            .write_all(&[0x04].repeat(MAX_UNEXPECTED_MESSAGES + 1))
            .await
            .unwrap();
        let mut rejects = Vec::new();
        client.read_to_end(&mut rejects).await.unwrap();
        // Header, Message Unexpected, the rejected type.
        assert_eq!(rejects, [0x06, 0x03, 0x04].repeat(MAX_UNEXPECTED_MESSAGES));
        contact.await.unwrap();
    }
}
