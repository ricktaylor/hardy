use core::num::NonZeroU64;
use std::{
    borrow::Cow,
    env::consts::ARCH,
    fs::read_to_string,
    mem::forget,
    sync::{Arc, OnceLock},
    thread::available_parallelism,
    time::{Instant, SystemTime},
};

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
// `Receiver` is the BPA stream trait below; flume's channel end is aliased (C20).
use flume::{Receiver as FlumeReceiver, Sender, bounded};
use hardy_async::sync::spin::Once;
use hardy_bpa::{
    Bytes, async_trait,
    bpa::{Bpa, BpaRegistration},
    cla,
    node_ids::NodeIds,
    stream::Receiver,
};
use hardy_bpv7::{
    builder::Builder,
    bundle::Id,
    creation_timestamp::CreationTimestamp,
    eid::{Eid, IpnNodeId, NodeId},
};
// `Builder` is bpv7's bundle builder above; tokio's is aliased (C20).
use tokio::runtime::{Builder as RuntimeBuilder, Runtime};

struct BenchCla {
    sink: Once<Box<dyn cla::Sink>>,
    arrival_tx: Sender<Instant>,
}

impl BenchCla {
    fn new() -> (Arc<Self>, FlumeReceiver<Instant>) {
        let (tx, rx) = bounded(4096);
        (
            Arc::new(Self {
                sink: Once::new(),
                arrival_tx: tx,
            }),
            rx,
        )
    }
}

#[async_trait]
impl cla::Cla for BenchCla {
    async fn on_register(
        &self,
        sink: Box<dyn cla::Sink>,
        _node_ids: &[NodeId],
        _max_bundle_size: Option<NonZeroU64>,
    ) {
        self.sink.call_once(|| sink);
    }

    async fn on_unregister(&self) {}

    async fn forward(
        &self,
        _lane: Option<u32>,
        _cla_addr: &cla::ClaAddress,
        _bundle_id: &Id,
        _total_len: u64,
        _stream: &mut dyn Receiver<cla::Segment>,
    ) -> cla::Result<cla::ForwardBundleResult> {
        let _ = self.arrival_tx.send(Instant::now());
        Ok(cla::ForwardBundleResult::Sent)
    }
}

struct BenchState {
    cla: Arc<BenchCla>,
    arrival_rx: FlumeReceiver<Instant>,
}

fn runtime() -> &'static Runtime {
    static RT: OnceLock<Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        RuntimeBuilder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap()
    })
}

fn state() -> &'static BenchState {
    static STATE: OnceLock<BenchState> = OnceLock::new();
    STATE.get_or_init(|| {
        let rt = runtime();

        rt.block_on(async {
            let node_ids = NodeIds::try_from(
                [NodeId::Ipn(IpnNodeId {
                    allocator_id: 0,
                    node_number: 1,
                })]
                .as_slice(),
            )
            .unwrap();

            let bpa = Bpa::builder().node_ids(node_ids).build().await.unwrap();
            bpa.start(false).await;

            let (cla, arrival_rx) = BenchCla::new();
            bpa.register_cla(
                "bench".to_string(),
                cla.clone(),
                None,
                cla::ClaInit::default(),
            )
            .await
            .unwrap();

            let remote_node = NodeId::Ipn(IpnNodeId {
                allocator_id: 0,
                node_number: 2,
            });
            cla.sink
                .get()
                .unwrap()
                .add_peer(
                    cla::ClaAddress::Private("peer".as_bytes().into()),
                    &[remote_node],
                )
                .await
                .unwrap();

            // The BPA lives for the whole process.
            forget(bpa);

            BenchState { cla, arrival_rx }
        })
    })
}

fn print_system_info() {
    if let Ok(cpuinfo) = read_to_string("/proc/cpuinfo")
        && let Some(model) = cpuinfo
            .lines()
            .find(|l| l.starts_with("model name"))
            .and_then(|l| l.split(':').nth(1))
    {
        eprintln!("CPU: {}", model.trim());
    }
    let cores = available_parallelism().map(|n| n.get()).unwrap_or(0);
    eprintln!("Cores: {cores}");
    if let Ok(meminfo) = read_to_string("/proc/meminfo")
        && let Some(total) = meminfo
            .lines()
            .find(|l| l.starts_with("MemTotal"))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse::<u64>().ok())
    {
        eprintln!("RAM: {} GB", total / 1_048_576);
    }
    eprintln!("Arch: {ARCH}");
    eprintln!(
        "Profile: {}",
        if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        }
    );
    eprintln!("Date: {:?}", SystemTime::now());
}

fn throughput_benchmark(c: &mut Criterion) {
    print_system_info();
    let rt = runtime();
    eprintln!("Tokio workers: {}", rt.metrics().num_workers());
    let state = state();

    let mut group = c.benchmark_group("bpa-pipeline");
    group.throughput(Throughput::Elements(1));

    let src: Eid = "ipn:0.3.1".parse().unwrap();
    let dst: Eid = "ipn:0.2.99".parse().unwrap();
    let payload = [42u8; 1024];

    group.bench_function("forward-1bundle", |b| {
        b.iter(|| {
            let (_, data) = Builder::new(src.clone(), dst.clone())
                .with_payload(Cow::Borrowed(&payload))
                .build(CreationTimestamp::now())
                .unwrap();

            rt.block_on(async {
                assert_eq!(
                    state
                        .cla
                        .sink
                        .get()
                        .unwrap()
                        .dispatch(None, None, &mut Bytes::from(data))
                        .await
                        .unwrap(),
                    cla::Acceptance::Accepted
                );
                state.arrival_rx.recv_async().await.unwrap();
            });
        })
    });

    group.finish();
}

criterion_group!(benches, throughput_benchmark);
criterion_main!(benches);
