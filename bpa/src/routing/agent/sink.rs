use hardy_eid_patterns::EidPattern;

use super::{Error, Result};
use crate::{
    Arc, Weak, async_trait,
    routing::{action::RouteAction, rib::Rib},
};

/// The BPA's sink for one routing agent.
///
/// The reference to the RIB is `Weak`: `Bpa` owns the RIB for the life of
/// the BPA, so an `Arc` here would only form a reference cycle through the
/// agent that holds this sink, and a cycle of `Arc`s is never dropped. A
/// failed upgrade is [`Error::Disconnected`], the condition the trait
/// already defines.
pub struct Sink {
    name: String,
    rib: Weak<Rib>,
}

impl Sink {
    pub fn new(name: String, rib: Weak<Rib>) -> Self {
        Self { name, rib }
    }

    /// Returns the RIB, or [`Error::Disconnected`] once the BPA has shut
    /// down or the agent has unregistered.
    fn rib(&self) -> Result<Arc<Rib>> {
        let rib = self.rib.upgrade().ok_or(Error::Disconnected)?;
        if rib.has_agent(&self.name) {
            Ok(rib)
        } else {
            Err(Error::Disconnected)
        }
    }
}

// This module's `Sink` is the BPA's implementation, so the trait it
// implements stays module-qualified.
#[async_trait]
impl super::Sink for Sink {
    async fn unregister(&self) {
        if let Some(rib) = self.rib.upgrade() {
            rib.unregister_agent(&self.name).await;
        }
    }

    async fn add_route(
        &self,
        pattern: EidPattern,
        action: RouteAction,
        priority: u32,
    ) -> Result<bool> {
        self.rib()?
            .add(pattern, self.name.clone(), action.into(), priority)
            .await
    }

    async fn remove_route(
        &self,
        pattern: &EidPattern,
        action: &RouteAction,
        priority: u32,
    ) -> Result<bool> {
        Ok(self
            .rib()?
            .remove(pattern, &self.name, action.clone().into(), priority)
            .await)
    }
}

impl Drop for Sink {
    fn drop(&mut self) {
        let Some(rib) = self.rib.upgrade() else {
            return;
        };
        if rib.tasks.is_cancelled() || !rib.has_agent(&self.name) {
            return;
        }
        let name = self.name.clone();
        let tasks = rib.tasks.clone();
        hardy_async::spawn!(tasks, "routing_agent_drop_cleanup", async move {
            rib.unregister_agent(&name).await;
        });
    }
}
