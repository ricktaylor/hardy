#![cfg(all(feature = "server", feature = "client"))]

mod common;

use std::{
    error::Error as _, future::pending, io, net::SocketAddr, pin::pin, sync::Arc, time::Duration,
};

use hardy_async::{TaskPool, sync::spin::Once};
use hardy_bpa::{
    Bytes, async_trait,
    bpa::Bpa,
    services::{self, Application, ApplicationSink, Error, StatusNotify},
    stream::{Receiver, RecvError, Segment, concat_stream},
};
use hardy_bpv7::{
    bundle::Id,
    eid::{Eid, Service},
    status_report::ReasonCode,
};
use hardy_proto::{
    application::application_service_server::ApplicationServiceServer, client::BpaClient,
    server::ApplicationServiceImpl,
};
use time::OffsetDateTime;
use tokio::{
    io::copy_bidirectional,
    net::{TcpListener, TcpStream},
    spawn,
    sync::{
        Barrier,
        mpsc::{UnboundedReceiver, UnboundedSender, error::TryRecvError, unbounded_channel},
    },
    task::{JoinHandle, JoinSet},
};
use tonic::{Code, Status, transport::Server};

use self::common::{UnregisterWatch, build_bpa, ipn1, serve, timeout, wait_unregistered};

struct Harness {
    bpa: Arc<Bpa>,
    watch: Arc<UnregisterWatch>,
    tasks: TaskPool,
    address: SocketAddr,
    url: String,
}

async fn harness() -> Harness {
    let bpa = build_bpa(ipn1(), false).await;
    let tasks = TaskPool::new();
    let watch = UnregisterWatch::new(bpa.clone());
    let service =
        ApplicationServiceServer::new(ApplicationServiceImpl::new(watch.clone(), tasks.clone()));
    let address = serve(Server::builder().add_service(service)).await;

    Harness {
        bpa,
        watch,
        tasks,
        address,
        url: format!("http://{address}"),
    }
}

// The proxy runs until it is aborted. An accept or connect failure ends the
// task with its error, which `assert_ran_until_aborted` reports.
async fn killable_proxy(upstream: SocketAddr) -> (SocketAddr, JoinHandle<io::Result<()>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let proxy = spawn(async move {
        let mut connections = JoinSet::new();
        loop {
            let (mut inbound, _) = listener.accept().await?;
            let mut outbound = TcpStream::connect(upstream).await?;
            connections.spawn(async move {
                let _ = copy_bidirectional(&mut inbound, &mut outbound).await;
            });
        }
    });
    (address, proxy)
}

async fn assert_ran_until_aborted(proxy: JoinHandle<io::Result<()>>) {
    match timeout(proxy).await {
        Err(err) if err.is_cancelled() => {}
        other => panic!("the proxy must run until it is aborted, got {other:?}"),
    }
}

enum ApplicationEvent {
    Registered,
    Unregistered,
    Delivered(Bytes),
}

enum DeliveryMode {
    Collect,
    Decline,
    Stall,
    Rendezvous(Arc<Barrier>),
}

struct LifecycleApplication {
    sink: Once<Box<dyn ApplicationSink>>,
    events: UnboundedSender<ApplicationEvent>,
    keep_sink: bool,
    mode: DeliveryMode,
}

impl LifecycleApplication {
    fn new() -> (Arc<Self>, UnboundedReceiver<ApplicationEvent>) {
        Self::build(true, DeliveryMode::Collect)
    }

    // The application drops the sink `on_register` hands it.
    fn without_sink() -> (Arc<Self>, UnboundedReceiver<ApplicationEvent>) {
        Self::build(false, DeliveryMode::Collect)
    }

    fn with_mode(mode: DeliveryMode) -> (Arc<Self>, UnboundedReceiver<ApplicationEvent>) {
        Self::build(true, mode)
    }

    fn build(
        keep_sink: bool,
        mode: DeliveryMode,
    ) -> (Arc<Self>, UnboundedReceiver<ApplicationEvent>) {
        let (tx, rx) = unbounded_channel();
        (
            Arc::new(Self {
                sink: Once::new(),
                events: tx,
                keep_sink,
                mode,
            }),
            rx,
        )
    }

    fn sink(&self) -> &dyn ApplicationSink {
        self.sink.get().unwrap().as_ref()
    }
}

#[async_trait]
impl Application for LifecycleApplication {
    async fn on_register(&self, _source: &Eid, sink: Box<dyn ApplicationSink>) {
        if self.keep_sink {
            self.sink.call_once(|| sink);
        }
        let _ = self.events.send(ApplicationEvent::Registered);
    }

    async fn on_unregister(&self) {
        let _ = self.events.send(ApplicationEvent::Unregistered);
    }

    async fn on_deliver(
        &self,
        _bundle_id: &Id,
        _expiry: OffsetDateTime,
        _ack_requested: bool,
        _adu_size: u64,
        stream: &mut dyn Receiver<Segment>,
    ) -> services::Result<()> {
        match &self.mode {
            DeliveryMode::Collect => {
                let data = concat_stream(stream, usize::MAX)
                    .await
                    .map_err(|e| Error::Internal(e.into()))?;
                let _ = self.events.send(ApplicationEvent::Delivered(data));
                Ok(())
            }
            DeliveryMode::Decline => {
                let _ = self.events.send(ApplicationEvent::Delivered(Bytes::new()));
                Err(Error::Internal("test: declined".into()))
            }
            DeliveryMode::Stall => {
                let _ = self.events.send(ApplicationEvent::Delivered(Bytes::new()));
                // The server holds the stream open past the last chunk until
                // the ack, so a `recv` there stays pending until the session
                // ends the stream.
                loop {
                    stream.recv().await.map_err(|_| Error::StreamCancelled)?;
                }
            }
            DeliveryMode::Rendezvous(barrier) => {
                barrier.wait().await;
                let data = concat_stream(stream, usize::MAX)
                    .await
                    .map_err(|e| Error::Internal(e.into()))?;
                let _ = self.events.send(ApplicationEvent::Delivered(data));
                Ok(())
            }
        }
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

async fn expect_registered(events: &mut UnboundedReceiver<ApplicationEvent>) {
    assert!(
        matches!(
            timeout(events.recv()).await,
            Some(ApplicationEvent::Registered)
        ),
        "expected the registration event"
    );
}

async fn expect_unregistered(events: &mut UnboundedReceiver<ApplicationEvent>) {
    loop {
        match timeout(events.recv()).await {
            Some(ApplicationEvent::Unregistered) => return,
            Some(_) => continue,
            None => panic!("the application was never unregistered"),
        }
    }
}

async fn expect_delivered(events: &mut UnboundedReceiver<ApplicationEvent>) -> Bytes {
    loop {
        match timeout(events.recv()).await {
            Some(ApplicationEvent::Delivered(data)) => return data,
            Some(_) => continue,
            None => panic!("the delivery was never announced"),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_unregister_round_trips() {
    let harness = harness().await;
    let mut unregistrations = harness.watch.subscribe();
    let client = BpaClient::new(harness.url.clone(), TaskPool::new()).unwrap();

    let (application, mut events) = LifecycleApplication::new();
    let handle = client
        .register_application(Service::Ipn(9), application.clone())
        .await
        .unwrap();
    let eid = handle.id().clone();
    expect_registered(&mut events).await;
    assert_eq!(eid.to_string(), "ipn:1.9");

    application.sink().unregister().await;
    expect_unregistered(&mut events).await;

    timeout(handle.join())
        .await
        .expect("a round-tripped unregister must end the session cleanly");

    wait_unregistered(&mut unregistrations).await;
    let (successor, mut successor_events) = LifecycleApplication::new();
    let _successor_handle = client
        .register_application(Service::Ipn(9), successor.clone())
        .await
        .unwrap();
    expect_registered(&mut successor_events).await;

    harness.bpa.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bpa_initiated_teardown_reaches_the_client() {
    let harness = harness().await;
    let client = BpaClient::new(harness.url.clone(), TaskPool::new()).unwrap();

    let (application, mut events) = LifecycleApplication::new();
    let handle = client
        .register_application(Service::Ipn(9), application.clone())
        .await
        .unwrap();
    expect_registered(&mut events).await;

    harness.bpa.shutdown().await;
    expect_unregistered(&mut events).await;

    assert!(
        matches!(timeout(handle.join()).await, Err(Error::Disconnected)),
        "an unsolicited close must reach the caller as a disconnection"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_pool_shutdown_defers_a_declined_delivery() {
    let harness = harness().await;
    let mut unregistrations = harness.watch.subscribe();

    let tasks = TaskPool::new();
    let client = BpaClient::new(harness.url.clone(), tasks.clone()).unwrap();
    let (application, mut events) = LifecycleApplication::with_mode(DeliveryMode::Decline);
    let handle = client
        .register_application(Service::Ipn(9), application.clone())
        .await
        .unwrap();
    let eid = handle.id().clone();
    expect_registered(&mut events).await;

    let payload = Bytes::from_static(b"survives the connection");
    application
        .sink()
        .send(
            eid.clone(),
            payload.clone(),
            Duration::from_secs(3600),
            None,
        )
        .await
        .unwrap();
    expect_delivered(&mut events).await;

    tasks.shutdown().await;
    drop(application);
    drop(client);

    wait_unregistered(&mut unregistrations).await;
    let successor_client = BpaClient::new(harness.url, TaskPool::new()).unwrap();
    let (successor, mut successor_events) = LifecycleApplication::new();
    let _successor_handle = successor_client
        .register_application(Service::Ipn(9), successor.clone())
        .await
        .unwrap();

    assert_eq!(expect_delivered(&mut successor_events).await, payload);

    harness.bpa.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn simultaneous_unregister_settles() {
    let harness = harness().await;
    let tasks = TaskPool::new();
    let client = BpaClient::new(harness.url.clone(), tasks.clone()).unwrap();

    let (application, mut events) = LifecycleApplication::new();
    let _handle = client
        .register_application(Service::Ipn(9), application.clone())
        .await
        .unwrap();
    expect_registered(&mut events).await;

    let bpa = harness.bpa.clone();
    let client_side = {
        let application = application.clone();
        spawn(async move { application.sink().unregister().await })
    };
    let bpa_side = spawn(async move { bpa.shutdown().await });

    timeout(client_side).await.unwrap();
    timeout(bpa_side).await.unwrap();
    expect_unregistered(&mut events).await;

    timeout(tasks.shutdown()).await;

    while let Ok(event) = events.try_recv() {
        assert!(
            !matches!(event, ApplicationEvent::Unregistered),
            "unregistration must be observed exactly once"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_the_sink_unregisters() {
    let harness = harness().await;
    let mut unregistrations = harness.watch.subscribe();
    let client = BpaClient::new(harness.url.clone(), TaskPool::new()).unwrap();

    let (application, mut events) = LifecycleApplication::without_sink();
    let handle = client
        .register_application(Service::Ipn(9), application.clone())
        .await
        .unwrap();
    expect_registered(&mut events).await;
    expect_unregistered(&mut events).await;

    timeout(handle.join())
        .await
        .expect("a dropped sink must end the session cleanly");

    wait_unregistered(&mut unregistrations).await;
    let (successor, mut successor_events) = LifecycleApplication::new();
    let _successor_handle = client
        .register_application(Service::Ipn(9), successor.clone())
        .await
        .unwrap();
    expect_registered(&mut successor_events).await;

    harness.bpa.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_registration_on_a_shut_down_client_is_refused() {
    let harness = harness().await;
    let tasks = TaskPool::new();
    let client = BpaClient::new(harness.url.clone(), tasks.clone()).unwrap();
    tasks.shutdown().await;

    let (application, mut events) = LifecycleApplication::new();
    let result = timeout(client.register_application(Service::Ipn(9), application.clone())).await;

    assert!(
        matches!(result, Err(Error::Disconnected)),
        "a shut down client must refuse a registration"
    );
    // `application` still holds the event sender, so the channel is empty
    // rather than disconnected.
    assert!(
        matches!(events.try_recv(), Err(TryRecvError::Empty)),
        "a refused registration must not have registered the application"
    );

    harness.bpa.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_shutdown_releases_the_registration() {
    let harness = harness().await;
    let mut unregistrations = harness.watch.subscribe();
    let tasks = TaskPool::new();
    let client = BpaClient::new(harness.url.clone(), tasks.clone()).unwrap();

    let (application, mut events) = LifecycleApplication::new();
    let handle = client
        .register_application(Service::Ipn(9), application.clone())
        .await
        .unwrap();
    expect_registered(&mut events).await;

    tasks.shutdown().await;
    expect_unregistered(&mut events).await;
    timeout(handle.join())
        .await
        .expect("a pool shutdown must end the session cleanly");

    wait_unregistered(&mut unregistrations).await;
    let successor_client = BpaClient::new(harness.url.clone(), TaskPool::new()).unwrap();
    let (successor, mut successor_events) = LifecycleApplication::new();
    let _successor_handle = successor_client
        .register_application(Service::Ipn(9), successor.clone())
        .await
        .unwrap();
    expect_registered(&mut successor_events).await;

    harness.bpa.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_pool_shutdown_disconnects_the_client() {
    let harness = harness().await;
    let client = BpaClient::new(harness.url.clone(), TaskPool::new()).unwrap();

    let (application, mut events) = LifecycleApplication::new();
    let handle = client
        .register_application(Service::Ipn(9), application.clone())
        .await
        .unwrap();
    let eid = handle.id().clone();
    expect_registered(&mut events).await;

    harness.tasks.shutdown().await;
    expect_unregistered(&mut events).await;

    assert!(
        matches!(timeout(handle.join()).await, Err(Error::Disconnected)),
        "a server pool shutdown must reach the caller as a disconnection"
    );

    let result = application
        .sink()
        .send(
            eid,
            Bytes::from_static(b"unsent"),
            Duration::from_secs(3600),
            None,
        )
        .await;
    assert!(
        matches!(result, Err(Error::Disconnected)),
        "a dead session must fail the send as disconnected"
    );

    harness.bpa.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_transport_loss_surfaces_the_session_error() {
    let harness = harness().await;
    let (proxy_address, proxy) = killable_proxy(harness.address).await;
    let client = BpaClient::new(format!("http://{proxy_address}"), TaskPool::new()).unwrap();

    let (application, mut events) = LifecycleApplication::new();
    let handle = client
        .register_application(Service::Ipn(9), application.clone())
        .await
        .unwrap();
    expect_registered(&mut events).await;

    proxy.abort();
    assert_ran_until_aborted(proxy).await;

    let Err(Error::Internal(e)) = timeout(handle.join()).await else {
        panic!("a killed transport must end the session with its own error");
    };
    let status = e
        .downcast::<Status>()
        .expect("the session error must be the transport's own status");
    assert_eq!(status.code(), Code::Unknown);
    assert!(
        status.source().is_some(),
        "the transport failure's source chain must survive to the handle"
    );
    expect_unregistered(&mut events).await;

    harness.bpa.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_ends_the_stream_a_delivery_is_pending_on() {
    let harness = harness().await;
    let tasks = TaskPool::new();
    let client = BpaClient::new(harness.url.clone(), tasks.clone()).unwrap();

    let (application, mut events) = LifecycleApplication::with_mode(DeliveryMode::Stall);
    let handle = client
        .register_application(Service::Ipn(9), application.clone())
        .await
        .unwrap();
    let eid = handle.id().clone();
    expect_registered(&mut events).await;

    application
        .sink()
        .send(
            eid,
            Bytes::from_static(b"never collected"),
            Duration::from_secs(3600),
            None,
        )
        .await
        .unwrap();
    expect_delivered(&mut events).await;

    timeout(tasks.shutdown()).await;
    expect_unregistered(&mut events).await;

    harness.bpa.shutdown().await;
}

#[ignore = "the BPA serialises deliveries per service, so the next announcement waits for a held-open collection: see docs/TODO.md"]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deliveries_collect_concurrently() {
    let harness = harness().await;
    let client = BpaClient::new(harness.url.clone(), TaskPool::new()).unwrap();

    let (application, mut events) =
        LifecycleApplication::with_mode(DeliveryMode::Rendezvous(Arc::new(Barrier::new(2))));
    let handle = client
        .register_application(Service::Ipn(9), application.clone())
        .await
        .unwrap();
    let eid = handle.id().clone();
    expect_registered(&mut events).await;

    let first = Bytes::from_static(b"first of the pair");
    let second = Bytes::from_static(b"second of the pair");
    for payload in [&first, &second] {
        application
            .sink()
            .send(
                eid.clone(),
                payload.clone(),
                Duration::from_secs(3600),
                None,
            )
            .await
            .unwrap();
    }

    let mut payloads = vec![
        expect_delivered(&mut events).await,
        expect_delivered(&mut events).await,
    ];
    payloads.sort();
    let mut expected = vec![first, second];
    expected.sort();
    assert_eq!(payloads, expected);

    harness.bpa.shutdown().await;
}

struct StalledProducer;

#[async_trait]
impl Receiver<Segment> for StalledProducer {
    async fn recv(&mut self) -> Result<Segment, RecvError> {
        pending().await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dead_session_fails_a_send_from_a_stalled_producer() {
    let harness = harness().await;
    let client = BpaClient::new(harness.url.clone(), TaskPool::new()).unwrap();

    let (application, mut events) = LifecycleApplication::new();
    let handle = client
        .register_application(Service::Ipn(9), application.clone())
        .await
        .unwrap();
    let eid = handle.id().clone();
    expect_registered(&mut events).await;

    harness.tasks.shutdown().await;
    expect_unregistered(&mut events).await;

    // The session is dead before the first `recv`, so the declared 16 bytes
    // are never read.
    let result = timeout(application.sink().send_streamed(
        eid,
        16,
        &mut StalledProducer,
        Duration::from_secs(3600),
        None,
    ))
    .await;
    assert!(
        matches!(result, Err(Error::Disconnected)),
        "a dead session must fail the send as disconnected"
    );

    harness.bpa.shutdown().await;
}

// `on_register` waits at `start`, then at `release`. A test drops the
// registration between the two waits.
struct SlowApplication {
    start: Arc<Barrier>,
    release: Arc<Barrier>,
    events: UnboundedSender<ApplicationEvent>,
}

impl SlowApplication {
    fn new() -> (
        Arc<Self>,
        Arc<Barrier>,
        Arc<Barrier>,
        UnboundedReceiver<ApplicationEvent>,
    ) {
        let start = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let (tx, rx) = unbounded_channel();
        (
            Arc::new(Self {
                start: start.clone(),
                release: release.clone(),
                events: tx,
            }),
            start,
            release,
            rx,
        )
    }
}

#[async_trait]
impl Application for SlowApplication {
    async fn on_register(&self, _source: &Eid, _sink: Box<dyn ApplicationSink>) {
        self.start.wait().await;
        self.release.wait().await;
        let _ = self.events.send(ApplicationEvent::Registered);
    }

    async fn on_unregister(&self) {
        let _ = self.events.send(ApplicationEvent::Unregistered);
    }

    async fn on_deliver(
        &self,
        _bundle_id: &Id,
        _expiry: OffsetDateTime,
        _ack_requested: bool,
        _adu_size: u64,
        _stream: &mut dyn Receiver<Segment>,
    ) -> services::Result<()> {
        unreachable!("the test never delivers");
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_registration_the_caller_gives_up_on_is_unregistered() {
    let harness = harness().await;
    let mut unregistrations = harness.watch.subscribe();
    let client = BpaClient::new(harness.url.clone(), TaskPool::new()).unwrap();

    let (application, start, release, mut events) = SlowApplication::new();
    {
        let mut registration =
            pin!(client.register_application(Service::Ipn(9), application.clone()));
        tokio::select! {
            _ = &mut registration => {
                panic!("a registration cannot finish while `on_register` is still running")
            }
            _ = start.wait() => {}
        }
    }
    release.wait().await;

    expect_unregistered(&mut events).await;
    wait_unregistered(&mut unregistrations).await;

    let (successor, mut successor_events) = LifecycleApplication::new();
    let _successor_handle =
        timeout(client.register_application(Service::Ipn(9), successor.clone()))
            .await
            .expect("an abandoned registration must leave its service id free");
    expect_registered(&mut successor_events).await;

    harness.bpa.shutdown().await;
}
