use core::{
    cmp::Ordering,
    fmt::{self, Debug, Formatter},
    hash::{Hash, Hasher},
};

use hardy_async::CancellationToken;
use hardy_bpv7::{bundle::Id, status_report::ReasonCode};
use time::OffsetDateTime;

use super::*;
use crate::{
    bundle::Bundle,
    services::{Application, StatusNotify},
    storage::channel::{SendError, Sender},
};

/// Which of the two service contracts the registration was made against.
#[derive(Clone)]
pub enum ServiceImpl {
    LowLevel(Arc<dyn services::Service>),
    Application(Arc<dyn Application>),
}

pub struct Service {
    pub service: ServiceImpl,
    pub service_id: ServiceId,
    /// Cancelled at unregistration; every in-flight stream of this
    /// registration races it and fails immediately.
    pub cancel: CancellationToken,
    /// The canonical registration EID — the exact key the DeliverPending
    /// claim, the unregister sweep, and poll_service_waiting match on.
    eid: Eid,
    /// This registration's delivery queue (the local analogue of a peer's
    /// egress queues).
    tx: Sender,
}

impl Service {
    /// The sole constructor: a reachable `Service` always carries its live
    /// delivery queue and its canonical registration EID, so no consumer
    /// can observe a half-built registration.
    pub fn new(service: ServiceImpl, service_id: ServiceId, eid: Eid, tx: Sender) -> Arc<Self> {
        Arc::new(Self {
            service,
            service_id,
            cancel: CancellationToken::new(),
            eid,
            tx,
        })
    }

    /// Queues `bundle` for delivery, or returns it as `Err(bundle)` for
    /// parking when the queue has closed (unregistration), as
    /// `Peer::forward` does.
    #[expect(
        clippy::result_large_err,
        reason = "boxing the bundle to shrink the Err variant would tax every call site"
    )]
    pub async fn deliver(&self, bundle: Bundle) -> Result<(), Bundle> {
        self.tx.send(bundle).await.map_err(|SendError(b)| b)
    }

    pub fn eid(&self) -> &Eid {
        &self.eid
    }

    pub fn close_queue(&self) {
        self.tx.close();
    }
    pub async fn on_status_notify(
        &self,
        bundle_id: &Id,
        from: &Eid,
        kind: StatusNotify,
        reason: ReasonCode,
        timestamp: Option<OffsetDateTime>,
    ) {
        match &self.service {
            ServiceImpl::LowLevel(svc) => {
                svc.on_status_notify(bundle_id, from, kind, reason, timestamp)
                    .await
            }
            ServiceImpl::Application(app) => {
                app.on_status_notify(bundle_id, from, kind, reason, timestamp)
                    .await
            }
        }
    }
}

impl PartialEq for Service {
    fn eq(&self, other: &Self) -> bool {
        self.service_id == other.service_id
    }
}

impl Eq for Service {}

impl PartialOrd for Service {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Service {
    fn cmp(&self, other: &Self) -> Ordering {
        self.service_id.cmp(&other.service_id)
    }
}

impl Hash for Service {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.service_id.hash(state);
    }
}

impl Debug for Service {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("Service")
            .field("eid", &self.service_id)
            .finish_non_exhaustive()
    }
}
