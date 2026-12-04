use std::{
    fmt::{self, Display, Formatter},
    net::SocketAddr,
    path::{Path, PathBuf},
    str::FromStr,
    sync::Arc,
    time::Duration,
};

use anyhow::anyhow;
use clap::Args;
use hardy_async::TaskPool;
use hardy_bpa::{
    bpa::{Bpa, BpaRegistration as _},
    routing::{RouteAction, StaticRoutingAgent},
};
use hardy_bpv7::{
    eid::{Eid, IpnNodeId, NodeId, Service},
    status_report::ReasonCode,
};
use hardy_proto::server::{Config, GrpcServer};
use hardy_tcpclv4::{Tcpclv4, tls::Tls};
use rand::RngExt;
use tokio::process::{Child, Command};

// How long an external CLA is given to register over gRPC and declare its
// peers before the first bundle is sent.
const EXTERNAL_CLA_STARTUP: Duration = Duration::from_secs(2);

/// An EID that names a node, so a bundle addressed to it can be routed.
///
/// Parsed from the command line, so every endpoint the BPA is given carries
/// the node id a route is built from.
#[derive(Clone, Debug)]
pub struct Endpoint {
    eid: Eid,
    node: NodeId,
}

impl Endpoint {
    pub fn eid(&self) -> &Eid {
        &self.eid
    }

    pub fn node(&self) -> &NodeId {
        &self.node
    }
}

impl FromStr for Endpoint {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let eid = s.parse::<Eid>().map_err(|e| e.to_string())?;
        let node = eid
            .to_node_id()
            .map_err(|_| format!("{eid} does not name a node"))?;
        Ok(Self { eid, node })
    }
}

impl Display for Endpoint {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        self.eid.fmt(f)
    }
}

/// The EID a bundle is sent from: a service of a node.
///
/// Parsed from the command line, so the node the BPA runs as and the
/// service the command registers on are both settled before it starts.
#[derive(Clone, Debug)]
pub struct Source {
    eid: Eid,
    node: NodeId,
    service: Service,
}

impl Source {
    /// A random ipn endpoint, so that two runs against one peer are told
    /// apart by the bundles they are sent.
    pub fn random() -> Self {
        let mut rng = rand::rng();
        let fqnn = IpnNodeId {
            allocator_id: 0,
            node_number: rng.random_range(1..=16383),
        };
        let service_number = rng.random_range(1..=127);
        Self {
            eid: Eid::Ipn {
                fqnn,
                service_number,
            },
            node: NodeId::Ipn(fqnn),
            service: Service::Ipn(service_number),
        }
    }

    pub fn eid(&self) -> &Eid {
        &self.eid
    }

    pub fn node(&self) -> &NodeId {
        &self.node
    }

    pub fn service(&self) -> &Service {
        &self.service
    }
}

impl FromStr for Source {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let eid = s.parse::<Eid>().map_err(|e| e.to_string())?;
        let node = eid
            .to_node_id()
            .map_err(|_| format!("{eid} does not name a node"))?;
        let service = eid.service().ok_or_else(|| {
            format!("{eid} is a node's administrative endpoint, not one a bundle is sent from")
        })?;
        Ok(Self { eid, node, service })
    }
}

impl Display for Source {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        self.eid.fmt(f)
    }
}

/// The convergence layer adapter the embedded BPA runs.
#[derive(Clone, Debug)]
enum Cla {
    /// The built-in TCPCLv4 adapter, dialling the peer directly.
    Tcpclv4,
    /// An external CLA binary, run as a child process and registering over
    /// gRPC.
    External(PathBuf),
}

impl FromStr for Cla {
    type Err = String;

    // A value naming a path is an external binary; anything else is a
    // built-in name, so an unknown one is refused while the command line is
    // still being parsed.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "tcpclv4" => Ok(Self::Tcpclv4),
            path if path.contains('/') || path.contains('\\') => Ok(Self::External(path.into())),
            other => Err(format!(
                "unknown built-in CLA '{other}': give 'tcpclv4' or a path to an external CLA binary"
            )),
        }
    }
}

/// The convergence layer the embedded BPA reaches its peer through.
///
/// Flattened into the arguments of every subcommand that embeds a BPA.
#[derive(Args, Debug)]
pub struct Options {
    /// CLA to use: the built-in `tcpclv4`, or a path to an external CLA binary
    #[arg(long, default_value = "tcpclv4")]
    cla: Cla,

    /// Arguments for the external CLA binary, split on whitespace
    #[arg(long = "cla-args", allow_hyphen_values = true)]
    cla_args: Option<String>,

    /// gRPC listen address for external CLA registration (use with --cla /path/to/binary)
    #[arg(long = "grpc-listen", default_value = "[::1]:50051")]
    grpc_listen: SocketAddr,

    /// Accept self-signed TLS certificates (TCPCLv4 only)
    #[arg(long = "tls-insecure", conflicts_with = "tls_ca")]
    tls_insecure: bool,

    /// CA certificate directory for TLS (TCPCLv4 only)
    #[arg(long = "tls-ca")]
    tls_ca: Option<PathBuf>,

    /// Relax RFC 9171 ingress validity checks on received bundles.
    ///
    /// Accepts bundles whose primary block has no CRC/BIB, and bundles with
    /// an unclocked creation timestamp and no Bundle Age block. bp is a
    /// diagnostic client, so it has to accept bundles from peers that do not
    /// meet every RFC 9171 ingress policy — notably dtn7-rs's dtnecho2,
    /// which reflects bundles without a primary-block CRC.
    #[arg(long)]
    lax_rfc9171: bool,
}

impl Options {
    /// Builds a BPA as `node_id`, attaches the convergence layer to `peer`,
    /// and routes `destination` through `via`.
    ///
    /// Returns once the peer is reachable and the route is in the RIB, so a
    /// bundle sent next has somewhere to go.
    pub async fn start(
        &self,
        node_id: NodeId,
        peer: Option<SocketAddr>,
        destination: &Endpoint,
        via: &NodeId,
    ) -> anyhow::Result<Node> {
        let node_ids = [node_id]
            .as_slice()
            .try_into()
            .expect("a single node id is a valid set");

        let bpa = Arc::new(
            Bpa::builder()
                .status_reports(true)
                .node_ids(node_ids)
                .primary_block_integrity(!self.lax_rfc9171)
                .bundle_age_required(!self.lax_rfc9171)
                .build()
                .await
                .map_err(|e| anyhow!("Failed to build BPA: {e}"))?,
        );

        // The command has no store of its own to hold a bundle in until a
        // route appears, so anything unroutable is deleted at once.
        bpa.register_routing_agent(
            "catch-all".to_string(),
            Arc::new(StaticRoutingAgent::new(&[(
                "*:**".parse().expect("the catch-all pattern parses"),
                RouteAction::Drop(Some(ReasonCode::NoKnownRouteToDestinationFromHere)),
                1000,
            )])),
        )
        .await
        .map_err(|e| anyhow!("Failed to register the catch-all route: {e}"))?;

        bpa.start(false).await;

        let tasks = TaskPool::new();
        match self.connect(&bpa, &tasks, peer, destination, via).await {
            Ok(child) => Ok(Node { bpa, tasks, child }),
            Err(e) => {
                // The BPA is running by the time the convergence layer is
                // attached, and dropping it cannot await its shutdown.
                bpa.shutdown().await;
                tasks.shutdown().await;
                Err(e)
            }
        }
    }

    /// Attaches the convergence layer to `peer` and routes `destination`
    /// through `via`.
    async fn connect(
        &self,
        bpa: &Arc<Bpa>,
        tasks: &TaskPool,
        peer: Option<SocketAddr>,
        destination: &Endpoint,
        via: &NodeId,
    ) -> anyhow::Result<Option<Child>> {
        let child = match &self.cla {
            Cla::Tcpclv4 => {
                self.dial(bpa, peer).await?;
                None
            }
            Cla::External(path) => Some(self.spawn_cla(bpa, tasks, path).await?),
        };

        // An endpoint routed through its own node has nothing to resolve: the
        // adjacency the CLA registers for the peer already reaches it.
        if destination.eid() != &Eid::from(via.clone()) {
            bpa.register_routing_agent(
                "destination".to_string(),
                Arc::new(StaticRoutingAgent::new(&[(
                    destination.eid().clone().into(),
                    RouteAction::Via(via.clone().into()),
                    1,
                )])),
            )
            .await
            .map_err(|e| anyhow!("Failed to route {destination}: {e}"))?;
        }

        Ok(child)
    }

    async fn dial(&self, bpa: &Bpa, peer: Option<SocketAddr>) -> anyhow::Result<()> {
        let peer =
            peer.ok_or_else(|| anyhow!("No peer address given: the built-in CLA dials one"))?;

        // The command only dials, so it never claims the registered listening
        // port.
        let mut builder = Tcpclv4::builder();

        // TLS is required as soon as --tls-insecure or --tls-ca asks for it;
        // the two flags conflict at argument parsing, so at most one is set.
        // Directory problems surface from build() with pathful messages.
        if self.tls_insecure {
            builder = builder.tls(
                Tls::builder()
                    .dangerous()
                    .insecure_skip_verify()
                    .required(true),
            );
        } else if let Some(ca_certs) = &self.tls_ca {
            builder = builder.tls(Tls::builder().ca_certs(ca_certs.clone()).required(true));
        }

        let cla = Arc::new(
            builder
                .build()
                .map_err(|e| anyhow!("Failed to create CLA 'tcpclv4': {e}"))?,
        );

        bpa.register_cla("tcpclv4".to_string(), cla.clone(), None, cla.cla_init())
            .await
            .map_err(|e| anyhow!("Failed to start CLA 'tcpclv4': {e}"))?;

        // Tcpclv4::connect returns once the session is registered, so the
        // peer adjacency is in the RIB by the time this does.
        cla.connect(&peer)
            .await
            .map_err(|e| anyhow!("Failed to connect to {peer}: {e}"))
    }

    async fn spawn_cla(
        &self,
        bpa: &Arc<Bpa>,
        tasks: &TaskPool,
        path: &Path,
    ) -> anyhow::Result<Child> {
        let config = Config {
            address: self.grpc_listen,
            services: vec!["cla".to_string()],
        };
        let server = GrpcServer::new(&config, bpa.clone())
            .map_err(|e| anyhow!("Failed to create gRPC server: {e}"))?;
        let cancel = tasks.cancel_token().clone();
        hardy_async::spawn!(tasks, "grpc_server", async move {
            if let Err(e) = server.serve(cancel).await {
                tracing::error!("gRPC server failed: {e}");
            }
        });

        // Yield to let the gRPC server task bind and start listening.
        tokio::task::yield_now().await;

        let mut command = Command::new(path);
        if let Some(args) = &self.cla_args {
            command.args(args.split_whitespace());
        }

        // Every path out of the command drops the handle, and only the ones
        // reaching shutdown kill the child first, so the child's life is tied
        // to the handle's rather than to the paths that remember it.
        let mut child = command
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| anyhow!("Failed to start CLA process '{}': {e}", path.display()))?;

        // The CLA registers over gRPC and its add_peer creates the forward
        // entries, both after the process starts, so there is nothing to
        // observe yet and the registration is given a fixed moment instead.
        // TODO: Replace with proper RoutingAgent notification API when
        // available.
        tokio::select! {
            status = child.wait() => {
                return Err(anyhow!("CLA process exited unexpectedly: {}", status?));
            }
            () = tokio::time::sleep(EXTERNAL_CLA_STARTUP) => {
                tracing::info!("External CLA started");
            }
        }

        Ok(child)
    }
}

/// The BPA embedded in the command, connected to its peer.
pub struct Node {
    bpa: Arc<Bpa>,
    tasks: TaskPool,
    child: Option<Child>,
}

impl Node {
    pub fn bpa(&self) -> &Bpa {
        &self.bpa
    }

    /// Shuts the BPA down, then the convergence layer behind it.
    pub async fn shutdown(mut self) {
        self.bpa.shutdown().await;

        // An external CLA holds a gRPC stream open and the server waits for
        // its connections to close, so the process goes first.
        if let Some(mut child) = self.child.take() {
            _ = child.kill().await;
        }
        self.tasks.shutdown().await;
    }
}
