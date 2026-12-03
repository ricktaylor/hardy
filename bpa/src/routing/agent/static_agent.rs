use core::fmt;

use hardy_async::sync::spin::Once;
use hardy_bpv7::eid::NodeId;
use hardy_eid_patterns::EidPattern;
use tracing::warn;

use super::{RoutingAgent, RoutingSink};
use crate::{async_trait, routing::action::RouteAction};

/// A routing agent that installs a fixed set of routes on registration.
///
/// # Examples
///
/// ```no_run
/// use std::sync::Arc;
///
/// use hardy_bpa::routing::{RouteAction, StaticRoutingAgent};
///
/// # use hardy_bpa::bpa::BpaRegistration;
/// # async fn example(bpa: &hardy_bpa::bpa::Bpa) -> Result<(), hardy_bpa::Error> {
/// let agent = Arc::new(StaticRoutingAgent::new(&[
///     ("ipn:*.*".parse()?, RouteAction::Via("ipn:0.2.0".parse()?), 30),
///     ("dtn://drop/**".parse()?, RouteAction::Drop(None), 50),
/// ]));
/// bpa.register_routing_agent("static".to_string(), agent).await?;
/// # Ok(())
/// # }
/// ```
pub struct StaticRoutingAgent {
    routes: Vec<(EidPattern, RouteAction, u32)>,
    sink: Once<Box<dyn RoutingSink>>,
}

impl fmt::Debug for StaticRoutingAgent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StaticRoutingAgent")
            .field("routes", &self.routes)
            .field("registered", &self.sink.is_completed())
            .finish()
    }
}

impl StaticRoutingAgent {
    /// Creates an agent installing each `(pattern, action, priority)` route.
    pub fn new(routes: &[(EidPattern, RouteAction, u32)]) -> Self {
        Self {
            routes: routes.to_vec(),
            sink: Once::new(),
        }
    }
}

#[async_trait]
impl RoutingAgent for StaticRoutingAgent {
    async fn on_register(&self, sink: Box<dyn RoutingSink>, _node_ids: &[NodeId]) {
        for (pattern, action, priority) in &self.routes {
            if let Err(e) = sink
                .add_route(pattern.clone(), action.clone(), *priority)
                .await
            {
                warn!("Rejected route {pattern} => {action}: {e}");
            }
        }
        self.sink.call_once(|| sink);
    }

    async fn on_unregister(&self) {}
}
