use core::{
    num::{NonZeroU8, NonZeroU64},
    time::Duration,
};

use arbitrary::Arbitrary;
use hardy_async::sync::spin::Once;
use hardy_bpa::{
    Bytes, async_trait,
    cla::{self, Acceptance, Cla, ClaAddress, ForwardBundleResult, Segment},
    stream::Receiver,
};
use hardy_bpv7::{
    builder::{Builder, Error},
    bundle::{Flags, Id},
    crc::CrcType,
    creation_timestamp::CreationTimestamp,
    eid::{IpnNodeId, NodeId},
    hop_info::HopInfo,
};

use crate::eid::ArbitraryEid;

#[derive(Arbitrary)]
pub struct RandomBundle {
    source: ArbitraryEid,
    destination: ArbitraryEid,
    report_to: Option<ArbitraryEid>,
    flags: Option<u32>,
    crc_type: Option<u8>,
    lifetime: Option<Duration>,
    hop_limit: Option<(NonZeroU8, u64)>,
    payload: Vec<u8>,
}

impl RandomBundle {
    pub fn into_bundle(self) -> Result<Bytes, Error> {
        let mut builder = Builder::new(self.source.0, self.destination.0);

        if let Some(report_to) = self.report_to {
            builder = builder.with_report_to(report_to.0);
        }

        if let Some(flags) = self.flags {
            let mut flags = Flags::from(flags as u64);
            flags.is_fragment = false;
            builder = builder.with_flags(flags);
        }

        if let Some(crc_type) = self.crc_type {
            builder = builder.with_crc_type(match (crc_type as u64).into() {
                CrcType::Unrecognised(_) => CrcType::None,
                crc_type => crc_type,
            });
        }

        if let Some(lifetime) = self.lifetime {
            builder = builder.with_lifetime(lifetime);
        }

        if let Some((limit, count)) = self.hop_limit {
            builder = builder.with_hop_count(&HopInfo { limit, count });
        }

        builder
            .with_payload(self.payload.into())
            .build(CreationTimestamp::now())
            .map(|b| b.1.into())
    }
}

pub struct NullCla {
    sink: Once<Box<dyn cla::Sink>>,
}

impl NullCla {
    pub fn new() -> Self {
        Self { sink: Once::new() }
    }

    pub async fn dispatch(&self, mut bundle: Bytes) -> cla::Result<Acceptance> {
        self.sink
            .get()
            .expect("dispatch called before registration")
            .dispatch(None, None, &mut bundle)
            .await
    }
}

#[async_trait]
impl Cla for NullCla {
    async fn on_register(
        &self,
        sink: Box<dyn cla::Sink>,
        _node_ids: &[NodeId],
        _max_bundle_size: Option<NonZeroU64>,
    ) {
        sink.add_peer(
            ClaAddress::Private("fuzz".as_bytes().into()),
            &[NodeId::Ipn(IpnNodeId {
                allocator_id: 0,
                node_number: 2,
            })],
        )
        .await
        .expect("add_peer failed");

        self.sink.call_once(|| sink);
    }

    async fn on_unregister(&self) {
        let Some(sink) = self.sink.get() else {
            panic!("unregister before registration");
        };

        sink.remove_peer(&ClaAddress::Private("fuzz".as_bytes().into()))
            .await
            .expect("remove_peer failed");
    }

    async fn forward(
        &self,
        _lane: Option<u32>,
        _cla_addr: &ClaAddress,
        _bundle_id: &Id,
        _total_len: u64,
        _stream: &mut dyn Receiver<Segment>,
    ) -> cla::Result<ForwardBundleResult> {
        Ok(ForwardBundleResult::Sent)
    }
}
