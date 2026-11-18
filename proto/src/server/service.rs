use hardy_bpa::service::{RegistrarExt, Service, ServiceContext, ServiceSink, service_factory_fn};
use hardy_bpv7::eid::Eid;

use super::*;
use proto::service::*;

// The BPA's end of a remote whole-bundle service: it holds the sink the
// session sends through, and forwards deliveries through the proxy
// standing in for the far service.
struct LowLevelService {
    sink: Arc<dyn ServiceSink>,
    endpoint: Eid,
    // The service is built before the proxy, which needs a handler
    // holding the service, so the proxy arrives once the session is
    // running.
    proxy: Once<RpcProxy<Result<BpaToService, tonic::Status>, ServiceToBpa>>,
}

impl LowLevelService {
    async fn call(
        &self,
        msg: bpa_to_service::Msg,
    ) -> hardy_bpa::service::Result<service_to_bpa::Msg> {
        let proxy = self.proxy.get().ok_or_else(|| {
            error!("call made before the session started!");
            hardy_bpa::service::Error::Disconnected
        })?;

        match proxy.call(msg).await {
            Ok(None) => Err(hardy_bpa::service::Error::Disconnected),
            Ok(Some(msg)) => Ok(msg),
            Err(e) => Err(hardy_bpa::service::Error::Internal(e.into())),
        }
    }

    async fn send(
        &self,
        mut request: ServiceSendRequest,
    ) -> Result<bpa_to_service::Msg, tonic::Status> {
        // The unary wire message already delivered the whole bundle, so it
        // enters the BPA as a one-segment stream.
        self.sink
            .send(&mut request.data)
            .await
            .map(|bundle_id| {
                bpa_to_service::Msg::Send(SendResponse {
                    bundle_id: bundle_id.to_key(),
                })
            })
            .map_err(|e| tonic::Status::from_error(e.into()))
    }
}

#[async_trait]
impl Service for LowLevelService {
    async fn shutdown(&self) -> hardy_bpa::service::Result<()> {
        if let Some(proxy) = self.proxy.get() {
            proxy.shutdown().await;
        }
        Ok(())
    }

    // INTERIM BUFFERING: the wire protocol has no segmented bundle
    // messages yet — deliveries travel as one unary ServiceReceiveRequest —
    // so the stream is assembled in memory via `stream::buffer_stream`
    // before marshalling. This is a deliberate stepping stone toward the
    // full streaming pipeline (chunked wire messages are the blocker); see
    // bpa/docs/streaming_pipeline_design.md.
    async fn deliver(
        &self,
        bundle_id: &hardy_bpv7::bundle::Id,
        expiry: time::OffsetDateTime,
        total_len: u64,
        stream: &mut dyn hardy_bpa::stream::Receiver<hardy_bpa::stream::Segment>,
    ) -> hardy_bpa::service::Result<()> {
        let data = hardy_bpa::stream::buffer_stream(stream, total_len).await?;
        match self
            .call(bpa_to_service::Msg::Receive(ServiceReceiveRequest {
                data,
                expiry: Some(to_timestamp(expiry)),
                bundle_id: bundle_id.to_key(),
            }))
            .await?
        {
            service_to_bpa::Msg::Receive(_) => Ok(()),
            msg => {
                warn!("Unexpected response: {msg:?}");
                Err(hardy_bpa::service::Error::Internal(
                    tonic::Status::internal(format!("Unexpected response: {msg:?}")).into(),
                ))
            }
        }
    }

    async fn report_status(
        &self,
        bundle_id: &hardy_bpv7::bundle::Id,
        from: &hardy_bpv7::eid::Eid,
        kind: hardy_bpa::service::StatusNotify,
        reason: hardy_bpv7::status_report::ReasonCode,
        timestamp: Option<time::OffsetDateTime>,
    ) {
        match self
            .call(bpa_to_service::Msg::StatusNotify(StatusNotifyRequest {
                bundle_id: bundle_id.to_key(),
                from: from.to_string(),
                kind: match kind {
                    hardy_bpa::service::StatusNotify::Received => {
                        status_notify_request::StatusKind::Received
                    }
                    hardy_bpa::service::StatusNotify::Forwarded => {
                        status_notify_request::StatusKind::Forwarded
                    }
                    hardy_bpa::service::StatusNotify::Delivered => {
                        status_notify_request::StatusKind::Delivered
                    }
                    hardy_bpa::service::StatusNotify::Deleted => {
                        status_notify_request::StatusKind::Deleted
                    }
                }
                .into(),
                reason: reason.into(),
                timestamp: timestamp.map(to_timestamp),
            }))
            .await
        {
            Ok(service_to_bpa::Msg::StatusNotify(_)) => {}
            Ok(msg) => {
                warn!("Unexpected response: {msg:?}");
            }
            Err(e) => {
                warn!("Service refused notification: {e}");
            }
        }
    }
}

struct Handler {
    svc: Arc<LowLevelService>,
}

#[async_trait]
impl ProxyHandler for Handler {
    type SMsg = bpa_to_service::Msg;
    type RMsg = service_to_bpa::Msg;

    async fn on_notify(&self, msg: Self::RMsg) -> Option<Self::SMsg> {
        let msg = match msg {
            service_to_bpa::Msg::Send(msg) => self.svc.send(msg).await,
            _ => {
                warn!("Ignoring unsolicited response: {msg:?}");
                return None;
            }
        };

        match msg {
            Ok(msg) => Some(msg),
            Err(e) => Some(bpa_to_service::Msg::Status(e.into())),
        }
    }

    async fn on_close(&self) {
        // The far service is gone: unregister, which takes this service
        // down with the session. `cancel` rather than `shutdown`, because
        // the proxy task awaiting this handler is one of the tasks being
        // stopped.
        self.svc.sink.unregister().await;
        if let Some(proxy) = self.svc.proxy.get() {
            proxy.cancel();
        }
    }
}

pub struct GrpcService {
    bpa: Arc<dyn hardy_bpa::bpa::BpaRegistration>,
    session_tasks: hardy_async::TaskPool,
    channel_size: usize,
}

#[async_trait]
impl service_server::Service for GrpcService {
    type RegisterStream =
        tokio_stream::wrappers::ReceiverStream<Result<BpaToService, tonic::Status>>;

    async fn register(
        &self,
        request: tonic::Request<tonic::Streaming<ServiceToBpa>>,
    ) -> Result<tonic::Response<Self::RegisterStream>, tonic::Status> {
        let (channel_sender, rx) = tokio::sync::mpsc::channel(self.channel_size);
        let channel_receiver = request.into_inner();

        // Spawn the registration handshake and proxy — we must return the
        // response stream immediately so the client can start sending messages.
        let bpa = self.bpa.clone();
        hardy_async::spawn!(self.session_tasks, "service_session", async move {
            run_service_session(channel_sender, channel_receiver, bpa).await;
        });

        Ok(tonic::Response::new(
            tokio_stream::wrappers::ReceiverStream::new(rx),
        ))
    }
}

async fn run_service_session(
    mut channel_sender: tokio::sync::mpsc::Sender<Result<BpaToService, tonic::Status>>,
    mut channel_receiver: tonic::Streaming<ServiceToBpa>,
    bpa: Arc<dyn hardy_bpa::bpa::BpaRegistration>,
) {
    // Filled by the registration handshake below, which the BPA drives
    // through the factory.
    let mut registered = None;

    let result = RpcProxy::recv(&mut channel_sender, &mut channel_receiver, |msg| async {
        match msg {
            service_to_bpa::Msg::Register(request) => {
                let service_id = request
                    .service_id
                    .as_ref()
                    .map(|service_id| match service_id {
                        register_request::ServiceId::Dtn(s) => {
                            hardy_bpv7::eid::Service::Dtn(s.clone().into())
                        }
                        register_request::ServiceId::Ipn(s) => hardy_bpv7::eid::Service::Ipn(*s),
                    })
                    .ok_or_else(|| tonic::Status::invalid_argument("service_id is required"))?;
                let svc = bpa
                    .register_service(
                        Some(service_id),
                        service_factory_fn(|cx: ServiceContext| {
                            Ok(Arc::new(LowLevelService {
                                sink: cx.sink,
                                endpoint: cx.endpoint,
                                proxy: Once::new(),
                            }))
                        }),
                    )
                    .await
                    .map_err(|e| tonic::Status::from_error(e.into()))?;

                let endpoint_id = svc.endpoint.to_string();
                registered = Some(svc);

                Ok(bpa_to_service::Msg::Register(RegisterResponse {
                    endpoint_id,
                }))
            }
            _ => {
                warn!("Service sent incorrect message: {msg:?}");
                Err(tonic::Status::internal(format!(
                    "Unexpected response: {msg:?}"
                )))
            }
        }
    })
    .await;

    if let Err(e) = result {
        warn!("Service registration failed: {e}");
        return;
    }

    let Some(svc) = registered else {
        warn!("Service registration completed without registering a service");
        return;
    };

    // Start the proxy for ongoing communication
    let handler = Box::new(Handler { svc: svc.clone() });
    svc.proxy
        .call_once(|| RpcProxy::run(channel_sender, channel_receiver, handler, Side::Server));
}

/// Create a new low-level Service gRPC service.
pub fn new_endpoint_service(
    bpa: &Arc<dyn hardy_bpa::bpa::BpaRegistration>,
    tasks: &hardy_async::TaskPool,
) -> service_server::ServiceServer<GrpcService> {
    service_server::ServiceServer::new(GrpcService {
        bpa: bpa.clone(),
        session_tasks: tasks.clone(),
        channel_size: 16,
    })
    .max_encoding_message_size(crate::MAX_MESSAGE_SIZE)
    .max_decoding_message_size(crate::MAX_MESSAGE_SIZE)
}
