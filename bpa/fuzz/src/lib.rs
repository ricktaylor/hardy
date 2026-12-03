mod cla;
mod eid;
mod service;

#[cfg(test)]
mod test;

#[cfg(any(
    not(feature = "localdisk-storage"),
    not(any(feature = "sqlite-storage", feature = "postgres-storage"))
))]
use core::num::NonZero;
use core::num::NonZeroUsize;
use std::{
    env::temp_dir,
    sync::{Arc, OnceLock},
};

use arbitrary::{Arbitrary, Unstructured};
use flume::{Sender, bounded};
#[cfg(not(feature = "localdisk-storage"))]
use hardy_bpa::storage::BundleMemStorage;
#[cfg(not(any(feature = "sqlite-storage", feature = "postgres-storage")))]
use hardy_bpa::storage::MetadataMemStorage;
use hardy_bpa::{
    bpa::{Bpa, BpaRegistration},
    cla::ClaInit,
    routing::{RouteAction, StaticRoutingAgent},
};
use hardy_bpv7::{
    eid::{IpnNodeId, NodeId, Service as ServiceId},
    status_report::ReasonCode,
};
#[cfg(feature = "file-cla")]
use hardy_file_cla::{Cla as FileCla, Config as FileClaConfig};
#[cfg(feature = "localdisk-storage")]
use hardy_localdisk_storage::LocalDiskStorage;
use hardy_otel::OtelGuard;
#[cfg(all(feature = "postgres-storage", not(feature = "sqlite-storage")))]
use hardy_postgres_storage::PostgresStorage;
#[cfg(feature = "sqlite-storage")]
use hardy_sqlite_storage::SqliteStorage;
use tokio::runtime::{Builder, Runtime};
use tracing::Level;

use self::{cla::NullCla, service::PipeService};

#[derive(Arbitrary)]
enum Msg {
    Cla(cla::RandomBundle),
    ClaBytes(Vec<u8>),
    Service(service::Msg),
    // TODO: Implement Msg::TickTimer to advance mock clock and test expiry logic.
    // TODO: Implement Msg::UpdateRoute to test dynamic routing changes during processing.
}

fn runtime() -> &'static Runtime {
    static RT: OnceLock<(Runtime, OtelGuard)> = OnceLock::new();
    &RT.get_or_init(|| {
        let rt = Builder::new_multi_thread().enable_all().build().unwrap();

        let guard = rt.block_on(async {
            hardy_otel::init(
                env!("CARGO_PKG_NAME"),
                env!("CARGO_PKG_VERSION"),
                Level::INFO,
            )
        });
        (rt, guard)
    })
    .0
}

async fn new_bpa(test_name: &str) -> Bpa {
    #[cfg_attr(
        not(any(
            feature = "localdisk-storage",
            feature = "sqlite-storage",
            feature = "file-cla"
        )),
        expect(
            unused_variables,
            reason = "only the on-disk backends and the file CLA take a path"
        )
    )]
    let path = temp_dir().join("hardy-fuzz").join(test_name);

    let mut builder = Bpa::builder()
        .status_reports(true)
        .lru_capacity(NonZeroUsize::new(16).unwrap())
        .node_ids(
            [NodeId::Ipn(IpnNodeId {
                allocator_id: 0,
                node_number: 1,
            })]
            .as_slice()
            .try_into()
            .unwrap(),
        );

    cfg_select! {
        feature = "localdisk-storage" => {
            builder = builder.bundle_storage(Arc::new(LocalDiskStorage::new(
                Some(path.join("localdisk")),
                Some(false),
                true,
            )));
        }
        _ => {
            builder = builder.bundle_storage(Arc::new(BundleMemStorage::new(
                NonZero::new(1_048_576),
                NonZero::new(4),
            )));
        }
    }

    cfg_select! {
        feature = "sqlite-storage" => {
            builder = builder.metadata_storage(Arc::new(
                SqliteStorage::new(
                    Some(path.clone()),
                    Some("sqlite-storage.db".to_string()),
                    true,
                ).unwrap(),
            ));
        }
        feature = "postgres-storage" => {
            builder = builder.metadata_storage(Arc::new(
                PostgresStorage::builder()
                    .database_url("postgres://hardy:hardy@localhost:5432/hardy")
                    .build(true)
                    .await
                    .expect("Failed to create postgres metadata storage"),
            ));
        }
        _ => {
            builder = builder.metadata_storage(Arc::new(MetadataMemStorage::new(
                NonZero::new(256),
            )));
        }
    }

    let bpa = builder.build().await.expect("Failed to build BPA");

    bpa.start(cfg_select! {
        all(feature = "localdisk-storage", feature = "sqlite-storage") => true,
        _ => false,
    })
    .await;

    #[cfg(feature = "file-cla")]
    {
        let cla = Arc::new(
            FileCla::new(&FileClaConfig {
                outbox: None,
                peers: [("ipn:0.3.0".parse().unwrap(), path.join("inbox"))].into(),
            })
            .expect("Failed to create file CLA"),
        );
        bpa.register_cla("file-cla".to_string(), cla, None, ClaInit::default())
            .await
            .expect("Failed to register CLA");
    }

    bpa
}

impl Msg {
    fn send(self) {
        static PIPE: OnceLock<Sender<Msg>> = OnceLock::new();
        PIPE.get_or_init(|| {
            let (tx, rx) = bounded::<Msg>(0);

            runtime().spawn(async move {
                let bpa = new_bpa("fuzz").await;

                let cla = Arc::new(NullCla::new());
                bpa.register_cla("fuzz".to_string(), cla.clone(), None, ClaInit::default())
                    .await
                    .expect("Failed to register CLA");

                bpa.register_routing_agent(
                    "fuzz".to_string(),
                    Arc::new(StaticRoutingAgent::new(&[
                        (
                            "ipn:*.*".parse().unwrap(),
                            RouteAction::Via("ipn:0.2.0".parse().unwrap()),
                            30,
                        ),
                        (
                            "dtn://drop/**".parse().unwrap(),
                            RouteAction::Drop(Some(ReasonCode::NoKnownRouteToDestinationFromHere)),
                            50,
                        ),
                        (
                            "dtn://drop2/**".parse().unwrap(),
                            RouteAction::Drop(None),
                            50,
                        ),
                        ("dtn://**/**".parse().unwrap(), RouteAction::Reflect, 100),
                    ])),
                )
                .await
                .expect("Failed to register routing agent");

                let service = Arc::new(PipeService::new());
                bpa.register_application(ServiceId::Ipn(1), service.clone())
                    .await
                    .expect("Failed to register service");

                while let Ok(msg) = rx.recv_async().await {
                    match msg {
                        Msg::Cla(bundle) => {
                            if let Ok(b) = bundle.into_bundle() {
                                _ = cla.dispatch(b).await;
                            }
                        }
                        Msg::ClaBytes(bytes) => {
                            _ = cla.dispatch(bytes.into()).await;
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
    if let Ok(msg) = Msg::arbitrary(&mut Unstructured::new(data)) {
        msg.send();
        true
    } else {
        false
    }
}

pub fn send_bundle(data: &[u8]) {
    Msg::ClaBytes(data.to_vec()).send()
}
