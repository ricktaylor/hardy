use hardy_bpv7::eid::Eid;
#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub(crate) mod action;
pub(crate) mod agent;
pub(crate) mod rib;

pub use self::action::RouteAction;
pub use self::agent::{Agent, Context, Factory, Sink, StaticAgent, factory_fn};

pub(crate) use self::rib::{Decision, DispatchAction, Rib, RibSnapshot, RoutingKey};

/// A specialized `Result` type for routing agent operations.
pub type Result<T> = core::result::Result<T, Error>;

/// Errors that can occur during routing agent operations.
#[derive(Debug, Error)]
pub enum Error {
    /// Another agent is already registered under this name.
    #[error("A routing agent named {0} is already registered")]
    DuplicateName(String),

    /// An agent of this name is still unregistering. The name is released
    /// once that completes, so the registration may be retried.
    #[error("The routing agent named {0} is unregistering")]
    Unregistering(String),

    /// The connection to the BPA has been lost.
    #[error("The sink is disconnected")]
    Disconnected,

    /// A route was rejected because the next-hop is the null endpoint.
    #[error("Route via null next-hop rejected")]
    NullNextHop,

    /// A route was rejected because the next-hop resolves to the local node.
    #[error("Route via own node {0} rejected")]
    ViaOwnNode(Eid),

    /// An internal error occurred.
    #[error(transparent)]
    Internal(#[from] Box<dyn core::error::Error + Send + Sync>),
}

/// The identity of a routing table: the table half of a bundle's
/// `{table, key}` routing inputs, which a Classifier writes through
/// [`MetadataDelta::route_table`](crate::filter::slots::MetadataDelta::route_table).
///
/// Opaque while only the default table exists, so [`TableId::DEFAULT`] is
/// the one table an embedder can name. How tables are named, and who
/// creates them, is an open question of the tables design
/// (`docs/routing_table_redesign.md`, "Open questions"); this type is where
/// the answer lands.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize), serde(transparent))]
pub struct TableId(u32);

impl TableId {
    /// The default table: the one an unset `route_table` selects.
    pub const DEFAULT: Self = Self(0);

    /// A table by numeric id, for the crate's tests.
    #[cfg(test)]
    pub(crate) const fn new(id: u32) -> Self {
        Self(id)
    }
}
