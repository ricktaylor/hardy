mod cla;
mod eid;
mod service;

#[cfg(test)]
mod test;

use arbitrary::Arbitrary;
use core::num::NonZeroUsize;
use hardy_bpa::bpa::BpaRegistration as _;
use std::sync::{Arc, Mutex};

/// Where a component's factory leaves the sink the BPA hands it.
///
/// Registration answers with nothing, so this is how the driver reaches
/// the way into the BPA that the component it registered was given: the
/// factory fills the slot as the BPA builds the component, and the driver
/// empties it as soon as registration returns.
pub struct SinkSlot<T: ?Sized>(Mutex<Option<Arc<T>>>);

impl<T: ?Sized> SinkSlot<T> {
    pub fn empty() -> Arc<Self> {
        Arc::new(Self(Mutex::new(None)))
    }

    pub fn fill(&self, sink: &Arc<T>) {
        *self.0.lock().expect("no task panics holding this") = Some(sink.clone());
    }

    /// # Panics
    ///
    /// Panics unless the factory has run, which a successful registration
    /// does before it returns.
    pub fn take(&self) -> Arc<T> {
        self.0
            .lock()
            .expect("no task panics holding this")
            .take()
            .expect("the registration built the component")
    }
}

#[derive(Arbitrary)]
enum Msg {
    Cla(cla::RandomBundle),
    ClaBytes(Vec<u8>),
    Service(service::Msg),
    // TODO: Implement Msg::TickTimer to advance mock clock and test expiry logic.
    // TODO: Implement Msg::UpdateRoute to test dynamic routing changes during processing.
}

fn get_runtime() -> &'static tokio::runtime::Runtime {
    static RT: std::sync::OnceLock<(tokio::runtime::Runtime, hardy_otel::OtelGuard)> =
        std::sync::OnceLock::new();
    &RT.get_or_init(|| {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();

        let guard = rt.block_on(async {
            hardy_otel::init(
                env!("CARGO_PKG_NAME"),
                env!("CARGO_PKG_VERSION"),
                tracing::Level::INFO,
            )
        });
        (rt, guard)
    })
    .0
}

#[allow(unused)]
async fn new_bpa(testname: &str) -> hardy_bpa::bpa::Bpa {
    let path = std::env::temp_dir().join("hardy-fuzz").join(testname);

    let mut builder = hardy_bpa::bpa::Bpa::builder()
        .status_reports(true)
        .lru_capacity(NonZeroUsize::new(16).unwrap())
        .node_ids(
            [hardy_bpv7::eid::NodeId::Ipn(hardy_bpv7::eid::IpnNodeId {
                allocator_id: 0,
                node_number: 1,
            })]
            .as_slice()
            .try_into()
            .unwrap(),
        );

    // Bundle storage
    cfg_select! {
        feature = "localdisk-storage" => {
            builder = builder.bundle_storage(std::sync::Arc::new(
                hardy_localdisk_storage::LocalDiskStorage::new(
                    Some(path.join("localdisk")),
                    Some(false),
                    true,
                ),
            ));
        }
        _ => {
            builder = builder.bundle_storage(std::sync::Arc::new(
                hardy_bpa::storage::BundleMemStorage::new(
                    core::num::NonZero::new(1_048_576), // 1 MB
                    core::num::NonZero::new(4),
                ),
            ));
        }
    }

    // Metadata storage
    cfg_select! {
        feature = "sqlite-storage" => {
            builder = builder.metadata_storage(std::sync::Arc::new(
                hardy_sqlite_storage::SqliteStorage::new(
                    Some(path.clone()),
                    Some("sqlite-storage.db".to_string()),
                    true,
                ),
            ));
        }
        feature = "postgres-storage" => {
            builder = builder.metadata_storage(std::sync::Arc::new(
                hardy_postgres_storage::PostgresStorage::builder()
                    .database_url("postgres://hardy:hardy@localhost:5432/hardy")
                    .build(true)
                    .await
                    .expect("Failed to create postgres metadata storage"),
            ));
        }
        _ => {
            builder = builder.metadata_storage(std::sync::Arc::new(
                hardy_bpa::storage::MetadataMemStorage::new(core::num::NonZero::new(256)),
            ));
        }
    }

    let bpa = builder.build();

    bpa.start(cfg_select! {
        all(feature = "localdisk-storage", feature = "sqlite-storage") => true,
        _ => false,
    })
    .await;

    #[cfg(feature = "file-cla")]
    {
        let factory = hardy_file_cla::Cla::factory(&hardy_file_cla::Config {
            outbox: None,
            peers: [("ipn:0.3.0".parse().unwrap(), path.join("inbox"))].into(),
        })
        .expect("Failed to create file CLA");
        bpa.register_cla("file-cla", Box::new(factory))
            .await
            .expect("Failed to register CLA");
    }

    bpa
}

impl Msg {
    fn send(self) {
        static PIPE: std::sync::OnceLock<flume::Sender<Msg>> = std::sync::OnceLock::new();
        PIPE.get_or_init(|| {
            let (tx, rx) = flume::bounded::<Msg>(0);

            get_runtime().spawn(async move {
                let bpa = new_bpa("fuzz").await;

                let cla_slot = SinkSlot::empty();
                bpa.register_cla("fuzz", Box::new(cla::NullCla::factory(cla_slot.clone())))
                    .await
                    .expect("Failed to register CLA");
                let cla = cla_slot.take();

                // Load static routes
                bpa.register_routing_agent(
                    "fuzz",
                    Box::new(hardy_bpa::routing::StaticAgent::factory(&[
                        (
                            "ipn:*.*".parse().unwrap(),
                            hardy_bpa::routing::RouteAction::Via("ipn:0.2.0".parse().unwrap()),
                            30,
                        ),
                        (
                            "dtn://drop/**".parse().unwrap(),
                            hardy_bpa::routing::RouteAction::Drop(Some(
                                hardy_bpv7::status_report::ReasonCode::NoKnownRouteToDestinationFromHere,
                            )),
                            50,
                        ),
                        (
                            "dtn://drop2/**".parse().unwrap(),
                            hardy_bpa::routing::RouteAction::Drop(None),
                            50,
                        ),
                        (
                            "dtn://**/**".parse().unwrap(),
                            hardy_bpa::routing::RouteAction::Reflect,
                            100,
                        ),
                    ])),
                )
                .await
                .expect("Failed to register routing agent");

                let service_slot = SinkSlot::empty();
                bpa.register_application(
                    Some(hardy_bpv7::eid::Service::Ipn(1)),
                    Box::new(service::PipeService::factory(service_slot.clone())),
                )
                .await
                .expect("Failed to register service");
                let service = service_slot.take();

                // Now pull from the channel
                while let Ok(msg) = rx.recv_async().await {
                    match msg {
                        Msg::Cla(bundle) => {
                            if let Ok(mut b) = bundle.into_bundle() {
                                _ = cla.dispatch(None, None, &mut b).await;
                            }
                        }
                        Msg::ClaBytes(bytes) => {
                            let mut b: hardy_bpa::Bytes = bytes.into();
                            _ = cla.dispatch(None, None, &mut b).await;
                        }
                        Msg::Service(msg) => {
                            _ = service
                                .send(
                                    msg.destination.0,
                                    msg.payload.into(),
                                    msg.lifetime,
                                    msg.flags.map(Into::into),
                                )
                                .await;
                        }
                    }
                }

                bpa.shutdown().await;
            });

            tx
        })
        .send(self)
        .expect("Send failed")
    }
}

pub fn send_random(data: &[u8]) -> bool {
    if let Ok(msg) = Msg::arbitrary(&mut arbitrary::Unstructured::new(data)) {
        msg.send();
        true
    } else {
        false
    }
}

pub fn send_bundle(data: &[u8]) {
    Msg::ClaBytes(data.to_vec()).send()
}
