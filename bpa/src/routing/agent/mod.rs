pub(crate) mod sink;
mod static_agent;

pub use self::static_agent::StaticRoutingAgent;

use hardy_bpv7::eid::{Eid, NodeId};
use hardy_eid_patterns::EidPattern;
use thiserror::Error;

use super::action::RouteAction;
use crate::async_trait;

/// A specialized `Result` type for routing agent operations.
pub type Result<T> = core::result::Result<T, self::Error>;

/// Errors that can occur during routing agent operations.
#[derive(Debug, Error)]
pub enum Error {
    /// An attempt was made to register a routing agent with a name already in use.
    #[error("duplicate routing agent name {0}")]
    AlreadyExists(String),

    /// The connection to the BPA has been lost.
    #[error("the sink is disconnected")]
    Disconnected,

    /// A route was rejected because the next-hop is the null endpoint.
    #[error("route via the null endpoint rejected")]
    NullNextHop,

    /// A route was rejected because the next-hop resolves to the local node.
    #[error("route via own node {0} rejected")]
    ViaOwnNode(Eid),

    /// An error of the agent or the BPA that no other variant describes.
    #[error(transparent)]
    Internal(#[from] Box<dyn core::error::Error + Send + Sync>),
}

/// A routing agent: a push-based producer of routes for the BPA's Routing
/// Information Base (RIB).
///
/// The agent stores the [`RoutingSink`] it receives in
/// [`on_register`](Self::on_register) for its active lifetime. Dropping the
/// sink, or calling [`RoutingSink::unregister`], unregisters the agent and
/// removes its routes; the BPA also unregisters every agent at shutdown.
#[async_trait]
pub trait RoutingAgent: Send + Sync {
    /// Called when the agent is registered. `sink` is its channel to the
    /// RIB, and `node_ids` are the BPA's own node identifiers.
    async fn on_register(&self, sink: Box<dyn RoutingSink>, node_ids: &[NodeId]);

    /// Called when the agent is unregistered, at its own request or at BPA
    /// shutdown; the BPA removes its routes after this returns.
    async fn on_unregister(&self);
}

/// A routing agent's channel to the BPA's RIB.
///
/// The sink attributes every route to the agent's registered name, so an
/// agent can only add and remove its own routes. After the agent is
/// unregistered, every operation returns [`Error::Disconnected`].
#[async_trait]
pub trait RoutingSink: Send + Sync {
    /// Unregisters the agent, as dropping the sink does.
    async fn unregister(&self);

    /// Adds a route; `true` if it was not already present.
    async fn add_route(
        &self,
        pattern: EidPattern,
        action: RouteAction,
        priority: u32,
    ) -> Result<bool>;

    /// Removes the route matching all three fields; `true` if it was found.
    async fn remove_route(
        &self,
        pattern: &EidPattern,
        action: &RouteAction,
        priority: u32,
    ) -> Result<bool>;
}
