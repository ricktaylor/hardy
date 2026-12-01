use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use hardy_async::{
    TaskPool,
    sync::spin::Once,
    watcher::{self, WatchMode},
};
use hardy_bpa::routing::{RouteAction, RoutingAgent, RoutingSink};
use hardy_bpv7::eid::NodeId;
use hardy_eid_patterns::EidPattern;
use tracing::{error, info, warn};

use super::loader::{self, LoadError};

// Default route priority when not specified per-route.
const DEFAULT_PRIORITY: u32 = 100;

#[derive(Debug, Clone, Eq, PartialEq)]
pub(super) struct StaticRoute {
    pub(super) pattern: EidPattern,
    pub(super) priority: Option<u32>,
    pub(super) action: RouteAction,
}

pub struct StaticRoutesAgent {
    routes_file: PathBuf,
    priority: u32,
    watch: Option<WatchMode>,
    sink: Once<Arc<dyn RoutingSink>>,
    routes: Arc<Mutex<Vec<StaticRoute>>>,
    tasks: TaskPool,
}

impl StaticRoutesAgent {
    /// The protocol identifier the agent registers under when none is
    /// configured.
    pub const DEFAULT_PROTOCOL_ID: &str = "static_routes";

    /// Creates the agent. `None` applies the agent's own defaults: the
    /// `static_routes` file in the platform config directory, and priority
    /// `100`. `watch` is `None` to disable watching the routes file.
    pub fn new(
        routes_file: Option<PathBuf>,
        priority: Option<u32>,
        watch: Option<WatchMode>,
    ) -> Self {
        Self {
            routes_file: routes_file
                .unwrap_or_else(|| crate::config::default_config_dir().join("static_routes")),
            priority: priority.unwrap_or(DEFAULT_PRIORITY),
            watch,
            sink: Once::new(),
            routes: Arc::new(Mutex::new(Vec::new())),
            tasks: TaskPool::new(),
        }
    }

    fn start_watcher(&self, mode: WatchMode) {
        let watch_path = self.routes_file.clone();
        let routes_file = self.routes_file.clone();
        let priority = self.priority;
        let sink = self.sink.get().unwrap().clone();
        let routes = self.routes.clone();
        let cancel = self.tasks.cancel_token().clone();

        hardy_async::spawn!(self.tasks, "static_routes_watcher", async move {
            watcher::watch(&watch_path, mode, cancel, move || {
                let routes_file = routes_file.clone();
                let sink = sink.clone();
                let routes = routes.clone();
                async move {
                    info!("Reloading static routes from '{}'", routes_file.display());
                    reload_routes(&routes_file, priority, &*sink, &routes, Load::Reload).await;
                }
            })
            .await;
        });
    }
}

// Whether a load is the first, at registration, or a watched reload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Load {
    Startup,
    Reload,
}

// Brings the installed routes in line with the file. A file that is missing,
// or cannot be read or parsed, leaves the installed routes as they are; an
// empty file withdraws them.
async fn reload_routes(
    routes_file: &Path,
    priority: u32,
    sink: &dyn RoutingSink,
    routes: &Mutex<Vec<StaticRoute>>,
    load: Load,
) {
    let Some(new_routes) = load_routes(routes_file, load).await else {
        return;
    };
    let new_routes = with_resolved_priority(new_routes, priority);

    let (to_remove, to_add, unchanged) = {
        let routes = routes.lock().unwrap();
        let to_remove: Vec<_> = routes
            .iter()
            .filter(|r| !new_routes.iter().any(|r2| *r == r2))
            .cloned()
            .collect();
        if new_routes.is_empty() && !to_remove.is_empty() {
            info!(
                "The routes file is empty: withdrawing all {} static routes",
                to_remove.len()
            );
        }
        let to_add: Vec<_> = new_routes
            .into_iter()
            .filter(|r| !routes.iter().any(|r2| r == r2))
            .collect();
        let unchanged = routes.len() - to_remove.len();
        (to_remove, to_add, unchanged)
    };

    let withdrawn = withdraw_routes(sink, &to_remove).await;
    let accepted = install_routes(sink, to_add).await;
    info!(
        "Static routes loaded: {} added, {} removed, {unchanged} unchanged",
        accepted.len(),
        withdrawn.len()
    );

    let mut routes = routes.lock().unwrap();
    routes.retain(|r| !withdrawn.contains(r));
    routes.extend(accepted);
}

// Loads the routes file, or logs why it could not be loaded and returns
// `None`, leaving the installed routes as they are.
async fn load_routes(routes_file: &Path, load: Load) -> Option<Vec<StaticRoute>> {
    match (loader::load_routes(routes_file).await, load) {
        (Ok(routes), _) => Some(routes),
        (Err(e @ LoadError::NotFound(_)), Load::Startup) => {
            warn!("No static routes installed: {e}");
            None
        }
        (Err(e @ LoadError::NotFound(_)), Load::Reload) => {
            error!(
                "Keeping the installed static routes: {e}. Write an empty file to withdraw them"
            );
            None
        }
        (Err(e), Load::Startup) => {
            error!("No static routes installed: {e}");
            None
        }
        (Err(e), Load::Reload) => {
            error!("Keeping the installed static routes: {e}");
            None
        }
    }
}

// Resolves each route's priority against the agent's default as the file is
// loaded, so a route that names the default and one that leaves it out
// compare equal, and an edit from one to the other changes nothing.
fn with_resolved_priority(routes: Vec<StaticRoute>, priority: u32) -> Vec<StaticRoute> {
    routes
        .into_iter()
        .map(|r| StaticRoute {
            priority: Some(r.priority.unwrap_or(priority)),
            ..r
        })
        .collect()
}

// Withdraws `routes` from the RIB, returning those withdrawn. A route whose
// withdrawal fails stays tracked as installed, so the next reload tries it
// again.
async fn withdraw_routes(sink: &dyn RoutingSink, routes: &[StaticRoute]) -> Vec<StaticRoute> {
    let mut withdrawn = Vec::new();
    for r in routes {
        let priority = r.priority.expect("priorities are resolved at load");
        match sink.remove_route(&r.pattern, &r.action, priority).await {
            Ok(_) => withdrawn.push(r.clone()),
            Err(e) => warn!(
                "Failed to withdraw static route {} => {}: {e}",
                r.pattern, r.action
            ),
        }
    }
    withdrawn
}

// Installs `routes` in the RIB, returning those accepted. A rejected route
// stays out of the tracked set, so each reload tries it again and warns
// again, instead of treating a route the RIB refused as installed.
async fn install_routes(sink: &dyn RoutingSink, routes: Vec<StaticRoute>) -> Vec<StaticRoute> {
    let mut accepted = Vec::new();
    for r in routes {
        let priority = r.priority.expect("priorities are resolved at load");
        match sink
            .add_route(r.pattern.clone(), r.action.clone(), priority)
            .await
        {
            Ok(_) => accepted.push(r),
            Err(e) => warn!("Rejected static route {} => {}: {e}", r.pattern, r.action),
        }
    }
    accepted
}

#[hardy_async::async_trait]
impl RoutingAgent for StaticRoutesAgent {
    async fn on_register(&self, sink: Box<dyn RoutingSink>, _node_ids: &[NodeId]) {
        let sink: Arc<dyn RoutingSink> = sink.into();
        let sink = self.sink.call_once(|| sink);

        info!(
            "Loading static routes from '{}'",
            self.routes_file.display()
        );

        reload_routes(
            &self.routes_file,
            self.priority,
            &**sink,
            &self.routes,
            Load::Startup,
        )
        .await;

        if let Some(mode) = self.watch {
            self.start_watcher(mode);
        }
    }

    async fn on_unregister(&self) {
        self.tasks.shutdown().await;
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        sync::atomic::{AtomicBool, Ordering},
    };

    use hardy_bpa::routing::{Error, Result};
    use tempfile::TempDir;

    use super::*;

    // The agent's configured priority: not the built-in default, so a test
    // can tell which of the two a route was installed at.
    const PRIORITY: u32 = 7;
    const ROUTES: &str = "ipn:2.*.* via ipn:2.1.0\n";

    #[derive(Debug, PartialEq, Eq)]
    enum Call {
        Add(EidPattern, RouteAction, u32),
        Remove(EidPattern, RouteAction, u32),
    }

    // Records every route change the agent asks for, in order, and refuses
    // adds or withdrawals while told to.
    #[derive(Default)]
    struct RecordingSink {
        calls: Mutex<Vec<Call>>,
        refuse_adds: AtomicBool,
        refuse_removes: AtomicBool,
    }

    #[hardy_async::async_trait]
    impl RoutingSink for RecordingSink {
        async fn unregister(&self) {}

        async fn add_route(
            &self,
            pattern: EidPattern,
            action: RouteAction,
            priority: u32,
        ) -> Result<bool> {
            self.calls
                .lock()
                .unwrap()
                .push(Call::Add(pattern, action, priority));
            if self.refuse_adds.load(Ordering::Relaxed) {
                return Err(Error::Disconnected);
            }
            Ok(true)
        }

        async fn remove_route(
            &self,
            pattern: &EidPattern,
            action: &RouteAction,
            priority: u32,
        ) -> Result<bool> {
            self.calls.lock().unwrap().push(Call::Remove(
                pattern.clone(),
                action.clone(),
                priority,
            ));
            if self.refuse_removes.load(Ordering::Relaxed) {
                return Err(Error::Disconnected);
            }
            Ok(true)
        }
    }

    fn add_at(priority: u32) -> Call {
        Call::Add(
            "ipn:2.*.*".parse().unwrap(),
            RouteAction::Via("ipn:2.1.0".parse().unwrap()),
            priority,
        )
    }

    fn add() -> Call {
        add_at(PRIORITY)
    }

    fn remove() -> Call {
        Call::Remove(
            "ipn:2.*.*".parse().unwrap(),
            RouteAction::Via("ipn:2.1.0".parse().unwrap()),
            PRIORITY,
        )
    }

    // A routes file and the agent's state, over a recording sink.
    struct Fixture {
        _dir: TempDir,
        path: PathBuf,
        sink: RecordingSink,
        routes: Mutex<Vec<StaticRoute>>,
    }

    impl Fixture {
        // A routes file holding `contents`, not yet loaded.
        fn with_file(contents: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("static_routes");
            fs::write(&path, contents).unwrap();
            Self {
                _dir: dir,
                path,
                sink: RecordingSink::default(),
                routes: Mutex::new(Vec::new()),
            }
        }

        // A routes file whose route is already installed.
        async fn installed() -> Self {
            let fixture = Self::with_file(ROUTES);
            fixture.reload().await;
            fixture
        }

        async fn load(&self, load: Load) {
            reload_routes(&self.path, PRIORITY, &self.sink, &self.routes, load).await;
        }

        async fn reload(&self) {
            self.load(Load::Reload).await;
        }

        fn calls(&self) -> Vec<Call> {
            self.sink.calls.lock().unwrap().drain(..).collect()
        }

        // Restores the original file and reloads it: a route still tracked as
        // installed is not added again.
        async fn restore(self) -> Vec<Call> {
            fs::write(&self.path, ROUTES).unwrap();
            self.reload().await;
            self.calls()
        }
    }

    #[tokio::test]
    async fn a_reload_that_fails_to_parse_keeps_the_routes() {
        let fixture = Fixture::installed().await;

        fs::write(&fixture.path, "ipn:2.*.* via Broken\n").unwrap();
        fixture.reload().await;

        assert_eq!(fixture.restore().await, vec![add()]);
    }

    #[tokio::test]
    async fn a_reload_that_fails_to_read_keeps_the_routes() {
        let fixture = Fixture::installed().await;

        // Not UTF-8, so the read itself fails.
        fs::write(&fixture.path, [0xff, 0xfe]).unwrap();
        fixture.reload().await;

        assert_eq!(fixture.restore().await, vec![add()]);
    }

    #[tokio::test]
    async fn a_deleted_routes_file_keeps_the_routes() {
        let fixture = Fixture::installed().await;

        fs::remove_file(&fixture.path).unwrap();
        fixture.reload().await;

        assert_eq!(fixture.restore().await, vec![add()]);
    }

    #[tokio::test]
    async fn an_empty_routes_file_withdraws_the_routes() {
        let fixture = Fixture::installed().await;

        fs::write(&fixture.path, "").unwrap();
        fixture.reload().await;

        assert_eq!(fixture.restore().await, vec![add(), remove(), add()]);
    }

    #[tokio::test]
    async fn a_missing_routes_file_at_startup_installs_nothing() {
        let fixture = Fixture::with_file("");
        fs::remove_file(&fixture.path).unwrap();

        fixture.load(Load::Startup).await;

        assert_eq!(fixture.calls(), vec![]);
        assert!(fixture.routes.into_inner().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_routes_file_that_fails_to_parse_at_startup_installs_nothing() {
        let fixture = Fixture::with_file("ipn:2.*.* via Broken\n");

        fixture.load(Load::Startup).await;

        assert_eq!(fixture.calls(), vec![]);
        assert!(fixture.routes.into_inner().unwrap().is_empty());
    }

    // Naming the default priority, or leaving it out, is the same route:
    // an edit from one to the other withdraws and re-adds nothing.
    #[tokio::test]
    async fn naming_the_default_priority_leaves_the_route_installed() {
        let fixture = Fixture::installed().await;

        fs::write(
            &fixture.path,
            format!("ipn:2.*.* via ipn:2.1.0 priority {PRIORITY}\n"),
        )
        .unwrap();
        fixture.reload().await;

        assert_eq!(fixture.restore().await, vec![add()]);
    }

    #[tokio::test]
    async fn a_route_with_its_own_priority_is_installed_at_it() {
        let fixture = Fixture::with_file("ipn:2.*.* via ipn:2.1.0 priority 3\n");

        fixture.load(Load::Startup).await;

        assert_eq!(fixture.calls(), vec![add_at(3)]);
    }

    // A route the RIB rejects is not tracked as installed, so the next
    // reload adds it again.
    #[tokio::test]
    async fn a_rejected_route_is_tried_again_at_the_next_reload() {
        let fixture = Fixture::with_file(ROUTES);
        fixture.sink.refuse_adds.store(true, Ordering::Relaxed);
        fixture.reload().await;
        fixture.sink.refuse_adds.store(false, Ordering::Relaxed);

        fixture.reload().await;

        assert_eq!(fixture.calls(), vec![add(), add()]);
    }

    // A route whose withdrawal fails stays tracked as installed, so the
    // next reload withdraws it again.
    #[tokio::test]
    async fn a_failed_withdrawal_is_tried_again_at_the_next_reload() {
        let fixture = Fixture::installed().await;
        fs::write(&fixture.path, "").unwrap();
        fixture.sink.refuse_removes.store(true, Ordering::Relaxed);
        fixture.reload().await;
        fixture.sink.refuse_removes.store(false, Ordering::Relaxed);

        fixture.reload().await;

        assert_eq!(fixture.calls(), vec![add(), remove(), remove()]);
    }
}
