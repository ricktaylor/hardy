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

/// Builds a service against the endpoint the BPA settles on.
///
/// A service crate exposes its own factory, such as `Echo::factory()`, so
/// what a service needs stays with the service that knows it. One with
/// nothing to carry is written with [`application_factory_fn`].
pub trait ApplicationFactory: Send {
    /// The service this factory builds.
    type Component: Application + 'static;

    /// Builds the service at the endpoint the BPA settled.
    ///
    /// Wiring only: no I/O, no spawned tasks, and no use of `cx.sink`. The
    /// service does not run until [`Application::start`], so a constructor
    /// that opens a file works at the runtime door and races storage
    /// recovery at the build-time one.
    ///
    /// `Err` means the settled endpoint is one this service cannot work
    /// at: the service's half of the negotiation.
    fn build(self, cx: ApplicationContext) -> Result<Arc<Self::Component>>;
}

/// A [`ApplicationFactory`] from a closure, for a service whose construction needs
/// nothing but its context.
///
/// ```ignore
/// service::factory_fn(|cx| Ok(Arc::new(MyService::new(cx))))
/// ```
pub fn application_factory_fn<C, F>(build: F) -> impl ApplicationFactory<Component = C>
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
    type Component = C;

    fn build(self, cx: ApplicationContext) -> Result<Arc<C>> {
        (self.0)(cx)
    }
}

/// A [`ApplicationFactory`] erased for [`Registrar`](super::Registrar), which is
/// dyn-compatible and so cannot carry one.
///
/// A factory's one capability needs no dispatch once the associated type
/// is gone: the constructor becomes a closure.
/// [`RegistrarExt::register_application`] erases for the caller, so this type
/// is only named by a `Registrar` implementation.
///
/// [`RegistrarExt::register_application`]: super::RegistrarExt::register_application
pub struct BoxApplicationFactory<'a>(
    Box<dyn FnOnce(ApplicationContext) -> Result<Arc<dyn Application>> + Send + 'a>,
);

impl<'a> BoxApplicationFactory<'a> {
    /// Erases `factory`.
    pub fn new<F: ApplicationFactory + 'a>(factory: F) -> Self {
        Self(Box::new(|cx| {
            factory
                .build(cx)
                .map(|service| service as Arc<dyn Application>)
        }))
    }

    // Erases `factory`, leaving the service it builds in `slot` so
    // `RegistrarExt::register_application` can hand the concrete type back
    // without a downcast.
    pub(crate) fn capturing<F: ApplicationFactory + 'a>(
        factory: F,
        slot: &'a mut Option<Arc<F::Component>>,
    ) -> Self {
        Self(Box::new(|cx| {
            let service = factory.build(cx)?;
            *slot = Some(service.clone());
            Ok(service)
        }))
    }

    /// Builds the service, as [`ApplicationFactory::build`] does.
    pub fn build(self, cx: ApplicationContext) -> Result<Arc<dyn Application>> {
        (self.0)(cx)
    }
}

impl Debug for BoxApplicationFactory<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("BoxFactory").finish_non_exhaustive()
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
    /// The service this factory builds.
    type Component: Service + 'static;

    /// Builds the service at the endpoint the BPA settled.
    ///
    /// Wiring only: no I/O, no spawned tasks, and no use of `cx.sink`. The
    /// service does not run until [`Service::start`], so a constructor
    /// that opens a file works at the runtime door and races storage
    /// recovery at the build-time one.
    ///
    /// `Err` means the settled endpoint is one this service cannot work
    /// at: the service's half of the negotiation.
    fn build(self, cx: ServiceContext) -> Result<Arc<Self::Component>>;
}

/// A [`ServiceFactory`] from a closure, for a service whose construction needs
/// nothing but its context.
///
/// ```ignore
/// service_factory_fn(|cx| Ok(Arc::new(MyService::new(cx))))
/// ```
pub fn service_factory_fn<C, F>(build: F) -> impl ServiceFactory<Component = C>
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
    type Component = C;

    fn build(self, cx: ServiceContext) -> Result<Arc<C>> {
        (self.0)(cx)
    }
}

/// A [`ServiceFactory`] erased for [`Registrar`](crate::service::Registrar),
/// which is dyn-compatible and so cannot carry one.
///
/// A factory's one capability needs no dispatch once the associated type
/// is gone: the constructor becomes a closure.
/// [`RegistrarExt::register_service`] erases for the caller, so this
/// type is only named by a `Registrar` implementation.
///
/// [`RegistrarExt::register_service`]: crate::service::RegistrarExt::register_service
pub struct BoxServiceFactory<'a>(
    Box<dyn FnOnce(ServiceContext) -> Result<Arc<dyn Service>> + Send + 'a>,
);

impl<'a> BoxServiceFactory<'a> {
    /// Erases `factory`.
    pub fn new<F: ServiceFactory + 'a>(factory: F) -> Self {
        Self(Box::new(|cx| {
            factory.build(cx).map(|service| service as Arc<dyn Service>)
        }))
    }

    // Erases `factory`, leaving the service it builds in `slot` so
    // `RegistrarExt::register_service` can hand the concrete type back
    // without a downcast.
    pub(crate) fn capturing<F: ServiceFactory + 'a>(
        factory: F,
        slot: &'a mut Option<Arc<F::Component>>,
    ) -> Self {
        Self(Box::new(|cx| {
            let service = factory.build(cx)?;
            *slot = Some(service.clone());
            Ok(service)
        }))
    }

    /// Builds the service, as [`ServiceFactory::build`] does.
    pub fn build(self, cx: ServiceContext) -> Result<Arc<dyn Service>> {
        (self.0)(cx)
    }
}

impl Debug for BoxServiceFactory<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("BoxFactory").finish_non_exhaustive()
    }
}
