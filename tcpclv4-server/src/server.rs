use core::{error::Error, mem::take, ops::ControlFlow, time::Duration};
use std::sync::Arc;

use anyhow::{Context, anyhow};
use hardy_async::{CancellationToken, TaskPool};
use hardy_bpa::{
    bpa::BpaRegistration,
    cla::{self, ClaAddress},
};
use hardy_bpv7::eid::NodeIdList;
use hardy_proto::client::RemoteBpa;
use hardy_tcpclv4::Tcpclv4;
use tokio::{
    net::lookup_host,
    time::{Instant, sleep_until},
};
use tracing::{debug, field::display, info, warn};

use crate::config::Config;

// The least time between two dials of one static peer.
const PEER_REDIAL_INTERVAL: Duration = Duration::from_secs(5);

/// The run of consecutive failed attempts to reach one static peer. A peer
/// that stays down is redialled every few seconds, so an outage is logged at
/// warn when it starts and at info when it ends, and the attempts in between
/// at debug.
#[derive(Default)]
struct DialFailures(u32);

impl DialFailures {
    /// Counts a failed attempt to reach `peer`, at `addr` once it has
    /// resolved.
    fn report(&mut self, peer: &str, addr: Option<&ClaAddress>, error: &(dyn Error + 'static)) {
        self.0 = self.0.saturating_add(1);
        let addr = addr.map(display);
        if self.0 == 1 {
            warn!(peer.host = %peer, peer.addr = addr, error = error as &dyn Error, "peer unreachable");
        } else {
            debug!(peer.host = %peer, peer.addr = addr, error = error as &dyn Error, "peer still unreachable");
        }
    }

    /// Ends the run, returning how many attempts it held.
    fn end(&mut self) -> u32 {
        take(&mut self.0)
    }
}

pub struct Tcpclv4Server {
    cla: Arc<Tcpclv4>,
    bpa_address: String,
    cla_name: String,
    peers: Vec<String>,
    tasks: TaskPool,
}

impl Tcpclv4Server {
    /// TLS material is loaded and listeners bound here, so their errors surface
    /// before the server runs. `tasks` comes from the composition root, which
    /// owns process policy (signals to the pool's cancellation token).
    pub fn new(config: Config, tasks: TaskPool) -> anyhow::Result<Self> {
        let cla = Tcpclv4::try_from(config.cla).context("Failed to create the TCPCLv4 CLA")?;
        Ok(Self {
            cla: Arc::new(cla),
            bpa_address: config.bpa_address,
            cla_name: config.cla_name,
            peers: config.peers,
            tasks,
        })
    }

    pub async fn run(self) -> anyhow::Result<()> {
        info!(grpc.addr = %self.bpa_address, "connecting to BPA");

        let remote_bpa = RemoteBpa::new(self.bpa_address.clone());

        let node_ids = remote_bpa
            .register_cla(
                self.cla_name.clone(),
                self.cla.clone(),
                None,
                self.cla.cla_init(),
            )
            .await
            .context("CLA registration failed")?;

        info!(
            cla = %self.cla_name,
            local.node = %NodeIdList(&node_ids),
            "CLA registered"
        );

        for peer in &self.peers {
            let cla = self.cla.clone();
            let peer = peer.clone();
            let cancel = self.tasks.cancel_token().clone();
            hardy_async::spawn!(self.tasks, "peer_connect", async move {
                Self::connect_peer(&cla, &peer, PEER_REDIAL_INTERVAL, cancel).await;
            });
        }

        info!("TCPCLv4 server ready");

        self.tasks.cancel_token().cancelled().await;

        info!("TCPCLv4 server stopping");
        self.shutdown().await;
        info!("TCPCLv4 server stopped");

        Ok(())
    }

    /// Unregisters first, so the BPA stops offering bundles and sweeps this
    /// CLA's queues, then waits for the remaining tasks.
    async fn shutdown(&self) {
        info!(cla = %self.cla_name, "unregistering CLA");
        self.cla.unregister().await;
        info!("CLA unregistered, waiting for server tasks to stop");
        self.tasks.shutdown().await;
    }

    /// Resolution and connection failures are not fatal: a static peer may not
    /// be up yet. Cancellation stops it at any await, a name lookup or a dial
    /// in progress included. The BPA's dial subsystem
    /// (`bpa/docs/dial_on_demand_plan.md`) is planned to take this over.
    async fn connect_peer(
        cla: &Tcpclv4,
        peer: &str,
        redial_interval: Duration,
        cancel: CancellationToken,
    ) {
        cancel
            .run_until_cancelled(async {
                let mut failures = DialFailures::default();
                loop {
                    let dialled_at = Instant::now();
                    if Self::dial_and_hold(cla, peer, &mut failures)
                        .await
                        .is_break()
                    {
                        return;
                    }
                    sleep_until(dialled_at + redial_interval).await;
                }
            })
            .await;
    }

    /// Breaks when the entity has unregistered.
    async fn dial_and_hold(
        cla: &Tcpclv4,
        peer: &str,
        failures: &mut DialFailures,
    ) -> ControlFlow<()> {
        let addr = match lookup_host(peer).await.map(|mut addrs| addrs.next()) {
            Ok(Some(addr)) => addr,
            Ok(None) => {
                failures.report(peer, None, anyhow!("no addresses resolved").as_ref());
                return ControlFlow::Continue(());
            }
            Err(e) => {
                failures.report(peer, None, &e);
                return ControlFlow::Continue(());
            }
        };
        let peer_addr = ClaAddress::Tcp(addr);
        debug!(peer.host = %peer, peer.addr = %peer_addr, "dialling peer");
        match cla.connect(&addr).await {
            Ok(()) => {
                // The CLA logs the session itself; this line ends an outage.
                let dial_failures = failures.end();
                if dial_failures > 0 {
                    info!(
                        peer.host = %peer,
                        peer.addr = %peer_addr,
                        peer.dial_failures = dial_failures,
                        "peer reachable"
                    );
                }
                cla.sessions_closed(addr).await;
                debug!(peer.host = %peer, peer.addr = %peer_addr, "no session left to peer, redialling");
            }
            Err(cla::Error::Disconnected) => {
                debug!(peer.host = %peer, "CLA unregistered, peer no longer dialled");
                return ControlFlow::Break(());
            }
            Err(e) => failures.report(peer, Some(&peer_addr), &e),
        }
        ControlFlow::Continue(())
    }
}

#[cfg(test)]
mod tests {
    use core::{error::Error, fmt::Debug, iter::successors};
    // The std `TcpListener` is aliased beside tokio's.
    use std::{
        io::ErrorKind,
        net::{SocketAddr, TcpListener as StdTcpListener},
        sync::{Mutex, OnceLock},
        thread::{ThreadId, current},
    };

    use hardy_bpa::{
        async_trait,
        cla::{self, Acceptance, Cla as _, ClaAddress, Segment, Sink, TransferOutcome},
        stream::Receiver,
    };
    use hardy_bpv7::{
        bundle::Id,
        eid::{IpnNodeId, NodeId},
    };
    use hardy_tcpclv4::ContactTimeout;
    use tokio::{
        io::{AsyncReadExt as _, copy_bidirectional},
        net::{TcpListener, TcpStream},
        spawn,
        sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
        task::JoinHandle,
        time::timeout,
    };
    use tracing::{
        Event, Level, Metadata, Subscriber,
        callsite::rebuild_interest_cache,
        field::{Field, Visit},
        span::{Attributes, Id as SpanId, Record},
        subscriber::set_global_default,
    };

    use super::*;

    // Reports each adjacency the entity registers on a channel.
    struct AddPeerSink(UnboundedSender<ClaAddress>);

    #[async_trait]
    impl Sink for AddPeerSink {
        async fn unregister(&self) {}

        async fn dispatch(
            &self,
            _peer_node: Option<&NodeId>,
            _peer_addr: Option<&ClaAddress>,
            _stream: &mut dyn Receiver<Segment>,
        ) -> cla::Result<Acceptance> {
            Ok(Acceptance::Accepted)
        }

        async fn add_peer(&self, cla_addr: ClaAddress, _node_ids: &[NodeId]) -> cla::Result<bool> {
            _ = self.0.send(cla_addr);
            Ok(true)
        }

        async fn remove_peer(&self, _cla_addr: &ClaAddress) -> cla::Result<bool> {
            Ok(true)
        }

        async fn transfer_outcome(
            &self,
            _bundle_id: &Id,
            _outcome: TransferOutcome,
        ) -> cla::Result<()> {
            Ok(())
        }
    }

    fn ipn(node_number: u32) -> NodeId {
        NodeId::Ipn(IpnNodeId {
            allocator_id: 0,
            node_number,
        })
    }

    // A registered entity listening on an ephemeral loopback port, its
    // listen address, and the adjacencies it registers.
    async fn listening_entity() -> (Tcpclv4, SocketAddr, UnboundedReceiver<ClaAddress>) {
        let cla = Tcpclv4::builder()
            .listen("127.0.0.1:0".parse().unwrap())
            .build()
            .unwrap();
        let address = cla.listen_addresses()[0];
        let (tx, rx) = unbounded_channel();
        cla.on_register(Box::new(AddPeerSink(tx)), &[ipn(2)], None)
            .await;
        (cla, address, rx)
    }

    // A TCP relay to `upstream`. It closes the first `dropped` connections
    // after their contact header, a clean FIN the dialler sees as a hangup,
    // and relays later ones until the test drops the relay's end.
    async fn relay(
        upstream: SocketAddr,
        mut dropped: usize,
    ) -> (SocketAddr, UnboundedReceiver<JoinHandle<()>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (tx, rx) = unbounded_channel();
        spawn(async move {
            while let Ok((mut inbound, _)) = listener.accept().await {
                if dropped > 0 {
                    dropped -= 1;
                    let mut header = [0u8; 6];
                    _ = inbound.read_exact(&mut header).await;
                    continue;
                }
                let mut outbound = TcpStream::connect(upstream).await.unwrap();
                _ = tx.send(spawn(async move {
                    _ = copy_bidirectional(&mut inbound, &mut outbound).await;
                }));
            }
        });
        (address, rx)
    }

    async fn next<T>(rx: &mut UnboundedReceiver<T>) -> T {
        // The timeout only bounds a regression; the event follows at once.
        timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("event never arrived")
            .unwrap()
    }

    // The loop also stops when cancelled.
    #[tokio::test]
    async fn static_peer_is_redialled_when_its_session_ends() {
        let (peer, peer_listen, mut peer_adjacencies) = listening_entity().await;
        let (relay_address, mut relayed) = relay(peer_listen, 0).await;

        let cla = Arc::new(Tcpclv4::builder().build().unwrap());
        let (tx, mut adjacencies) = unbounded_channel();
        cla.on_register(Box::new(AddPeerSink(tx)), &[ipn(1)], None)
            .await;

        let cancel = CancellationToken::new();
        let keep_up = spawn({
            let (cla, cancel) = (cla.clone(), cancel.clone());
            let peer = relay_address.to_string();
            async move { Tcpclv4Server::connect_peer(&cla, &peer, Duration::ZERO, cancel).await }
        });

        // The dial completes: the session registers at both ends, the
        // dialler's side last, just before `connect` returns.
        let first = next(&mut relayed).await;
        let first_session = next(&mut peer_adjacencies).await;
        assert_eq!(next(&mut adjacencies).await, ClaAddress::Tcp(relay_address));

        // The link goes away under the established session.
        first.abort();

        let _second = next(&mut relayed).await;
        let second_session = next(&mut peer_adjacencies).await;
        assert_ne!(second_session, first_session);
        assert_eq!(next(&mut adjacencies).await, ClaAddress::Tcp(relay_address));

        cancel.cancel();
        // The timeout only bounds a regression; cancellation is immediate.
        timeout(Duration::from_secs(10), keep_up)
            .await
            .expect("connect_peer ignored cancellation")
            .unwrap();

        cla.on_unregister().await;
        peer.on_unregister().await;
    }

    // A peer that accepts the TCP connection but never answers holds `connect`
    // for up to five contact timeouts.
    #[tokio::test]
    async fn static_peer_dialling_stops_when_cancelled_mid_dial() {
        let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = silent.local_addr().unwrap();
        let cla = Arc::new(
            Tcpclv4::builder()
                .contact_timeout(ContactTimeout::MAX)
                .build()
                .unwrap(),
        );
        let (tx, _rx) = unbounded_channel();
        cla.on_register(Box::new(AddPeerSink(tx)), &[ipn(1)], None)
            .await;

        let cancel = CancellationToken::new();
        let keep_up = spawn({
            let (cla, cancel) = (cla.clone(), cancel.clone());
            async move {
                Tcpclv4Server::connect_peer(&cla, &address.to_string(), Duration::ZERO, cancel)
                    .await
            }
        });

        // The dial is in progress: its contact header has arrived, and the
        // peer will never answer it.
        let (mut dialled, _) = silent.accept().await.unwrap();
        let mut header = [0u8; 6];
        dialled.read_exact(&mut header).await.unwrap();
        assert_eq!(&header[..4], b"dtn!");

        cancel.cancel();
        // The timeout only bounds a regression: correct code returns at
        // once, the regression waits out five 60-second contact timeouts.
        timeout(Duration::from_secs(10), keep_up)
            .await
            .expect("connect_peer waited out a dial after cancellation")
            .unwrap();

        cla.on_unregister().await;
    }

    #[tokio::test]
    async fn static_peer_dialling_stops_once_unregistered() {
        let peer = StdTcpListener::bind("127.0.0.1:0").unwrap();
        peer.set_nonblocking(true).unwrap();
        let peer_listen = peer.local_addr().unwrap();
        let cla = Tcpclv4::builder().build().unwrap();
        let (tx, _rx) = unbounded_channel();
        cla.on_register(Box::new(AddPeerSink(tx)), &[ipn(1)], None)
            .await;
        cla.on_unregister().await;

        // The timeout only bounds a regression; the first dial is refused.
        timeout(
            Duration::from_secs(10),
            Tcpclv4Server::connect_peer(
                &cla,
                &peer_listen.to_string(),
                Duration::ZERO,
                CancellationToken::new(),
            ),
        )
        .await
        .expect("connect_peer kept dialling for an unregistered entity");
        assert_eq!(
            peer.accept().map_err(|e| e.kind()).err(),
            Some(ErrorKind::WouldBlock),
            "an unregistered entity dialled its static peer"
        );
    }

    // Records each event's level and message with the thread that logged it.
    // It is the global subscriber: a thread-scoped one misses events whose
    // callsite another test thread registered while it was being installed.
    #[derive(Default)]
    struct LogCapture(Mutex<Vec<(ThreadId, Level, String)>>);

    impl LogCapture {
        fn installed() -> &'static Arc<LogCapture> {
            static CAPTURE: OnceLock<Arc<LogCapture>> = OnceLock::new();
            CAPTURE.get_or_init(|| {
                let capture = Arc::new(LogCapture::default());
                set_global_default(capture.clone())
                    .expect("no other test installs a global subscriber");
                rebuild_interest_cache();
                capture
            })
        }

        // The lines this thread logged at info or above since the last call.
        fn take(&self) -> Vec<(Level, String)> {
            let thread = current().id();
            let mut lines = self.0.lock().unwrap();
            let (mine, others) = lines.drain(..).partition(|(t, ..)| *t == thread);
            *lines = others;
            mine.into_iter()
                .filter(|(_, level, _)| *level <= Level::INFO)
                .map(|(_, level, message)| (level, message))
                .collect()
        }
    }

    struct MessageVisitor(String);

    // Records the message, then each field as ` name=value`, and an error's
    // causes as ` name.sources=[…]`, as the `fmt` layer does.
    impl Visit for MessageVisitor {
        fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
            if field.name() == "message" {
                self.0.insert_str(0, &format!("{value:?}"));
            } else {
                self.0.push_str(&format!(" {}={value:?}", field.name()));
            }
        }

        fn record_error(&mut self, field: &Field, value: &(dyn Error + 'static)) {
            self.0.push_str(&format!(" {}={value}", field.name()));
            let sources: Vec<String> = successors(value.source(), |&cause| cause.source())
                .map(|cause| cause.to_string())
                .collect();
            if !sources.is_empty() {
                self.0.push_str(&format!(
                    " {}.sources=[{}]",
                    field.name(),
                    sources.join(", ")
                ));
            }
        }
    }

    impl Subscriber for LogCapture {
        fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, _span: &Attributes<'_>) -> SpanId {
            SpanId::from_u64(1)
        }

        fn record(&self, _span: &SpanId, _values: &Record<'_>) {}

        fn record_follows_from(&self, _span: &SpanId, _follows: &SpanId) {}

        fn event(&self, event: &Event<'_>) {
            let mut message = MessageVisitor(String::new());
            event.record(&mut message);
            let line = (current().id(), *event.metadata().level(), message.0);
            self.0.lock().unwrap().push(line);
        }

        fn enter(&self, _span: &SpanId) {}

        fn exit(&self, _span: &SpanId) {}
    }

    // An outage is logged at warn as it starts and at info as it ends, and
    // the redials between go to debug.
    #[tokio::test]
    async fn an_unreachable_static_peer_is_logged_once_per_outage() {
        let logs = LogCapture::installed();
        let (peer, peer_listen, _peer_adjacencies) = listening_entity().await;
        let (relay_address, _relayed) = relay(peer_listen, 3).await;

        let cla = Arc::new(Tcpclv4::builder().build().unwrap());
        let (tx, mut adjacencies) = unbounded_channel();
        cla.on_register(Box::new(AddPeerSink(tx)), &[ipn(1)], None)
            .await;

        let cancel = CancellationToken::new();
        let keep_up = spawn({
            let (cla, cancel) = (cla.clone(), cancel.clone());
            let peer = relay_address.to_string();
            async move { Tcpclv4Server::connect_peer(&cla, &peer, Duration::ZERO, cancel).await }
        });

        // The fourth dial is relayed, and its session registers.
        assert_eq!(next(&mut adjacencies).await, ClaAddress::Tcp(relay_address));
        cancel.cancel();
        // The timeout only bounds a regression; cancellation is immediate.
        timeout(Duration::from_secs(10), keep_up)
            .await
            .expect("connect_peer ignored cancellation")
            .unwrap();

        // The CLA and the listening peer log too, on this thread.
        let peer_host = format!("peer.host={relay_address}");
        let lines: Vec<_> = logs
            .take()
            .into_iter()
            .filter(|(_, message)| message.contains(&peer_host))
            .collect();
        assert_eq!(
            lines,
            [
                (
                    Level::WARN,
                    format!(
                        "peer unreachable peer.host={relay_address} peer.addr=tcp:{relay_address} error=session error error.sources=[transport I/O failed, early eof]"
                    )
                ),
                (
                    Level::INFO,
                    format!(
                        "peer reachable peer.host={relay_address} peer.addr=tcp:{relay_address} peer.dial_failures=3"
                    )
                ),
            ]
        );

        cla.on_unregister().await;
        peer.on_unregister().await;
    }
}
