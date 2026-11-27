//! `bp send` against an in-process `hardy-bpa` node it dials over TCPCLv4.
//! The peer is node 2, listening on a kernel-assigned port, with no route
//! onward: anything it cannot deliver locally it drops with reason 6.

use std::{
    net::SocketAddr,
    process::Stdio,
    sync::{Arc, OnceLock},
    time::Duration,
};

use hardy_bpa::{
    async_trait,
    bpa::Bpa,
    node_ids::NodeIds,
    registration::BpaRegistration as _,
    routing::{RouteAction, StaticRoutingAgent},
    services::{self, Application, ApplicationSink, StatusNotify},
    stream::{Receiver, Segment, buffer_stream},
};
use hardy_bpv7::{
    bundle::Id,
    eid::{Eid, IpnNodeId, NodeId, Service},
    status_report::ReasonCode,
};
use hardy_tcpclv4::Tcpclv4;
use time::OffsetDateTime;
use tokio::{io::AsyncWriteExt as _, process::Command};

// The peer `bp send` dials: node 2, with a catch-all drop so that a bundle
// it cannot deliver to a service of its own is deleted with reason 6.
struct Peer {
    bpa: Arc<Bpa>,
    address: SocketAddr,
}

impl Peer {
    async fn start() -> Self {
        let node_ids = NodeIds::try_from(
            [NodeId::Ipn(IpnNodeId {
                allocator_id: 0,
                node_number: 2,
            })]
            .as_slice(),
        )
        .unwrap();
        let bpa = Arc::new(
            Bpa::builder()
                .node_ids(node_ids)
                .status_reports(true)
                .build()
                .await
                .unwrap(),
        );
        bpa.register_routing_agent(
            "catch-all".to_string(),
            Arc::new(StaticRoutingAgent::new(&[(
                "*:**".parse().unwrap(),
                RouteAction::Drop(Some(ReasonCode::NoKnownRouteToDestinationFromHere)),
                1000,
            )])),
        )
        .await
        .unwrap();
        bpa.start(false).await;

        let cla = Arc::new(
            Tcpclv4::builder()
                .listen("127.0.0.1:0".parse().unwrap())
                .build()
                .unwrap(),
        );
        bpa.register_cla("tcpclv4".to_string(), cla.clone(), None, cla.cla_init())
            .await
            .unwrap();
        let address = cla.listen_addresses()[0];

        Self { bpa, address }
    }

    async fn serve(&self, application: Arc<dyn Application>) {
        self.bpa
            .register_application(Service::Ipn(7), application)
            .await
            .unwrap();
    }

    async fn send(&self, options: &[&str], destination: &str) -> Output {
        self.run(options, destination, None).await
    }

    async fn send_reading_stdin(
        &self,
        options: &[&str],
        destination: &str,
        stdin: &[u8],
    ) -> Output {
        self.run(options, destination, Some(stdin)).await
    }

    // `bp send [OPTIONS] DESTINATION [PEER]`. The source EID is pinned so
    // that the output is exact and two runs of the suite never pick the same
    // random node number as the peer.
    async fn run(&self, options: &[&str], destination: &str, stdin: Option<&[u8]>) -> Output {
        let peer = self.address.to_string();
        let mut child = Command::new(env!("CARGO_BIN_EXE_bp"))
            .args(["send", "-S", "ipn:1.5"])
            .args(options)
            .args([destination, &peer])
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        if let Some(payload) = stdin {
            // The handle is dropped here, closing the pipe the command reads
            // to its end.
            child
                .stdin
                .take()
                .unwrap()
                .write_all(payload)
                .await
                .unwrap();
        }
        let output = child.wait_with_output().await.unwrap();
        Output {
            code: output.status.code(),
            stdout: String::from_utf8(output.stdout).unwrap(),
            stderr: String::from_utf8(output.stderr).unwrap(),
        }
    }

    async fn stop(self) {
        self.bpa.shutdown().await;
    }
}

// What one run of the command left behind. The exit status is an option
// because a signal leaves none, which is a failure worth reading in the
// assertion rather than a panic in the harness.
struct Output {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

// The service `bp send` addresses at the peer. An echo returns every
// delivered payload to its source; a silent destination accepts the
// delivery and sends nothing back, leaving the delivery report as the only
// event that can end the wait.
struct Destination {
    echo: bool,
    sink: OnceLock<Box<dyn ApplicationSink>>,
}

impl Destination {
    fn echo() -> Arc<Self> {
        Arc::new(Self {
            echo: true,
            sink: OnceLock::new(),
        })
    }

    fn silent() -> Arc<Self> {
        Arc::new(Self {
            echo: false,
            sink: OnceLock::new(),
        })
    }
}

#[async_trait]
impl Application for Destination {
    // Dropping the sink unregisters the service, so it is held for the life
    // of the application.
    async fn on_register(&self, _source: &Eid, sink: Box<dyn ApplicationSink>) {
        self.sink.set(sink).ok().unwrap();
    }

    async fn on_unregister(&self, _endpoint: &Eid) {}

    async fn on_deliver(
        &self,
        _endpoint: &Eid,
        bundle_id: &Id,
        _expiry: OffsetDateTime,
        _ack_requested: bool,
        total_len: u64,
        stream: &mut dyn Receiver<Segment>,
    ) -> services::Result<()> {
        let payload = buffer_stream(stream, total_len).await?;
        if self.echo {
            self.sink
                .get()
                .unwrap()
                .send(
                    bundle_id.source.clone(),
                    payload,
                    Duration::from_secs(60),
                    None,
                )
                .await?;
        }
        Ok(())
    }

    async fn on_status_notify(
        &self,
        _bundle_id: &Id,
        _from: &Eid,
        _kind: StatusNotify,
        _reason: ReasonCode,
        _timestamp: Option<OffsetDateTime>,
    ) {
    }
}

fn has_line(stdout: &str, prefix: &str, suffix: &str) -> bool {
    stdout
        .lines()
        .any(|line| line.starts_with(prefix) && line.ends_with(suffix))
}

fn has_exact_line(stdout: &str, expected: &str) -> bool {
    stdout.lines().any(|line| line == expected)
}

// RFC 9171 §5.4.2 and §5.10: the hop with no route deletes the bundle and
// reports the deletion with reason 6 to the report-to endpoint, the sender.
// The command exits on that report; the 30 s wait only bounds a regression.
#[tokio::test(flavor = "multi_thread")]
async fn a_deletion_at_the_next_hop_is_reported() {
    let peer = Peer::start().await;
    let Output { code, stdout, .. } = peer
        .send(
            &[
                "--via", "ipn:2.0", "--report", "deleted", "--wait", "30s", "-p", "hello",
            ],
            "ipn:3.0",
        )
        .await;
    peer.stop().await;

    assert_eq!(code, Some(1), "{stdout}");
    assert!(
        has_line(
            &stdout,
            "Deleted at ipn:2.0 after ",
            ": NoKnownRouteToDestinationFromHere"
        ),
        "{stdout}"
    );
    // Only deletion was asked for, so the hop that received and forwarded
    // the bundle reports neither.
    assert!(!has_line(&stdout, "Received at ", ""), "{stdout}");
    assert!(!has_line(&stdout, "Forwarded at ", ""), "{stdout}");
}

// RFC 9171 §6.1.1 carries one reason code for the whole status report, and
// Table 1 lists reasons a bundle was deleted, so the reception the deleting
// hop asserts in the same record is reported without it. Each line ends in
// the reporting node's own status time, which §6.1.1 puts in the report when
// the bundle asks for it.
#[tokio::test(flavor = "multi_thread")]
async fn only_the_deletion_carries_the_reason() {
    let peer = Peer::start().await;
    let Output { code, stdout, .. } = peer
        .send(
            &[
                "--via", "ipn:2.0", "--report", "received", "--report", "deleted", "--wait", "30s",
                "-p", "hello",
            ],
            "ipn:3.0",
        )
        .await;
    peer.stop().await;

    assert_eq!(code, Some(1), "{stdout}");
    assert!(
        has_line(&stdout, "Received at ipn:2.0 after ", ")"),
        "{stdout}"
    );
    assert!(
        !has_line(
            &stdout,
            "Received at ",
            ": NoKnownRouteToDestinationFromHere"
        ),
        "{stdout}"
    );
    assert!(
        has_line(
            &stdout,
            "Deleted at ipn:2.0 after ",
            "): NoKnownRouteToDestinationFromHere"
        ),
        "{stdout}"
    );
}

// The command exits on the delivery report for the bundle it sent. The
// destination sends nothing back, so the report is the only event that can
// end the wait; the 30 s wait only bounds a regression.
#[tokio::test(flavor = "multi_thread")]
async fn a_delivery_at_the_destination_is_reported() {
    let peer = Peer::start().await;
    peer.serve(Destination::silent()).await;
    let Output { code, stdout, .. } = peer
        .send(
            &["--report", "delivered", "--wait", "30s", "-p", "hello"],
            "ipn:2.7",
        )
        .await;
    peer.stop().await;

    assert_eq!(code, Some(0), "{stdout}");
    // --report asks for the status time too, so the line ends in the
    // reporting node's own clock reading.
    assert!(
        has_line(&stdout, "Delivered at ipn:2.0 after ", ")"),
        "{stdout}"
    );
}

// A wait asked for without any report ends on a bundle delivered to the
// command, which is how a request and its response read. No report is
// requested, so the reply is the only event that can end the wait; the 30 s
// wait only bounds a regression.
#[tokio::test(flavor = "multi_thread")]
async fn a_reply_ends_a_wait_asked_for_without_reports() {
    let peer = Peer::start().await;
    peer.serve(Destination::echo()).await;
    let Output { code, stdout, .. } = peer
        .send(&["--wait", "30s", "-p", "hello"], "ipn:2.7")
        .await;
    peer.stop().await;

    assert_eq!(code, Some(0), "{stdout}");
    assert!(
        has_line(&stdout, "Reply from ipn:2.7: 5 bytes ", ""),
        "{stdout}"
    );
    assert!(has_exact_line(&stdout, "  hello"), "{stdout}");
}

// Without --report nothing is awaited: the command returns as soon as the
// BPA accepts the bundle, with the send line as its only output.
#[tokio::test(flavor = "multi_thread")]
async fn without_reports_the_send_returns_at_once() {
    let peer = Peer::start().await;
    let Output { code, stdout, .. } = peer
        .send(&["--via", "ipn:2.0", "-p", "hello"], "ipn:3.0")
        .await;
    peer.stop().await;

    assert_eq!(code, Some(0), "{stdout}");
    assert_eq!(stdout.lines().count(), 1, "{stdout}");
    assert!(
        has_line(
            &stdout,
            "Sent [ipn:1.5 @ ",
            "]: 5 bytes from ipn:1.5 to ipn:3.0, lifetime 1h"
        ),
        "{stdout}"
    );
}

// A destination with no route and no next hop is dropped at the originate
// door by the catch-all route, before any hop can report it. That is this
// node's own verdict rather than the peer's, so it exits 2 and not the 1 a
// peer's deletion gives.
#[tokio::test(flavor = "multi_thread")]
async fn an_unroutable_destination_is_dropped_at_the_door() {
    let peer = Peer::start().await;
    let Output {
        code,
        stdout,
        stderr,
    } = peer.send(&["-p", "hello"], "ipn:3.0").await;
    peer.stop().await;

    assert_eq!(code, Some(2), "{stdout}");
    assert_eq!(stdout, "Dropped: NoKnownRouteToDestinationFromHere\n");
    // The usual cause is a destination only the catch-all route matched, so
    // the news comes with the argument that settles it.
    assert_eq!(
        stderr,
        "The bundle never left this node. Give --via to route it through the peer.\n"
    );
}

// `--file -` reads the payload from standard input rather than the command
// line. The echo reflects it, so the bytes are checked as they come back;
// the 30 s wait only bounds a regression.
#[tokio::test(flavor = "multi_thread")]
async fn the_payload_is_read_from_standard_input() {
    let peer = Peer::start().await;
    peer.serve(Destination::echo()).await;
    let Output { code, stdout, .. } = peer
        .send_reading_stdin(&["--file", "-", "--wait", "30s"], "ipn:2.7", b"from stdin")
        .await;
    peer.stop().await;

    assert_eq!(code, Some(0), "{stdout}");
    assert!(
        has_line(
            &stdout,
            "Sent [ipn:1.5 @ ",
            "]: 10 bytes from ipn:1.5 to ipn:2.7, lifetime 1h"
        ),
        "{stdout}"
    );
    assert!(has_exact_line(&stdout, "  from stdin"), "{stdout}");
}

// A wait that expires leaves the exit status at 0: the bundle was accepted
// and its fate is simply not yet known. The destination sends nothing back
// and no report is asked for, so nothing can end the wait early.
//
// The wait is one real second: the command is a child process, so its clock
// is its own and cannot be paused from here.
#[tokio::test(flavor = "multi_thread")]
async fn a_wait_that_expires_still_succeeds() {
    let peer = Peer::start().await;
    peer.serve(Destination::silent()).await;
    let Output { code, stdout, .. } = peer.send(&["--wait", "1s", "-p", "hello"], "ipn:2.7").await;
    peer.stop().await;

    assert_eq!(code, Some(0), "{stdout}");
    assert!(has_exact_line(&stdout, "No reply within 1s"), "{stdout}");
}
