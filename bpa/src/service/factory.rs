//! Constructing a service.

use core::fmt::{self, Debug, Formatter};

use hardy_bpv7::eid::Eid;

use super::{Application, ApplicationSink, Result, Service, ServiceSink};
use crate::Arc;

/// Everything the BPA hands a service at construction.
#[non_exhaustive]
pub struct ApplicationContext {
    /// The channel back to the BPA, for the service's whole active
    /// lifetime.
    pub sink: Arc<dyn ApplicationSink>,

    /// The endpoint the service is registered at, and the source of every
    /// bundle it sends.
    ///
    /// The one value the BPA settles for a service: an embedder naming a
    /// service number gets that number resolved against the node's
    /// identities, and one naming none gets an allocated number.
    pub endpoint: Eid,
}

impl ApplicationContext {
    /// Mints a context. The BPA does this; a service receives one.
    pub fn new(sink: Arc<dyn ApplicationSink>, endpoint: Eid) -> Self {
        Self { sink, endpoint }
    }
}

impl Debug for ApplicationContext {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("Context")
            .field("endpoint", &self.endpoint)
            .finish_non_exhaustive()
    }
}

/// Builds a payload-only service against the endpoint the BPA settles on.
///
/// A service crate exposes its own factory, such as `Echo::factory()`, so
/// what a service needs stays with the service that knows it. One with
/// nothing to carry is written with [`application_factory_fn`].
pub trait ApplicationFactory: Send {
    /// Builds the service at the endpoint the BPA settled.
    ///
    /// Wiring only: no I/O, no spawned tasks, and no use of `cx.sink`.
    /// Opening a file belongs in [`Application::on_register`], which the BPA
    /// calls as soon as this returns.
    ///
    /// `Err` means the settled endpoint is one this service cannot work
    /// at: the service's half of the negotiation.
    fn build(self: Box<Self>, cx: ApplicationContext) -> Result<Arc<dyn Application>>;
}

// An erased factory is a factory, so a `Box<dyn ApplicationFactory>`
// chosen at run time declares like a concrete one.
impl<F: ApplicationFactory + ?Sized> ApplicationFactory for Box<F> {
    fn build(self: Box<Self>, cx: ApplicationContext) -> Result<Arc<dyn Application>> {
        (*self).build(cx)
    }
}

/// An [`ApplicationFactory`] from a closure, for a service whose
/// construction needs nothing but its context.
///
/// ```ignore
/// service::application_factory_fn(|cx| Ok(Arc::new(MyService::new(cx))))
/// ```
pub fn application_factory_fn<C, F>(build: F) -> impl ApplicationFactory
where
    C: Application + 'static,
    F: FnOnce(ApplicationContext) -> Result<Arc<C>> + Send,
{
    ApplicationFactoryFn(build)
}

struct ApplicationFactoryFn<F>(F);

impl<C, F> ApplicationFactory for ApplicationFactoryFn<F>
where
    C: Application + 'static,
    F: FnOnce(ApplicationContext) -> Result<Arc<C>> + Send,
{
    fn build(self: Box<Self>, cx: ApplicationContext) -> Result<Arc<dyn Application>> {
        (self.0)(cx).map(|service| service as Arc<dyn Application>)
    }
}

/// Everything the BPA hands a whole-bundle service at construction.
#[non_exhaustive]
pub struct ServiceContext {
    /// The channel back to the BPA, for the service's whole active
    /// lifetime.
    pub sink: Arc<dyn ServiceSink>,

    /// The endpoint the service is registered at, and the source of every
    /// bundle it sends.
    ///
    /// The one value the BPA settles for a service: an embedder naming a
    /// service number gets that number resolved against the node's
    /// identities, and one naming none gets an allocated number.
    pub endpoint: Eid,
}

impl ServiceContext {
    /// Mints a context. The BPA does this; a service receives one.
    pub fn new(sink: Arc<dyn ServiceSink>, endpoint: Eid) -> Self {
        Self { sink, endpoint }
    }
}

impl Debug for ServiceContext {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("Context")
            .field("endpoint", &self.endpoint)
            .finish_non_exhaustive()
    }
}

/// Builds a whole-bundle service against the endpoint the BPA settles on.
///
/// A service crate exposes its own factory, such as `Echo::factory()`, so
/// what a service needs stays with the service that knows it. One with
/// nothing to carry is written with [`service_factory_fn`].
pub trait ServiceFactory: Send {
    /// Builds the service at the endpoint the BPA settled.
    ///
    /// Wiring only: no I/O, no spawned tasks, and no use of `cx.sink`.
    /// Opening a file belongs in [`Service::on_register`], which the BPA
    /// calls as soon as this returns.
    ///
    /// `Err` means the settled endpoint is one this service cannot work
    /// at: the service's half of the negotiation.
    fn build(self: Box<Self>, cx: ServiceContext) -> Result<Arc<dyn Service>>;
}

// An erased factory is a factory, so a `Box<dyn ServiceFactory>` chosen
// at run time declares like a concrete one.
impl<F: ServiceFactory + ?Sized> ServiceFactory for Box<F> {
    fn build(self: Box<Self>, cx: ServiceContext) -> Result<Arc<dyn Service>> {
        (*self).build(cx)
    }
}

/// A [`ServiceFactory`] from a closure, for a service whose construction
/// needs nothing but its context.
///
/// ```ignore
/// service::service_factory_fn(|cx| Ok(Arc::new(MyService::new(cx))))
/// ```
pub fn service_factory_fn<C, F>(build: F) -> impl ServiceFactory
where
    C: Service + 'static,
    F: FnOnce(ServiceContext) -> Result<Arc<C>> + Send,
{
    ServiceFactoryFn(build)
}

struct ServiceFactoryFn<F>(F);

impl<C, F> ServiceFactory for ServiceFactoryFn<F>
where
    C: Service + 'static,
    F: FnOnce(ServiceContext) -> Result<Arc<C>> + Send,
{
    fn build(self: Box<Self>, cx: ServiceContext) -> Result<Arc<dyn Service>> {
        (self.0)(cx).map(|service| service as Arc<dyn Service>)
    }
}
