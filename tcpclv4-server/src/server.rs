// The TCPCLv4 CLA server: builds the `hardy_tcpclv4` entity from the
// loaded `Config`, registers it with the BPA, and runs until cancelled.

use anyhow::Context as _;
use hardy_async::TaskPool;
use hardy_bpa::bpa::BpaRegistration as _;
use hardy_proto::client::RemoteBpa;
use hardy_tcpclv4::{builder::Tcpclv4Builder, config::Config as ClaConfig};
use tracing::info;

use crate::config::Config;

// The standalone server around a [`hardy_tcpclv4::Tcpclv4`] entity: the
// entity plus what running it needs, with everything between "constructed"
// and "stopped" inside [`run`](Self::run).
pub struct Tcpclv4Server {
    cla_config: ClaConfig,
    bpa_address: String,
    cla_name: String,
    peers: Vec<String>,
    tasks: TaskPool,
}

impl Tcpclv4Server {
    // Takes the loaded configuration apart; nothing is built until
    // [`run`](Self::run), where the BPA builds the entity.
    //
    // `tasks` hosts the server's background tasks; it comes from the
    // composition root, which owns process policy (wiring SIGINT/SIGTERM
    // to the pool's cancellation token via `signal::listen_for_cancel`).
    pub fn new(config: Config, tasks: TaskPool) -> Self {
        Self {
            cla_config: config.cla,
            bpa_address: config.bpa_address,
            cla_name: config.cla_name,
            peers: config.peers,
            tasks,
        }
    }

    // Runs the server to completion: register with the BPA, which builds
    // the entity and has it dial the static peers, then wait for the
    // pool's cancellation token (the composition root wires signals to
    // it) and unregister gracefully.
    pub async fn run(self) -> anyhow::Result<()> {
        // The TLS material is loaded and the listeners are bound as the
        // factory is assembled, so their errors surface before anything
        // reaches the BPA. The static peers are dialed once the BPA has
        // registered the entity.
        let factory = self
            .peers
            .into_iter()
            .fold(Tcpclv4Builder::from(self.cla_config), Tcpclv4Builder::peer)
            .build()
            .context("Failed to create the TCPCLv4 CLA")?;

        info!("Connecting to BPA at {}", self.bpa_address);

        let bpa = RemoteBpa::new(self.bpa_address.clone());
        bpa.register_cla(&self.cla_name, Box::new(factory))
            .await
            .map_err(|e| anyhow::anyhow!("CLA registration failed: {e}"))?;

        info!("CLA {} registered", self.cla_name);

        info!("Started successfully");

        self.tasks.cancel_token().cancelled().await;

        // Leave the network gracefully, in dependency order: unregister
        // from the BPA first, so it stops offering bundles and sweeps this
        // CLA's queues, then wait for the server's remaining tasks to
        // finish.
        bpa.shutdown().await;
        self.tasks.shutdown().await;

        info!("Stopped");

        Ok(())
    }
}
