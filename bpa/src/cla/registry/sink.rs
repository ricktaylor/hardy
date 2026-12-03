use super::*;
use crate::{
    dispatcher::Dispatcher,
    stream::{CancellableReceiver, Receiver},
};

/// One registration's channel back to the BPA, shared by the factory's
/// `Context` and the [`SinkHandle`] `on_register` receives. The registration
/// it serves is filed only once the CLA is built, so the back-reference is
/// set then; until it is, the sink returns `Err(Disconnected)`.
pub struct Sink {
    pub cla: Once<Weak<Cla>>,
    pub registry: Arc<ClaRegistry>,
    pub dispatcher: Arc<Dispatcher>,
}

impl Sink {
    fn cla(&self) -> Option<Arc<Cla>> {
        self.cla.get().and_then(Weak::upgrade)
    }
}

#[async_trait]
impl cla::Sink for Sink {
    async fn unregister(&self) {
        if let Some(cla) = self.cla() {
            self.registry.unregister(cla).await;
        }
    }

    async fn dispatch(
        &self,
        peer_node: Option<&NodeId>,
        peer_addr: Option<&ClaAddress>,
        stream: &mut dyn Receiver<Segment>,
    ) -> Result<Acceptance> {
        let cla = self.cla().ok_or(Error::Disconnected)?;

        // A CLA that unregisters mid-stream must not land its bundle. The
        // token races every pull, even behind a stalled producer; racing it
        // here keeps the dispatcher's stream consumers registration-agnostic.
        let mut stream = CancellableReceiver {
            inner: stream,
            token: cla.cancel.clone(),
        };
        let verdict = self
            .dispatcher
            .receive_bundle(cla.name.clone(), peer_node, peer_addr, &mut stream)
            .await;

        // A refusal caused by that teardown is not a verdict on the bundle
        // — the registration died. Report the dead sink instead, so the CLA
        // does not mistake its own unregistration for a per-bundle refusal.
        if matches!(verdict, Acceptance::Refused) && cla.cancel.is_cancelled() {
            return Err(Error::Disconnected);
        }
        Ok(verdict)
    }

    async fn add_peer(&self, cla_addr: ClaAddress, node_ids: &[NodeId]) -> Result<bool> {
        let cla = self.cla().ok_or(Error::Disconnected)?;
        Ok(self
            .registry
            .add_peer(cla, self.dispatcher.clone(), cla_addr, node_ids)
            .await)
    }

    async fn remove_peer(&self, cla_addr: &ClaAddress) -> Result<bool> {
        Ok(self
            .registry
            .remove_peer(self.cla().ok_or(Error::Disconnected)?, cla_addr)
            .await)
    }

    async fn transfer_outcome(&self, bundle_id: &Id, outcome: TransferOutcome) -> Result<()> {
        let cla = self.cla().ok_or(Error::Disconnected)?;
        self.dispatcher
            .transfer_outcome(&cla, bundle_id, outcome)
            .await;
        Ok(())
    }
}

// Dropping the last `Arc<Sink>` is the CLA asking to leave.
impl Drop for Sink {
    fn drop(&mut self) {
        if let Some(cla) = self.cla() {
            let registry = self.registry.clone();
            hardy_async::spawn!(self.registry.tasks, "cla_drop_cleanup", async move {
                registry.unregister(cla).await;
            });
        }
    }
}

/// What `on_register` receives: one more owner of the shared [`Sink`].
pub struct SinkHandle(pub Arc<Sink>);

#[async_trait]
impl cla::Sink for SinkHandle {
    async fn unregister(&self) {
        self.0.unregister().await
    }

    async fn dispatch(
        &self,
        peer_node: Option<&NodeId>,
        peer_addr: Option<&ClaAddress>,
        stream: &mut dyn Receiver<Segment>,
    ) -> Result<Acceptance> {
        self.0.dispatch(peer_node, peer_addr, stream).await
    }

    async fn add_peer(&self, cla_addr: ClaAddress, node_ids: &[NodeId]) -> Result<bool> {
        self.0.add_peer(cla_addr, node_ids).await
    }

    async fn remove_peer(&self, cla_addr: &ClaAddress) -> Result<bool> {
        self.0.remove_peer(cla_addr).await
    }

    async fn transfer_outcome(&self, bundle_id: &Id, outcome: TransferOutcome) -> Result<()> {
        self.0.transfer_outcome(bundle_id, outcome).await
    }
}
