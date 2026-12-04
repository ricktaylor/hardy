use core::num::NonZeroU64;
use std::sync::Arc;

// `Receiver` is the BPA stream trait below; flume's channel end is aliased (C20).
use flume::{Receiver as FlumeReceiver, Sender, bounded};
use hardy_async::sync::spin::Once;
use hardy_bpa::{
    async_trait,
    bpa::{Bpa, BpaRegistration},
    builder::BpaBuilder,
    cla::{self, Cla, ClaInit},
    stream::{Receiver, Segment},
};
use hardy_bpv7::{bundle::Id, eid::NodeId};

struct CapCla {
    sink: Once<Box<dyn cla::Sink>>,
    cap_tx: Sender<Option<NonZeroU64>>,
}

impl CapCla {
    fn new() -> (Arc<Self>, FlumeReceiver<Option<NonZeroU64>>) {
        let (tx, rx) = bounded(1);
        (
            Arc::new(Self {
                sink: Once::new(),
                cap_tx: tx,
            }),
            rx,
        )
    }
}

#[async_trait]
impl Cla for CapCla {
    async fn on_register(
        &self,
        sink: Box<dyn cla::Sink>,
        _node_ids: &[NodeId],
        max_bundle_size: Option<NonZeroU64>,
    ) {
        self.sink.call_once(|| sink);
        let _ = self.cap_tx.send(max_bundle_size);
    }

    async fn on_unregister(&self) {}

    async fn forward(
        &self,
        _lane: Option<u32>,
        _cla_addr: &cla::ClaAddress,
        _bundle_id: &Id,
        _total_len: u64,
        _stream: &mut dyn Receiver<Segment>,
    ) -> cla::Result<cla::ForwardBundleResult> {
        Ok(cla::ForwardBundleResult::Sent)
    }
}

// `on_register` completes before `register_cla` returns, so the cap is
// already in the channel.
async fn negotiate(builder: BpaBuilder, declared: Option<NonZeroU64>) -> (Bpa, Option<NonZeroU64>) {
    let bpa = builder.build().await.unwrap();
    bpa.start(false).await;

    let (cla, cap_rx) = CapCla::new();
    bpa.register_cla(
        "cap".to_string(),
        cla,
        None,
        ClaInit {
            max_bundle_size: declared,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let effective = cap_rx.try_recv().expect("on_register was not called");
    (bpa, effective)
}

const BPA_CAP: NonZeroU64 = NonZeroU64::new(64 * 1024).unwrap();

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn declared_limit_below_bpa_cap_wins() {
    let declared = NonZeroU64::new(BPA_CAP.get() / 2).unwrap();
    let (bpa, effective) = negotiate(Bpa::builder().max_bundle_size(BPA_CAP), Some(declared)).await;
    assert_eq!(effective, Some(declared));
    bpa.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bpa_cap_wins_over_larger_declaration() {
    let declared = NonZeroU64::new(BPA_CAP.get() * 2).unwrap();
    let (bpa, effective) = negotiate(Bpa::builder().max_bundle_size(BPA_CAP), Some(declared)).await;
    assert_eq!(effective, Some(BPA_CAP));
    bpa.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_declaration_receives_bpa_cap() {
    let (bpa, effective) = negotiate(Bpa::builder().max_bundle_size(BPA_CAP), None).await;
    assert_eq!(effective, Some(BPA_CAP));
    bpa.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn over_addressable_cap_is_clamped_before_advertising() {
    let (bpa, effective) = negotiate(Bpa::builder().max_bundle_size(NonZeroU64::MAX), None).await;
    assert_eq!(effective, Some(NonZeroU64::new(isize::MAX as u64).unwrap()));
    bpa.shutdown().await;
}
