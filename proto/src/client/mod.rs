use hardy_bpa::{
    bpa::BpaRegistration,
    service::{ApplicationFactory, ServiceFactory},
};

use super::*;
use proxy::*;

mod application;
mod cla;
mod routing;
mod service;

fn from_timestamp(t: prost_types::Timestamp) -> Result<time::OffsetDateTime, tonic::Status> {
    Ok(time::OffsetDateTime::from_unix_timestamp(t.seconds)
        .map_err(|e| tonic::Status::from_error(e.into()))?
        + time::Duration::nanoseconds(t.nanos.into()))
}

// A session this client opened: the proxy sink behind the component,
// kept so `RemoteBpa::shutdown` can close the sessions it opened, in the
// order it opened them.
#[async_trait]
trait Session: Send + Sync {
    async fn close(&self);
}

/// A remote BPA, reached over gRPC.
///
/// Implements the same registration door as a local `Bpa`, so a CLA,
/// service, application or routing agent attaches to a BPA in another
/// process through the interface it already uses. Each registration
/// opens a session the BPA drives the component through; [`shutdown`](Self::shutdown)
/// closes every session this client opened.
///
/// # Example
///
/// ```ignore
/// let remote_bpa = RemoteBpa::new("http://[::1]:50051".to_string());
/// remote_bpa.register_cla("tcp0", Box::new(Tcpclv4::builder().build()?)).await?;
/// ```
pub struct RemoteBpa {
    grpc_addr: String,
    sessions: Mutex<Vec<Arc<dyn Session>>>,
}

impl RemoteBpa {
    /// Create a new RemoteBpa client.
    ///
    /// # Arguments
    ///
    /// * `grpc_addr` - The gRPC server address (e.g., "http://\[::1\]:50051")
    pub fn new(grpc_addr: String) -> Self {
        Self {
            grpc_addr,
            sessions: Mutex::new(Vec::new()),
        }
    }

    /// Get the gRPC address this client connects to.
    pub fn grpc_addr(&self) -> &str {
        &self.grpc_addr
    }

    /// Closes every session this client opened, unregistering each
    /// component from the far BPA.
    ///
    /// Idempotent: a session the far BPA already closed is skipped.
    pub async fn shutdown(&self) {
        let sessions = core::mem::take(&mut *self.sessions.lock());
        for session in sessions {
            session.close().await;
        }
    }

    fn track(&self, session: Arc<dyn Session>) {
        self.sessions.lock().push(session);
    }
}

#[async_trait]
impl BpaRegistration for RemoteBpa {
    async fn register_cla(
        &self,
        name: &str,
        factory: Box<dyn hardy_bpa::cla::Factory>,
    ) -> hardy_bpa::cla::Result<()> {
        self.track(cla::register_cla(self.grpc_addr.clone(), name, factory).await?);
        Ok(())
    }

    async fn register_application(
        &self,
        id: Option<hardy_bpv7::eid::Service>,
        factory: Box<dyn ApplicationFactory>,
    ) -> hardy_bpa::service::Result<()> {
        self.track(application::register_application(self.grpc_addr.clone(), id, factory).await?);
        Ok(())
    }

    async fn register_service(
        &self,
        id: Option<hardy_bpv7::eid::Service>,
        factory: Box<dyn ServiceFactory>,
    ) -> hardy_bpa::service::Result<()> {
        self.track(service::register_service(self.grpc_addr.clone(), id, factory).await?);
        Ok(())
    }

    async fn register_routing_agent(
        &self,
        name: &str,
        factory: Box<dyn hardy_bpa::routing::Factory>,
    ) -> hardy_bpa::routing::Result<()> {
        self.track(routing::register_routing_agent(self.grpc_addr.clone(), name, factory).await?);
        Ok(())
    }
}
