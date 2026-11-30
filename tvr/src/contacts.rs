use std::{
    net::SocketAddr,
    sync::{Arc, Weak},
};

use hardy_async::{TaskPool, async_trait, sync::spin::Mutex};
use hardy_bpa::routing::{self, Agent, Context, Factory, RouteAction, Sink, factory_fn};
use tracing::info;

use crate::{
    scheduler::{SchedulerHandle, SchedulerReceiver},
    server,
};

// A scheduled contact — the canonical internal representation used by
// both the file parser and gRPC session service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Contact {
    // EID pattern that this contact matches against (e.g. `ipn:2.*.*`).
    pub pattern: hardy_eid_patterns::EidPattern,
    // Routing action to take for matching bundles (`via` or `drop`).
    pub action: RouteAction,
    // Optional priority override; if `None`, the agent's default priority is used.
    pub priority: Option<u32>,
    // When this contact is active.
    pub schedule: Schedule,
    // Optional link bandwidth in bits per second.
    pub bandwidth_bps: Option<u64>,
    // Optional one-way link delay in microseconds.
    pub delay_us: Option<u32>,
}

// Time window for a contact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Schedule {
    // Always active (like a static route).
    Permanent,

    // Active during a single time window.
    OneShot {
        start: Option<time::OffsetDateTime>,
        end: Option<time::OffsetDateTime>,
    },

    // Recurring via cron expression.
    Recurring {
        cron: crate::cron::CronExpr,
        duration: std::time::Duration,
        until: Option<time::OffsetDateTime>,
    },
}

// What the agent starts once a BPA has registered it: the scheduler the
// contacts flow through, and the gRPC server the sessions arrive on.
// Taken by the first `on_register`.
struct Driver {
    receiver: SchedulerReceiver,
    grpc_listen: SocketAddr,
    tasks: TaskPool,
}

// The TVR routing agent. Manages the RIB and projects active contacts
// into the BPA's FIB via the routing sink.
pub struct TvrAgent {
    default_priority: u32,
    scheduler: SchedulerHandle,
    sink: Arc<dyn Sink>,
    driver: Mutex<Option<Driver>>,
    // The agent's own handle, for the gRPC server it hands itself to.
    me: Weak<Self>,
}

impl TvrAgent {
    // Builds the TVR agent with the given default contact priority, the
    // two ends of the scheduler channel, the address its gRPC server
    // listens on, and the pool both run on.
    pub fn factory(
        default_priority: u32,
        scheduler: SchedulerHandle,
        receiver: SchedulerReceiver,
        grpc_listen: SocketAddr,
        tasks: TaskPool,
    ) -> impl Factory {
        factory_fn(move |cx: Context| {
            info!("TVR agent registered with a BPA running as {}", cx.node_ids);
            Ok(Arc::new_cyclic(|me| Self {
                default_priority,
                scheduler,
                sink: cx.sink,
                driver: Mutex::new(Some(Driver {
                    receiver,
                    grpc_listen,
                    tasks,
                })),
                me: me.clone(),
            }))
        })
    }

    // Returns the default priority used for contacts without an explicit priority.
    pub fn default_priority(&self) -> u32 {
        self.default_priority
    }

    // Returns a reference to the scheduler handle for submitting contact operations.
    pub fn scheduler(&self) -> &SchedulerHandle {
        &self.scheduler
    }
}

#[async_trait]
impl Agent for TvrAgent {
    async fn on_register(&self) -> routing::Result<()> {
        let Some(driver) = self.driver.lock().take() else {
            return Ok(());
        };
        let me = self
            .me
            .upgrade()
            .expect("the registration holds the agent across this call");

        crate::scheduler::start(driver.receiver, self.sink.clone(), &driver.tasks);
        server::start(driver.grpc_listen, &me, &driver.tasks).await;
        Ok(())
    }
}
