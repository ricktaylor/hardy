use std::{
    fmt::{self, Display, Formatter},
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

use super::loader::{LoadError, load_routes};

const DEFAULT_PRIORITY: u32 = 100;

#[derive(Debug, Clone, Eq, PartialEq)]
pub(super) struct StaticRoute {
    pub(super) pattern: EidPattern,
    pub(super) priority: u32,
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
                    match reload_routes(&routes_file, priority, sink.as_ref(), &routes).await {
                        Ok(changes) => log_loaded(&routes_file, &changes),
                        // An empty file, not a missing one, withdraws the routes.
                        Err(LoadError::Parse {
                            line,
                            column,
                            message,
                            ..
                        }) => warn!(
                            path = %routes_file.display(),
                            line,
                            column,
                            error = %message,
                            "static routes refused, previous routes kept"
                        ),
                        Err(e) => warn!(
                            path = %routes_file.display(),
                            error = %e,
                            "static routes refused, previous routes kept"
                        ),
                    }
                }
            })
            .await;
        });
    }
}

fn log_loaded(routes_file: &Path, changes: &Changes) {
    info!(
        path = %routes_file.display(),
        routes.added = changes.added,
        routes.removed = changes.removed,
        routes.unchanged = changes.unchanged,
        "static routes loaded"
    );
}

/// The changes a load made to the installed routes.
#[derive(Debug, PartialEq, Eq)]
struct Changes {
    added: usize,
    removed: usize,
    unchanged: usize,
}

impl Display for Changes {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} added, {} removed, {} unchanged",
            self.added, self.removed, self.unchanged
        )
    }
}

/// Brings the installed routes in line with the file.
///
/// A file that is missing, or cannot be read or parsed, leaves the installed
/// routes as they are and returns the error. A file that contains no routes
/// withdraws them.
async fn reload_routes(
    routes_file: &Path,
    priority: u32,
    sink: &dyn RoutingSink,
    routes: &Mutex<Vec<StaticRoute>>,
) -> Result<Changes, LoadError> {
    let new_routes = load_routes(routes_file, priority).await?;
    let no_routes = new_routes.is_empty();

    let (to_remove, to_add, unchanged_count) = {
        let routes = routes.lock().unwrap();
        let to_remove: Vec<_> = routes
            .iter()
            .filter(|r| !new_routes.iter().any(|r2| *r == r2))
            .cloned()
            .collect();
        let to_add: Vec<_> = new_routes
            .into_iter()
            .filter(|r| !routes.iter().any(|r2| r == r2))
            .collect();
        let unchanged_count = routes.len() - to_remove.len();
        (to_remove, to_add, unchanged_count)
    };

    let removals = remove_routes(sink, to_remove).await;
    if no_routes && !removals.is_empty() {
        warn!(
            path = %routes_file.display(),
            routes.removed = removals.len(),
            "static routes file empty, all static routes withdrawn"
        );
    }
    let additions = add_routes(sink, to_add).await;
    let changes = Changes {
        added: additions.len(),
        removed: removals.len(),
        unchanged: unchanged_count,
    };

    let mut routes = routes.lock().unwrap();
    routes.retain(|r| !removals.contains(r));
    routes.extend(additions);
    Ok(changes)
}

/// Returns the routes the RIB removed.
///
/// A route the RIB did not confirm removing is left out, so the agent keeps
/// tracking it as installed.
async fn remove_routes(sink: &dyn RoutingSink, routes: Vec<StaticRoute>) -> Vec<StaticRoute> {
    let mut removals = Vec::new();
    for route in routes {
        match sink
            .remove_route(&route.pattern, &route.action, route.priority)
            .await
        {
            Ok(_) => removals.push(route),
            Err(e) => warn!(
                route = %route.pattern,
                route.action = %route.action,
                error = %e,
                "static route withdrawal failed, route kept"
            ),
        }
    }
    removals
}

/// Returns the routes the RIB accepted.
///
/// A rejected route stays untracked, so each reload tries it and warns again
/// instead of treating a route the RIB refused as installed.
async fn add_routes(sink: &dyn RoutingSink, routes: Vec<StaticRoute>) -> Vec<StaticRoute> {
    let mut additions = Vec::new();
    for route in routes {
        match sink
            .add_route(route.pattern.clone(), route.action.clone(), route.priority)
            .await
        {
            Ok(_) => additions.push(route),
            Err(e) => warn!(
                route = %route.pattern,
                route.action = %route.action,
                error = %e,
                "static route refused by the RIB"
            ),
        }
    }
    additions
}

#[hardy_async::async_trait]
impl RoutingAgent for StaticRoutesAgent {
    async fn on_register(&self, sink: Box<dyn RoutingSink>, _node_ids: &[NodeId]) {
        let sink: Arc<dyn RoutingSink> = sink.into();
        let sink = self.sink.call_once(|| sink);

        match reload_routes(
            &self.routes_file,
            self.priority,
            sink.as_ref(),
            &self.routes,
        )
        .await
        {
            Ok(changes) => log_loaded(&self.routes_file, &changes),
            Err(LoadError::Parse {
                line,
                column,
                message,
                ..
            }) => error!(
                path = %self.routes_file.display(),
                line,
                column,
                error = %message,
                "static routes refused, no static routes installed"
            ),
            Err(e) => error!(
                path = %self.routes_file.display(),
                error = %e,
                "static routes refused, no static routes installed"
            ),
        }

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

    use hardy_bpa::routing;
    use tempfile::{TempDir, tempdir};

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

    #[derive(Default)]
    struct RecordingSink {
        calls: Mutex<Vec<Call>>,
        refuse_adds: AtomicBool,
        refuse_removes: AtomicBool,
    }

    #[hardy_async::async_trait]
    impl RoutingSink for RecordingSink {
        async fn unregister(&self) {
            unimplemented!()
        }

        async fn add_route(
            &self,
            pattern: EidPattern,
            action: RouteAction,
            priority: u32,
        ) -> routing::Result<bool> {
            self.calls
                .lock()
                .unwrap()
                .push(Call::Add(pattern, action, priority));
            if self.refuse_adds.load(Ordering::Relaxed) {
                return Err(routing::Error::Disconnected);
            }
            Ok(true)
        }

        async fn remove_route(
            &self,
            pattern: &EidPattern,
            action: &RouteAction,
            priority: u32,
        ) -> routing::Result<bool> {
            self.calls.lock().unwrap().push(Call::Remove(
                pattern.clone(),
                action.clone(),
                priority,
            ));
            if self.refuse_removes.load(Ordering::Relaxed) {
                return Err(routing::Error::Disconnected);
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

    struct Fixture {
        _dir: TempDir,
        path: PathBuf,
        sink: RecordingSink,
        routes: Mutex<Vec<StaticRoute>>,
    }

    impl Fixture {
        fn without_file() -> Self {
            let dir = tempdir().unwrap();
            let path = dir.path().join("static_routes");
            Self {
                _dir: dir,
                path,
                sink: RecordingSink::default(),
                routes: Mutex::new(Vec::new()),
            }
        }

        fn with_file(contents: &str) -> Self {
            let fixture = Self::without_file();
            fs::write(&fixture.path, contents).unwrap();
            fixture
        }

        async fn installed() -> Self {
            let fixture = Self::with_file(ROUTES);
            fixture.reload().await.unwrap();
            fixture
        }

        async fn reload(&self) -> Result<Changes, LoadError> {
            reload_routes(&self.path, PRIORITY, &self.sink, &self.routes).await
        }

        fn take_calls(&self) -> Vec<Call> {
            self.sink.calls.lock().unwrap().drain(..).collect()
        }

        // Restores the original file and reloads it: a route still tracked as
        // installed is not added again.
        async fn restore(&self) -> Vec<Call> {
            fs::write(&self.path, ROUTES).unwrap();
            self.reload().await.unwrap();
            self.take_calls()
        }
    }

    #[tokio::test]
    async fn a_reload_that_fails_to_parse_keeps_the_routes() {
        let fixture = Fixture::installed().await;

        fs::write(&fixture.path, "ipn:2.*.* via Broken\n").unwrap();
        assert!(matches!(
            fixture.reload().await,
            Err(LoadError::Parse { .. })
        ));

        assert_eq!(fixture.restore().await, vec![add()]);
    }

    #[tokio::test]
    async fn a_reload_that_fails_to_read_keeps_the_routes() {
        let fixture = Fixture::installed().await;

        // Not UTF-8, so the read itself fails.
        fs::write(&fixture.path, [0xff, 0xfe]).unwrap();
        assert!(matches!(fixture.reload().await, Err(LoadError::Io { .. })));

        assert_eq!(fixture.restore().await, vec![add()]);
    }

    #[tokio::test]
    async fn a_deleted_routes_file_keeps_the_routes() {
        let fixture = Fixture::installed().await;

        fs::remove_file(&fixture.path).unwrap();
        assert!(matches!(
            fixture.reload().await,
            Err(LoadError::NotFound { .. })
        ));

        assert_eq!(fixture.restore().await, vec![add()]);
    }

    #[tokio::test]
    async fn an_empty_routes_file_withdraws_the_routes() {
        let fixture = Fixture::installed().await;

        fs::write(&fixture.path, "").unwrap();
        assert_eq!(
            fixture.reload().await.unwrap(),
            Changes {
                added: 0,
                removed: 1,
                unchanged: 0
            }
        );

        assert_eq!(fixture.restore().await, vec![add(), remove(), add()]);
    }

    #[tokio::test]
    async fn a_missing_routes_file_at_startup_installs_nothing() {
        let fixture = Fixture::without_file();

        assert!(matches!(
            fixture.reload().await,
            Err(LoadError::NotFound { .. })
        ));

        assert_eq!(fixture.take_calls(), vec![]);
        assert!(fixture.routes.into_inner().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_routes_file_that_fails_to_parse_at_startup_installs_nothing() {
        let fixture = Fixture::with_file("ipn:2.*.* via Broken\n");

        assert!(matches!(
            fixture.reload().await,
            Err(LoadError::Parse { .. })
        ));

        assert_eq!(fixture.take_calls(), vec![]);
        assert!(fixture.routes.into_inner().unwrap().is_empty());
    }

    #[tokio::test]
    async fn naming_the_default_priority_leaves_the_route_installed() {
        let fixture = Fixture::installed().await;

        fs::write(
            &fixture.path,
            format!("ipn:2.*.* via ipn:2.1.0 priority {PRIORITY}\n"),
        )
        .unwrap();
        assert_eq!(
            fixture.reload().await.unwrap(),
            Changes {
                added: 0,
                removed: 0,
                unchanged: 1
            }
        );

        assert_eq!(fixture.restore().await, vec![add()]);
    }

    #[tokio::test]
    async fn a_route_with_its_own_priority_is_installed_at_it() {
        let fixture = Fixture::with_file("ipn:2.*.* via ipn:2.1.0 priority 3\n");

        fixture.reload().await.unwrap();

        assert_eq!(fixture.take_calls(), vec![add_at(3)]);
    }

    #[tokio::test]
    async fn a_rejected_route_is_tried_again_at_the_next_reload() {
        let fixture = Fixture::with_file(ROUTES);
        fixture.sink.refuse_adds.store(true, Ordering::Relaxed);
        fixture.reload().await.unwrap();
        fixture.sink.refuse_adds.store(false, Ordering::Relaxed);

        fixture.reload().await.unwrap();

        assert_eq!(fixture.take_calls(), vec![add(), add()]);
    }

    #[tokio::test]
    async fn a_failed_withdrawal_is_tried_again_at_the_next_reload() {
        let fixture = Fixture::installed().await;
        fs::write(&fixture.path, "").unwrap();
        fixture.sink.refuse_removes.store(true, Ordering::Relaxed);
        fixture.reload().await.unwrap();
        fixture.sink.refuse_removes.store(false, Ordering::Relaxed);

        fixture.reload().await.unwrap();

        assert_eq!(fixture.take_calls(), vec![add(), remove(), remove()]);
    }
}
