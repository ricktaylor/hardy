use std::error::Error;

use tracing::{Instrument as _, Span, field, info_span};

use super::*;
use proto::service::*;

type AppSink = Arc<dyn hardy_bpa::services::ApplicationSink>;

struct Application {
    sink: Mutex<Option<AppSink>>,
    proxy: Once<RpcProxy<Result<BpaToApp, tonic::Status>, AppToBpa>>,
}

impl Application {
    fn sink(&self) -> Result<AppSink, tonic::Status> {
        self.sink
            .lock()
            .clone()
            .ok_or(tonic::Status::unavailable("Unregistered"))
    }

    async fn call(&self, msg: bpa_to_app::Msg) -> hardy_bpa::services::Result<app_to_bpa::Msg> {
        let proxy = self
            .proxy
            .get()
            .ok_or(hardy_bpa::services::Error::Disconnected)?;

        match proxy.call(msg).await {
            Ok(None) => Err(hardy_bpa::services::Error::Disconnected),
            Ok(Some(msg)) => Ok(msg),
            Err(e) => Err(hardy_bpa::services::Error::Internal(PeerStatus(e).into())),
        }
    }

    async fn send(&self, request: AppSendRequest) -> Result<bpa_to_app::Msg, tonic::Status> {
        let mut options = None;
        if let Some(mut f) = request.options {
            let mut test_bit = |f2| {
                let b = (f & (f2 as u32)) != 0;
                f &= !(f2 as u32);
                b
            };
            options = Some(hardy_bpa::services::SendOptions {
                do_not_fragment: test_bit(app_send_request::SendOptions::DoNotFragment),
                request_ack: test_bit(app_send_request::SendOptions::RequestAck),
                report_status_time: test_bit(app_send_request::SendOptions::ReportStatusTime),
                notify_reception: test_bit(app_send_request::SendOptions::NotifyReception),
                notify_forwarding: test_bit(app_send_request::SendOptions::NotifyForwarding),
                notify_delivery: test_bit(app_send_request::SendOptions::NotifyDelivery),
                notify_deletion: test_bit(app_send_request::SendOptions::NotifyDeletion),
            });
            if f != 0 {
                return Err(tonic::Status::invalid_argument("Invalid SendOptions"));
            }
        }

        self.sink()?
            .send(
                request
                    .destination
                    .parse()
                    .map_err(|e: hardy_bpv7::eid::Error| {
                        tonic::Status::invalid_argument(format!("Invalid eid: {e}"))
                    })?,
                request.payload,
                std::time::Duration::from_millis(request.lifetime),
                options,
            )
            .await
            .map(|bundle_id| {
                bpa_to_app::Msg::Send(SendResponse {
                    bundle_id: bundle_id.to_key(),
                })
            })
            .map_err(|e| {
                // The error goes to the peer, which this node cannot see (L23).
                debug!(error = &e as &dyn Error, "bundle send refused");
                tonic::Status::from_error(e.into())
            })
    }

    async fn unregister(&self) {
        let sink = self.sink.lock().take();
        if let Some(sink) = sink {
            sink.unregister().await;
        }
    }
}

#[async_trait]
impl hardy_bpa::services::Application for Application {
    async fn on_register(
        &self,
        _source: &hardy_bpv7::eid::Eid,
        sink: Box<dyn hardy_bpa::services::ApplicationSink>,
    ) {
        *self.sink.lock() = Some(Arc::from(sink));
    }

    async fn on_unregister(&self) {
        if self.sink.lock().take().is_none() {
            return;
        }

        if let Some(proxy) = self.proxy.get() {
            proxy.shutdown().await;
        }
    }

    // INTERIM BUFFERING: the wire protocol has no segmented payload
    // messages yet — deliveries travel as one unary AppReceiveRequest — so
    // the stream is assembled in memory via `stream::buffer_stream` before
    // marshalling. This is a deliberate stepping stone toward the full
    // streaming pipeline (chunked wire messages are the blocker); see
    // bpa/docs/streaming_pipeline_design.md.
    async fn on_deliver(
        &self,
        bundle_id: &hardy_bpv7::bundle::Id,
        expiry: time::OffsetDateTime,
        ack_requested: bool,
        total_len: u64,
        stream: &mut dyn hardy_bpa::stream::Receiver<hardy_bpa::stream::Segment>,
    ) -> hardy_bpa::services::Result<()> {
        let payload = hardy_bpa::stream::buffer_stream(stream, total_len).await?;
        match self
            .call(bpa_to_app::Msg::Receive(AppReceiveRequest {
                ack_requested,
                expiry: Some(to_timestamp(expiry)),
                payload,
                bundle_id: bundle_id.to_key(),
            }))
            .await?
        {
            app_to_bpa::Msg::Receive(_) => Ok(()),
            msg => {
                warn!(grpc.msg_type = %variant_name(&msg), "unexpected gRPC response");
                Err(hardy_bpa::services::Error::Internal(
                    tonic::Status::internal(format!("Unexpected response: {}", variant_name(&msg)))
                        .into(),
                ))
            }
        }
    }

    async fn on_status_notify(
        &self,
        bundle_id: &hardy_bpv7::bundle::Id,
        from: &hardy_bpv7::eid::Eid,
        kind: hardy_bpa::services::StatusNotify,
        reason: hardy_bpv7::status_report::ReasonCode,
        timestamp: Option<time::OffsetDateTime>,
    ) {
        match self
            .call(bpa_to_app::Msg::StatusNotify(StatusNotifyRequest {
                bundle_id: bundle_id.to_key(),
                from: from.to_string(),
                kind: match kind {
                    hardy_bpa::services::StatusNotify::Received => {
                        status_notify_request::StatusKind::Received
                    }
                    hardy_bpa::services::StatusNotify::Forwarded => {
                        status_notify_request::StatusKind::Forwarded
                    }
                    hardy_bpa::services::StatusNotify::Delivered => {
                        status_notify_request::StatusKind::Delivered
                    }
                    hardy_bpa::services::StatusNotify::Deleted => {
                        status_notify_request::StatusKind::Deleted
                    }
                }
                .into(),
                reason: reason.into(),
                timestamp: timestamp.map(to_timestamp),
            }))
            .await
        {
            Ok(app_to_bpa::Msg::StatusNotify(_)) => {}
            Ok(msg) => {
                warn!(
                    bundle.id = %bundle_id,
                    grpc.msg_type = %variant_name(&msg),
                    "unexpected gRPC response to status notification"
                );
            }
            Err(e) => {
                debug!(bundle.id = %bundle_id, error = &e as &dyn Error, "status notification refused by service");
            }
        }
    }
}

struct Handler {
    app: Arc<Application>,
}

#[async_trait]
impl ProxyHandler for Handler {
    type SMsg = bpa_to_app::Msg;
    type RMsg = app_to_bpa::Msg;

    async fn on_notify(&self, msg: Self::RMsg) -> Option<Self::SMsg> {
        let msg = match msg {
            app_to_bpa::Msg::Send(msg) => self.app.send(msg).await,
            _ => {
                debug!(grpc.msg_type = %variant_name(&msg), "unsolicited gRPC response ignored");
                return None;
            }
        };

        match msg {
            Ok(msg) => Some(msg),
            Err(e) => Some(bpa_to_app::Msg::Status(e.into())),
        }
    }

    async fn on_close(&self) {
        self.app.unregister().await;
        if let Some(proxy) = self.app.proxy.get() {
            proxy.cancel();
        }
    }
}

pub struct Service {
    bpa: Arc<dyn hardy_bpa::bpa::BpaRegistration>,
    session_tasks: hardy_async::TaskPool,
    streams: OpenStreams,
    channel_size: usize,
}

#[async_trait]
impl application_server::Application for Service {
    type RegisterStream = tokio_stream::wrappers::ReceiverStream<Result<BpaToApp, tonic::Status>>;

    async fn register(
        &self,
        request: tonic::Request<tonic::Streaming<AppToBpa>>,
    ) -> Result<tonic::Response<Self::RegisterStream>, tonic::Status> {
        let (channel_sender, rx) = tokio::sync::mpsc::channel(self.channel_size);
        let span = info_span!(
            "grpc_session",
            grpc.addr = field::Empty,
            service = field::Empty
        );
        if let Some(addr) = request.remote_addr() {
            span.record("grpc.addr", field::display(addr));
        }
        let channel_receiver = request.into_inner();

        // Spawn the registration handshake and proxy — we must return the
        // response stream immediately so the client can start sending messages.
        let bpa = self.bpa.clone();
        let stream = self.streams.open("application");
        let cancel = self.session_tasks.cancel_token().clone();
        hardy_async::spawn!(self.session_tasks, "application_session", async move {
            run_application_session(
                channel_sender,
                channel_receiver,
                bpa,
                span.clone(),
                stream,
                cancel,
            )
            .instrument(span)
            .await;
        });

        Ok(tonic::Response::new(
            tokio_stream::wrappers::ReceiverStream::new(rx),
        ))
    }
}

async fn run_application_session(
    mut channel_sender: tokio::sync::mpsc::Sender<Result<BpaToApp, tonic::Status>>,
    mut channel_receiver: tonic::Streaming<AppToBpa>,
    bpa: Arc<dyn hardy_bpa::bpa::BpaRegistration>,
    span: Span,
    stream: OpenStream,
    cancel: CancellationToken,
) {
    let app = Arc::new(Application {
        sink: Mutex::new(None),
        proxy: Once::new(),
    });

    let result = RpcProxy::recv(&mut channel_sender, &mut channel_receiver, |msg| async {
        match msg {
            app_to_bpa::Msg::Register(request) => {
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
                let endpoint_id = bpa
                    .register_application(service_id, app.clone())
                    .await
                    .map(|endpoint_id| {
                        span.record("service", field::display(&endpoint_id));
                        stream.set_name(&endpoint_id);
                        endpoint_id.to_string()
                    })
                    .map_err(|e| tonic::Status::from_error(e.into()))?;

                Ok(bpa_to_app::Msg::Register(RegisterResponse { endpoint_id }))
            }
            _ => {
                warn!(grpc.msg_type = %variant_name(&msg), "unexpected gRPC message, registration expected");
                Err(tonic::Status::internal(format!(
                    "Unexpected response: {}",
                    variant_name(&msg)
                )))
            }
        }
    })
    .await;

    if let Err(e) = result {
        debug!(grpc.code = %e.code(), grpc.message = ?peer_message(&e), error = Error::source(&e), "gRPC registration refused");
        return;
    }

    // Start the proxy for ongoing communication
    let handler = Box::new(Handler { app: app.clone() });
    app.proxy.call_once(|| {
        RpcProxy::run(
            channel_sender,
            channel_receiver,
            handler,
            Side::Server,
            span,
        )
    });
    if let Some(proxy) = app.proxy.get() {
        close_on_shutdown(proxy, &cancel).await;
    }
}

/// Create a new Application gRPC service.
pub fn new_application_service(
    bpa: &Arc<dyn hardy_bpa::bpa::BpaRegistration>,
    tasks: &hardy_async::TaskPool,
    streams: &OpenStreams,
) -> application_server::ApplicationServer<Service> {
    application_server::ApplicationServer::new(Service {
        bpa: bpa.clone(),
        session_tasks: tasks.clone(),
        streams: streams.clone(),
        channel_size: 16,
    })
    .max_encoding_message_size(crate::MAX_MESSAGE_SIZE)
    .max_decoding_message_size(crate::MAX_MESSAGE_SIZE)
}
