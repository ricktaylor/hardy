use std::{
    fmt::{self, Display, Formatter},
    net::SocketAddr,
    path::{Path, PathBuf},
    str::FromStr,
    sync::Arc,
    time::Duration,
};

use anyhow::anyhow;
use clap::{ArgGroup, Args};
use hardy_async::TaskPool;
use hardy_bpa::{
    bpa::{Bpa, BpaRegistration as _},
    routing::{RouteAction, StaticRoutingAgent},
};
use hardy_bpv7::{
    eid::{self, Eid, IpnNodeId, NodeId, Service},
    status_report::ReasonCode,
};
use hardy_proto::server::{Config, GrpcServer};
use hardy_tcpclv4::{Tcpclv4, tls::Tls};
use rand::{RngExt, rng};
use thiserror::Error;
use tokio::{
    process::{Child, Command},
    task::yield_now,
    time::sleep,
};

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

/// The reason an argument names no endpoint a bundle can be routed to.
#[derive(Debug, Error)]
pub enum ParseEndpointError {
    /// The argument is not an EID.
    #[error(transparent)]
    Eid(#[from] eid::Error),

    /// The EID names no node, so no route can be built from it.
    #[error("{0} does not name a node")]
    NoNode(Eid),
}

impl FromStr for Endpoint {
    type Err = ParseEndpointError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let eid = s.parse::<Eid>()?;
        let node = eid
            .to_node_id()
            .map_err(|_| ParseEndpointError::NoNode(eid.clone()))?;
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
    endpoint: Endpoint,
    service: Service,
}

impl Source {
    /// A random ipn endpoint, so that two runs against one peer are told
    /// apart by the bundles they are sent.
    pub fn random() -> Self {
        let mut rng = rng();
        let fqnn = IpnNodeId {
            allocator_id: 0,
            node_number: rng.random_range(1..=16383),
        };
        // RFC 9758 §9.3: the Private Use range 0x0100..0x7FFF, clear of 7,
        // which legacy echo services use, and of 128..255, where the
        // well-known echo service number will be; an echo service does not
        // answer a request from an echo service endpoint
        // (draft-ietf-dtn-echo-service §3.3.1).
        let service_number = rng.random_range(0x0100..=0x7FFF);
        Self {
            endpoint: Endpoint {
                eid: Eid::Ipn {
                    fqnn,
                    service_number,
                },
                node: NodeId::Ipn(fqnn),
            },
            service: Service::Ipn(service_number),
        }
    }

    pub fn eid(&self) -> &Eid {
        self.endpoint.eid()
    }

    pub fn node(&self) -> &NodeId {
        self.endpoint.node()
    }

    pub fn service(&self) -> &Service {
        &self.service
    }
}

/// The reason an argument names no endpoint a bundle is sent from.
#[derive(Debug, Error)]
pub enum ParseSourceError {
    /// The argument names no endpoint a bundle can be routed to, so a reply
    /// or a report addressed to it could not come back either.
    #[error(transparent)]
    Endpoint(#[from] ParseEndpointError),

    /// The EID is a node's administrative endpoint, which names no service
    /// to register on and receive at.
    #[error("{0} is a node's administrative endpoint, not one a bundle is sent from")]
    Administrative(Eid),
}

impl FromStr for Source {
    type Err = ParseSourceError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let endpoint = s.parse::<Endpoint>()?;
        let service = endpoint
            .eid()
            .service()
            .ok_or_else(|| ParseSourceError::Administrative(endpoint.eid().clone()))?;
        Ok(Self { endpoint, service })
    }
}

impl Display for Source {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        self.endpoint.fmt(f)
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

/// The reason `--cla` names no convergence layer adapter.
#[derive(Debug, Error, PartialEq, Eq)]
enum ParseClaError {
    /// The value names neither a built-in adapter nor a path to a binary.
    #[error("unknown built-in CLA '{0}': give 'tcpclv4' or a path to an external CLA binary")]
    Unknown(String),
}

impl FromStr for Cla {
    type Err = ParseClaError;

    // A value naming a path is an external binary; anything else is a
    // built-in name, so an unknown one is refused while the command line is
    // still being parsed.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "tcpclv4" => Ok(Self::Tcpclv4),
            path if path.contains('/') || path.contains('\\') => Ok(Self::External(path.into())),
            other => Err(ParseClaError::Unknown(other.to_string())),
        }
    }
}

/// The reason `--cla` and the peer address name no reachable peer.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum TransportError {
    /// A built-in CLA was given no address to dial.
    #[error("No peer address given: the built-in 'tcpclv4' CLA dials one")]
    NoPeer,

    /// An external CLA, which dials peers of its own, was given an address.
    #[error(
        "'{}' dials peers of its own, so it has no use for {peer}: drop the address, or give --cla tcpclv4 to dial it from here",
        .cla.display()
    )]
    UnusedPeer { cla: PathBuf, peer: SocketAddr },
}

/// The convergence layer to attach, with everything it needs to reach the
/// peer.
///
/// Built from `--cla` and the peer argument together, so a built-in adapter
/// always has an address to dial and the code that dials has no absent case
/// to answer for.
#[derive(Clone, Debug)]
pub enum Transport {
    /// The built-in TCPCLv4 adapter, dialling this address.
    Tcpclv4(SocketAddr),
    /// An external CLA binary, which dials peers of its own.
    External(PathBuf),
}

/// The arguments every subcommand that embeds a BPA takes: the convergence
/// layer it reaches its peer through, the route out, and how strictly it
/// reads what comes back.
///
/// Flattened into each subcommand's own arguments, so the pair that decides
/// the transport is declared, and read, in one place.
#[derive(Args, Debug)]
#[command(group(ArgGroup::new("tls_trust").args(["tls_insecure", "tls_ca"])))]
pub struct Options {
    /// CLA to use: the built-in `tcpclv4`, or a path to an external CLA binary
    #[arg(long, default_value = "tcpclv4")]
    cla: Cla,

    // Required by clap only when --cla is absent, which is the usual way of
    // asking for the built-in adapter. The other two ways of getting it
    // wrong — an explicit `--cla tcpclv4` with no peer, and a peer given to
    // an external CLA that dials its own — are refused by `transport`,
    // because clap's `required_if_eq` does not fire for a defaulted value
    // and a matched `required_unless_present` overrides it.
    /// Peer address (ip:port) for built-in CLAs
    #[arg(required_unless_present = "cla")]
    peer: Option<SocketAddr>,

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

    /// Certificate (PEM) presented when the peer requests client
    /// authentication (TCPCLv4 only)
    ///
    /// Needs --tls-key, and --tls-ca or --tls-insecure: without TLS there
    /// is no handshake to present it in.
    #[arg(
        long = "tls-cert",
        value_name = "FILE",
        requires = "tls_key",
        requires = "tls_trust"
    )]
    tls_cert: Option<PathBuf>,

    /// Private key (PEM: PKCS#8, PKCS#1 or SEC1) of --tls-cert (TCPCLv4 only)
    #[arg(long = "tls-key", value_name = "FILE", requires = "tls_cert")]
    tls_key: Option<PathBuf>,

    /// Next hop to route the destination through
    /// [default: the destination's own node]
    ///
    /// A route is installed for the destination alone, so beyond the first
    /// hop a reply or a status report needs the network to route back to
    /// this command's node id: give -S a node id the peer knows the way to.
    #[arg(long, value_name = "NODE")]
    via: Option<NodeId>,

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
    /// The convergence layer these arguments name, or the reason they name
    /// none.
    ///
    /// Called before the runtime is built, so arguments that do not describe
    /// a reachable peer cost nothing but the message.
    pub fn transport(&self) -> Result<Transport, TransportError> {
        match (&self.cla, self.peer) {
            (Cla::Tcpclv4, Some(peer)) => Ok(Transport::Tcpclv4(peer)),
            (Cla::Tcpclv4, None) => Err(TransportError::NoPeer),
            (Cla::External(path), None) => Ok(Transport::External(path.clone())),
            (Cla::External(path), Some(peer)) => Err(TransportError::UnusedPeer {
                cla: path.clone(),
                peer,
            }),
        }
    }

    /// The next hop `destination` is routed through, when it is not the
    /// destination's own node.
    pub fn via(&self) -> Option<&NodeId> {
        self.via.as_ref()
    }

    /// Builds a BPA as `node`, attaches `transport`, and routes
    /// `destination` through `--via`.
    ///
    /// Returns once the peer is reachable and the route is in the RIB, so a
    /// bundle sent next has somewhere to go.
    pub async fn start(
        &self,
        node: &NodeId,
        transport: &Transport,
        destination: &Endpoint,
    ) -> anyhow::Result<Node> {
        let node_ids = [node.clone()]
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
        match self.connect(&bpa, &tasks, transport, destination).await {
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

    /// Attaches `transport` and routes `destination` through its next hop.
    async fn connect(
        &self,
        bpa: &Arc<Bpa>,
        tasks: &TaskPool,
        transport: &Transport,
        destination: &Endpoint,
    ) -> anyhow::Result<Option<Child>> {
        let child = match transport {
            Transport::Tcpclv4(peer) => {
                self.dial(bpa, *peer).await?;
                None
            }
            Transport::External(path) => Some(self.spawn_cla(bpa, tasks, path).await?),
        };

        // An endpoint routed through its own node has nothing to resolve: the
        // adjacency the CLA registers for the peer already reaches it.
        let via = self.via.as_ref().unwrap_or(destination.node());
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

    // The command only dials, so the CLA never claims the registered
    // listening port.
    fn tcpclv4(&self) -> Result<Tcpclv4, hardy_tcpclv4::Error> {
        let mut builder = Tcpclv4::builder();

        // --tls-insecure and --tls-ca conflict at parsing, and --tls-cert
        // needs one of them.
        let tls = if self.tls_insecure {
            Some(Tls::builder().dangerous().insecure_skip_verify())
        } else {
            self.tls_ca
                .as_ref()
                .map(|ca_certs| Tls::builder().ca_certs(ca_certs.clone()))
        };
        if let Some(mut tls) = tls {
            if let (Some(cert_file), Some(key_file)) = (&self.tls_cert, &self.tls_key) {
                tls = tls.identity(cert_file.clone(), key_file.clone());
            }
            builder = builder.tls(tls.required(true));
        }
        builder.build()
    }

    async fn dial(&self, bpa: &Bpa, peer: SocketAddr) -> anyhow::Result<()> {
        let cla = Arc::new(
            self.tcpclv4()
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

        // Let the server task reach its accept loop before the child starts.
        // The child's gRPC client retries, so this only shortens its first
        // connection; the startup window below covers the rest.
        yield_now().await;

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
            () = sleep(EXTERNAL_CLA_STARTUP) => {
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
    pub async fn shutdown(self) {
        self.bpa.shutdown().await;

        // An external CLA holds a gRPC stream open and the server waits for
        // its connections to close, so the process goes first.
        if let Some(mut child) = self.child {
            _ = child.kill().await;
        }
        self.tasks.shutdown().await;
    }
}

#[cfg(test)]
mod tests {
    use clap::{Parser, error::ErrorKind};
    use hardy_tcpclv4::{self, tls};

    use super::{
        Cla, Eid, Endpoint, NodeId, Options, ParseClaError, ParseEndpointError, ParseSourceError,
        Path, Service, Source, Transport, TransportError,
    };

    // The arguments of a subcommand that embeds a BPA, reduced to the ones
    // the convergence layer is chosen from.
    #[derive(Parser, Debug)]
    struct Args {
        #[command(flatten)]
        node: Options,
    }

    // RFC 9758 §9.3: the service number comes from the Private Use range
    // 0x0100..0x7FFF, clear of 7 and of 128..255.
    #[test]
    fn random_source_service_number_is_private_use() {
        for _ in 0..100 {
            let Service::Ipn(service_number) = Source::random().service else {
                panic!("an ipn service");
            };
            assert!(
                (0x0100..=0x7FFF).contains(&service_number),
                "{service_number}"
            );
        }
    }

    fn transport(args: &[&str]) -> Result<Transport, TransportError> {
        Args::try_parse_from(["bp"].iter().chain(args))
            .expect("the arguments parse")
            .node
            .transport()
    }

    fn node_id(eid: &str) -> NodeId {
        eid.parse::<Eid>().unwrap().to_node_id().unwrap()
    }

    // The built-in adapter dials the peer the command line gives it, and
    // says so rather than failing to connect when it is given none.
    #[test]
    fn the_built_in_cla_needs_a_peer_to_dial() {
        let peer = "127.0.0.1:4556".parse().unwrap();
        assert!(matches!(
            transport(&["127.0.0.1:4556"]),
            Ok(Transport::Tcpclv4(dialled)) if dialled == peer
        ));
        assert_eq!(
            transport(&["--cla", "tcpclv4"]).unwrap_err(),
            TransportError::NoPeer
        );
    }

    // An external CLA dials peers of its own, so an address given to one is
    // refused rather than silently unused.
    #[test]
    fn an_external_cla_has_no_use_for_a_peer() {
        assert!(matches!(
            transport(&["--cla", "./cla"]),
            Ok(Transport::External(path)) if path == Path::new("./cla")
        ));
        assert_eq!(
            transport(&["--cla", "./cla", "127.0.0.1:4556"]).unwrap_err(),
            TransportError::UnusedPeer {
                cla: Path::new("./cla").to_path_buf(),
                peer: "127.0.0.1:4556".parse().unwrap(),
            }
        );
    }

    fn parse_error(args: &[&str]) -> ErrorKind {
        Args::try_parse_from(["bp"].iter().chain(args))
            .expect_err("the arguments are refused")
            .kind()
    }

    // A client certificate is presented only in a TLS handshake, so one
    // given without --tls-ca or --tls-insecure is refused rather than
    // silently unused, and a certificate is never given without its key.
    #[test]
    fn a_client_certificate_needs_its_key_and_tls() {
        let peer = "127.0.0.1:4556";
        for trust in [&["--tls-ca", "ca"][..], &["--tls-insecure"]] {
            let identity = ["--tls-cert", "c", "--tls-key", "k"];
            let options = Args::try_parse_from(["bp", peer].iter().chain(trust).chain(&identity))
                .expect("a certificate, its key and a trust policy parse")
                .node;
            assert_eq!(options.tls_cert.as_deref(), Some(Path::new("c")));
            assert_eq!(options.tls_key.as_deref(), Some(Path::new("k")));
        }
        assert_eq!(
            parse_error(&[peer, "--tls-cert", "c", "--tls-key", "k"]),
            ErrorKind::MissingRequiredArgument
        );
        assert_eq!(
            parse_error(&[peer, "--tls-ca", "ca", "--tls-cert", "c"]),
            ErrorKind::MissingRequiredArgument
        );
        assert_eq!(
            parse_error(&[peer, "--tls-ca", "ca", "--tls-key", "k"]),
            ErrorKind::MissingRequiredArgument
        );
    }

    // The certificate given with --tls-cert is the identity the CLA loads,
    // so a missing file fails the build with its path.
    #[test]
    fn the_client_certificate_reaches_the_cla() {
        let cert_file = "no-such-directory/client.crt";
        let options = Args::try_parse_from([
            "bp",
            "127.0.0.1:4556",
            "--tls-insecure",
            "--tls-cert",
            cert_file,
            "--tls-key",
            "k",
        ])
        .expect("a certificate, its key and a trust policy parse")
        .node;
        assert!(matches!(
            options.tcpclv4(),
            Err(hardy_tcpclv4::Error::Tls(tls::Error::LoadCertificate { path, .. })) if path == Path::new(cert_file)
        ));
    }

    // A built-in CLA is named, never guessed, so a misspelt name is not
    // taken for the path of a binary that does not exist.
    #[test]
    fn an_unknown_built_in_cla_is_refused() {
        assert!(matches!("tcpclv4".parse(), Ok(Cla::Tcpclv4)));
        assert!(matches!("./cla".parse(), Ok(Cla::External(path)) if path == Path::new("./cla")));
        assert_eq!(
            "tcpcl".parse::<Cla>().unwrap_err(),
            ParseClaError::Unknown("tcpcl".to_string())
        );
        assert_eq!(
            ParseClaError::Unknown("tcpcl".to_string()).to_string(),
            "unknown built-in CLA 'tcpcl': give 'tcpclv4' or a path to an external CLA binary"
        );
    }

    // A bundle is sent from a service, so a node's administrative endpoint
    // is refused: a reply or a report addressed to it reaches an endpoint
    // the command is not registered on.
    #[test]
    fn a_source_names_a_service_of_a_node() {
        let source = "ipn:1.5".parse::<Source>().unwrap();
        assert_eq!(source.node(), &node_id("ipn:1.0"));
        assert_eq!(source.service(), &Service::Ipn(5));
        assert!(matches!(
            "ipn:1.0".parse::<Source>(),
            Err(ParseSourceError::Administrative(eid)) if eid == "ipn:1.0".parse().unwrap()
        ));
        assert_eq!(
            "ipn:1.0".parse::<Source>().unwrap_err().to_string(),
            "ipn:1.0 is a node's administrative endpoint, not one a bundle is sent from"
        );
    }

    // A destination carries the node a route is built from, so an EID
    // naming none is refused while the command line is parsed.
    #[test]
    fn a_destination_names_a_node() {
        let destination = "ipn:2.7".parse::<Endpoint>().unwrap();
        assert_eq!(destination.eid(), &"ipn:2.7".parse::<Eid>().unwrap());
        assert_eq!(destination.node(), &node_id("ipn:2.0"));
        assert!(matches!(
            "dtn:none".parse::<Endpoint>(),
            Err(ParseEndpointError::NoNode(eid)) if eid == Eid::Null
        ));
        assert_eq!(
            "dtn:none".parse::<Endpoint>().unwrap_err().to_string(),
            "dtn:none does not name a node"
        );
    }

    // An argument that is no EID at all carries the EID parser's own
    // complaint, which says more about the text than this crate can.
    #[test]
    fn an_endpoint_that_is_no_eid_is_refused() {
        assert!(matches!(
            "not-an-eid".parse::<Endpoint>(),
            Err(ParseEndpointError::Eid(_))
        ));
    }
}
