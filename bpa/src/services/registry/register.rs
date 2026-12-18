use alloc::{boxed::Box, vec::Vec};

use hardy_async::{closeable::Receiver, sync::spin::Once};
// `Service` is this registry's record; the EID service number is aliased.
use hardy_bpv7::eid::{Eid, Service as ServiceId};
use tracing::info;

use super::{Service, ServiceImpl, ServiceRegistry, Sink, SinkHandle};
use crate::{
    Arc,
    bundle::Bundle,
    dispatcher::Dispatcher,
    node_ids::{NodeIds, service_is_admin_endpoint},
    routing::Rib,
    services::{
        ApplicationContext, ApplicationEndpoint, Error, Result, ServiceContext, ServiceEndpoint,
        factory::BoxFactory,
    },
};

/// One endpoint of a registration being built: its id, its resolved EID and
/// the sink the factory and `on_register` share.
struct Pending {
    service_id: ServiceId,
    eid: Eid,
    sink: Arc<Sink>,
}

impl ServiceRegistry {
    /// Registers the component `factory` builds on every id in
    /// `service_ids`, returning the EIDs in `service_ids` order.
    ///
    /// A single id is a set of one. The ids are claimed together, all or
    /// none, before the factory runs.
    pub(super) async fn register(
        self: &Arc<Self>,
        service_ids: &[ServiceId],
        factory: BoxFactory,
        node_ids: &NodeIds,
        rib: &Arc<Rib>,
        dispatcher: &Arc<Dispatcher>,
    ) -> Result<Vec<Eid>> {
        let eids = resolve_endpoints(service_ids, node_ids)?;
        if let Err(taken) = self.services.claim_all(service_ids) {
            return Err(Error::ServiceIdInUse(taken.to_string()));
        }

        let pending: Vec<Pending> = service_ids
            .iter()
            .zip(&eids)
            .map(|(service_id, eid)| Pending {
                service_id: service_id.clone(),
                eid: eid.clone(),
                sink: self.sink(eid, rib, dispatcher),
            })
            .collect();
        let service =
            build(factory, &pending).inspect_err(|_| self.services.release_all(service_ids))?;

        let registrations = self.publish(service, &pending, dispatcher)?;
        for ((registration, rx), endpoint) in registrations.into_iter().zip(pending) {
            endpoint
                .sink
                .service
                .call_once(|| Arc::downgrade(&registration));
            self.activate(registration, rx, endpoint.sink, rib, dispatcher)
                .await;
        }
        Ok(eids)
    }

    fn sink(
        self: &Arc<Self>,
        eid: &Eid,
        rib: &Arc<Rib>,
        dispatcher: &Arc<Dispatcher>,
    ) -> Arc<Sink> {
        Arc::new(Sink {
            service: Once::new(),
            eid: eid.clone(),
            registry: self.clone(),
            rib: rib.clone(),
            dispatcher: dispatcher.clone(),
        })
    }

    /// Files one built registration per endpoint against the claims, all or
    /// none.
    ///
    /// Nothing reachable is ever half-built: every endpoint's registration is
    /// constructed complete and only then filed against its claim, so the RIB
    /// only sees a deliverable service. Each channel's creation-time poll
    /// recovers any DeliverPending bundles left by an earlier registration at
    /// the same EID.
    fn publish(
        &self,
        service: ServiceImpl,
        pending: &[Pending],
        dispatcher: &Arc<Dispatcher>,
    ) -> Result<Vec<(Arc<Service>, Receiver<Bundle>)>> {
        let registrations: Vec<_> = pending
            .iter()
            .map(|endpoint| {
                let (tx, rx) = dispatcher.new_delivery_channel(&endpoint.eid);
                let registration = Service::new(
                    service.clone(),
                    endpoint.service_id.clone(),
                    endpoint.eid.clone(),
                    tx,
                );
                (registration, rx)
            })
            .collect();
        let entries = registrations
            .iter()
            .map(|(registration, _)| (registration.service_id.clone(), registration.clone()))
            .collect();
        if !self.services.file_all(entries) {
            // A shutdown took the claims while the factory ran. Close the
            // unreached registrations' channels: each spawned its storage
            // poller at creation, and dropping the sender does not close it.
            for (registration, _) in &registrations {
                registration.close_queue();
            }
            let ids: Vec<_> = pending.iter().map(|p| p.service_id.clone()).collect();
            self.services.release_all(&ids);
            return Err(Error::Disconnected);
        }
        Ok(registrations)
    }

    /// Starts one published registration's delivery queue, adds its route,
    /// then calls `on_register` with its own sink.
    async fn activate(
        self: &Arc<Self>,
        service: Arc<Service>,
        rx: Receiver<Bundle>,
        sink: Arc<Sink>,
        rib: &Arc<Rib>,
        dispatcher: &Arc<Dispatcher>,
    ) {
        let eid = service.eid().clone();
        dispatcher.start_delivery_queue(service.clone(), rx);

        let _ = rib.add_service(eid.clone(), service.clone()).await;

        let handle = Box::new(SinkHandle(sink));
        match &service.service {
            ServiceImpl::LowLevel(s) => s.on_register(&eid, handle).await,
            ServiceImpl::Application(a) => a.on_register(&eid, handle).await,
        }
        // The post-registration poll is spawned, never awaited inline: a
        // sink whose event buffer drains only after registration returns —
        // the gRPC-bridge shape — would deadlock registration against its
        // own announcements. Overlapping polls are safe: the poll claims
        // each bundle out of WaitingForService with a status CAS.
        {
            let dispatcher = dispatcher.clone();
            let eid = eid.clone();
            hardy_async::spawn!(self.tasks, "post_registration_poll", async move {
                dispatcher.poll_service_waiting(&eid).await;
            });
        }
        metrics::gauge!("bpa.service.registered").increment(1.0);
        info!(%eid, "registered service");
    }
}

fn build(factory: BoxFactory, pending: &[Pending]) -> Result<ServiceImpl> {
    Ok(match factory {
        BoxFactory::Service(build) => {
            let endpoints = pending
                .iter()
                .map(|p| ServiceEndpoint {
                    eid: p.eid.clone(),
                    sink: p.sink.clone(),
                })
                .collect();
            ServiceImpl::LowLevel(build(ServiceContext::new(endpoints))?)
        }
        BoxFactory::Application(build) => {
            let endpoints = pending
                .iter()
                .map(|p| ApplicationEndpoint {
                    eid: p.eid.clone(),
                    sink: p.sink.clone(),
                })
                .collect();
            ServiceImpl::Application(build(ApplicationContext::new(endpoints))?)
        }
    })
}

/// Resolves each id of a registration to its EID, refusing the set if it is
/// empty, or if any id is the administrative endpoint, has no node id for
/// its scheme, or appears twice.
pub(super) fn resolve_endpoints(service_ids: &[ServiceId], node_ids: &NodeIds) -> Result<Vec<Eid>> {
    if service_ids.is_empty() {
        return Err(Error::NoServiceIds);
    }
    let mut eids = Vec::with_capacity(service_ids.len());
    for (i, service_id) in service_ids.iter().enumerate() {
        if service_is_admin_endpoint(service_id) {
            return Err(Error::AdministrativeEndpoint(service_id.to_string()));
        }
        if service_ids[..i].contains(service_id) {
            return Err(Error::ServiceIdInUse(service_id.to_string()));
        }
        eids.push(node_ids.resolve_eid(service_id)?);
    }
    Ok(eids)
}
