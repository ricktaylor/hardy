//! The BPA side of the four APIs, for a host to mount on its own tonic
//! transport.
//!
//! Each `*ServiceImpl` implements the generated tonic trait of one API over a
//! [`BpaRegistration`](hardy_bpa::bpa::BpaRegistration), and a remote
//! component registers with the BPA as a local one does. A host creates each
//! with the BPA and a [`TaskPool`](hardy_async::TaskPool), wraps it in the
//! generated server type with `into_server`, which applies the message size
//! bounds of the wire contract, and adds it to a `tonic::transport::Server`.
//! Every `Subscribe` runs as a session task on the pool, and shutting the pool
//! down ends every session.
//!
//! [`Limits`] bounds every wait a client can extend. The BPA offers deliveries
//! and forwardings one at a time per endpoint or peer, so a client that stops
//! answering stalls a queue rather than one bundle; a limit that elapses closes
//! the session, and the BPA keeps the bundle to offer it again.
//!
//! # Examples
//!
//! Serving all four APIs of one BPA:
//!
//! ```no_run
//! use std::sync::Arc;
//!
//! use hardy_async::TaskPool;
//! use hardy_bpa::bpa::Bpa;
//! use hardy_proto::server::{
//!     ApplicationServiceImpl, ClaServiceImpl, Limits, RoutingServiceImpl,
//!     ServiceServiceImpl,
//! };
//! use tonic::transport::Server;
//!
//! # async fn run(bpa: Arc<Bpa>) -> Result<(), Box<dyn std::error::Error>> {
//! let tasks = TaskPool::new();
//! let limits = Limits::default();
//! let application =
//!     ApplicationServiceImpl::with_limits(bpa.clone(), tasks.clone(), limits);
//! let service =
//!     ServiceServiceImpl::with_limits(bpa.clone(), tasks.clone(), limits);
//! let cla = ClaServiceImpl::with_limits(bpa.clone(), tasks.clone(), limits);
//! let routing = RoutingServiceImpl::with_limits(bpa, tasks.clone(), limits);
//!
//! Server::builder()
//!     .add_service(application.into_server())
//!     .add_service(service.into_server())
//!     .add_service(cla.into_server())
//!     .add_service(routing.into_server())
//!     .serve("[::1]:50051".parse()?)
//!     .await?;
//!
//! tasks.shutdown().await;
//! # Ok(())
//! # }
//! ```

mod announce;
mod services;
mod status;

pub use self::services::{
    cla::ClaServiceImpl,
    endpoint::{application::ApplicationServiceImpl, service::ServiceServiceImpl},
    routing::RoutingServiceImpl,
};
pub use crate::limits::{
    CLA_SESSION_FOOTPRINT, Limits, MAX_INBOUND_TRANSFERS, MAX_OUTBOUND_FORWARDINGS,
    MAX_SERVER_MESSAGE_SIZE, SESSION_FOOTPRINT,
};
