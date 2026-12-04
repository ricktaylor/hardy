use core::time::Duration;

use arbitrary::Arbitrary;
use hardy_async::sync::spin::Once;
use hardy_bpa::{
    Bytes, async_trait,
    services::{self, Application, ApplicationSink, StatusNotify},
    stream::{Receiver, Segment},
};
use hardy_bpv7::{bundle::Id, eid::Eid, status_report::ReasonCode};
use time::OffsetDateTime;

use crate::eid::ArbitraryEid;

#[derive(Arbitrary)]
pub struct SendOptions {
    do_not_fragment: bool,
    request_ack: bool,
    report_status_time: bool,
    notify_reception: bool,
    notify_forwarding: bool,
    notify_delivery: bool,
    notify_deletion: bool,
}

impl From<SendOptions> for services::SendOptions {
    fn from(val: SendOptions) -> Self {
        services::SendOptions {
            do_not_fragment: val.do_not_fragment,
            request_ack: val.request_ack,
            report_status_time: val.report_status_time,
            notify_reception: val.notify_reception,
            notify_forwarding: val.notify_forwarding,
            notify_delivery: val.notify_delivery,
            notify_deletion: val.notify_deletion,
        }
    }
}

#[derive(Arbitrary)]
pub struct Msg {
    pub destination: ArbitraryEid,
    pub lifetime: Duration,
    pub flags: Option<SendOptions>,
    pub payload: Vec<u8>,
}

pub struct PipeService {
    sink: Once<Box<dyn ApplicationSink>>,
}

impl PipeService {
    pub fn new() -> Self {
        Self { sink: Once::new() }
    }

    pub async fn send(
        &self,
        destination: Eid,
        data: Bytes,
        lifetime: Duration,
        options: Option<services::SendOptions>,
    ) -> services::Result<Id> {
        self.sink
            .get()
            .expect("send called before registration")
            .send(destination, data, lifetime, options)
            .await
    }
}

#[async_trait]
impl Application for PipeService {
    async fn on_register(&self, _source: &Eid, sink: Box<dyn ApplicationSink>) {
        self.sink.call_once(|| sink);
    }

    async fn on_unregister(&self) {
        if self.sink.get().is_none() {
            panic!("unregister before registration");
        }
    }

    async fn on_deliver(
        &self,
        _bundle_id: &Id,
        _expiry: OffsetDateTime,
        _ack_requested: bool,
        _total_len: u64,
        _stream: &mut dyn Receiver<Segment>,
    ) -> services::Result<()> {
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
