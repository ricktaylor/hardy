use core::time::Duration;

use hardy_async::sync::spin::Once;
use hardy_bpv7::bundle::Id;

use super::*;
use crate::{
    dispatcher::Dispatcher,
    routing::Rib,
    services::{ApplicationSink, Error, Result, SendOptions, ServiceSink},
    stream::{CancellableReceiver, Receiver, Segment},
};

/// One registration's channel back to the BPA, for both the Service and the
/// Application traits, shared by the factory's context and the [`SinkHandle`]
/// `on_register` receives. The registration it serves is filed only once the
/// component is built, so the back-reference is set then; until it is, the
/// sink returns `Err(Disconnected)`.
pub struct Sink {
    pub service: Once<Weak<Service>>,
    /// Full EID for this service, resolved at activation.
    pub eid: Eid,
    pub registry: Arc<ServiceRegistry>,
    pub rib: Arc<Rib>,
    pub dispatcher: Arc<Dispatcher>,
}

impl Sink {
    fn service(&self) -> Option<Arc<Service>> {
        self.service.get().and_then(Weak::upgrade)
    }

    async fn unregister_inner(&self) {
        if let Some(service) = self.service()
            && let Err(e) = self.registry.unregister(service, &self.rib).await
        {
            error!(error = %e, "Failed to unregister service");
        }
    }
}

#[async_trait]
impl ServiceSink for Sink {
    async fn unregister(&self) {
        self.unregister_inner().await
    }

    async fn send(&self, stream: &mut dyn Receiver<Segment>) -> Result<Id> {
        let service = self.service().ok_or(Error::Disconnected)?;

        // A service that unregisters mid-send must not originate its bundle.
        // The token races every pull, even behind a stalled producer; racing
        // it here keeps the dispatcher's consumers registration-agnostic.
        let mut stream = CancellableReceiver {
            inner: stream,
            token: service.cancel.clone(),
        };
        self.dispatcher.originate_raw(&self.eid, &mut stream).await
    }
}

#[async_trait]
impl ApplicationSink for Sink {
    async fn unregister(&self) {
        self.unregister_inner().await
    }

    async fn send(
        &self,
        destination: Eid,
        data: Bytes,
        lifetime: Duration,
        options: Option<SendOptions>,
    ) -> Result<Id> {
        self.service().ok_or(Error::Disconnected)?;

        self.dispatcher
            .originate(self.eid.clone(), destination, data, lifetime, options)
            .await
    }

    async fn send_streamed(
        &self,
        destination: Eid,
        total_len: u64,
        stream: &mut dyn Receiver<Segment>,
        lifetime: Duration,
        options: Option<SendOptions>,
    ) -> Result<Id> {
        let service = self.service().ok_or(Error::Disconnected)?;

        // Teardown wakes an in-flight send as in `ServiceSink::send`.
        let mut stream = CancellableReceiver {
            inner: stream,
            token: service.cancel.clone(),
        };
        self.dispatcher
            .originate_streamed(
                self.eid.clone(),
                destination,
                total_len,
                &mut stream,
                lifetime,
                options,
            )
            .await
    }
}

// Dropping the last `Arc<Sink>` is the component asking to leave.
impl Drop for Sink {
    fn drop(&mut self) {
        if let Some(service) = self.service() {
            let registry = self.registry.clone();
            let rib = self.rib.clone();
            hardy_async::spawn!(self.registry.tasks, "sink_drop_cleanup", async move {
                if let Err(e) = registry.unregister(service, &rib).await {
                    error!(error = %e, "Failed to unregister service");
                }
            });
        }
    }
}

/// What `on_register` receives: one more owner of the shared [`Sink`].
pub struct SinkHandle(pub Arc<Sink>);

#[async_trait]
impl ServiceSink for SinkHandle {
    async fn unregister(&self) {
        self.0.unregister_inner().await
    }

    async fn send(&self, stream: &mut dyn Receiver<Segment>) -> Result<Id> {
        ServiceSink::send(&*self.0, stream).await
    }
}

#[async_trait]
impl ApplicationSink for SinkHandle {
    async fn unregister(&self) {
        self.0.unregister_inner().await
    }

    async fn send(
        &self,
        destination: Eid,
        data: Bytes,
        lifetime: Duration,
        options: Option<SendOptions>,
    ) -> Result<Id> {
        ApplicationSink::send(&*self.0, destination, data, lifetime, options).await
    }

    async fn send_streamed(
        &self,
        destination: Eid,
        total_len: u64,
        stream: &mut dyn Receiver<Segment>,
        lifetime: Duration,
        options: Option<SendOptions>,
    ) -> Result<Id> {
        self.0
            .send_streamed(destination, total_len, stream, lifetime, options)
            .await
    }
}
