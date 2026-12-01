use std::{
    io::{self, ErrorKind},
    path::{Path, PathBuf},
};

use thiserror::Error;
use tracing::{debug, error, info, warn};

use crate::{contacts::Contact, parser, scheduler::SchedulerHandle};

// Why a contact plan file could not be loaded.
#[derive(Debug, Error)]
pub enum LoadError {
    #[error("'{0}' not found")]
    NotFound(PathBuf),

    // The cause is in the message, which is what the logs print, so it is
    // not also a `#[source]`, which would print it twice in a chain.
    #[error("failed to read '{path}': {error}")]
    Io { path: PathBuf, error: io::Error },

    #[error("failed to parse '{path}':\n{errors}")]
    Parse { path: PathBuf, errors: String },
}

// Whether a load is the first, at startup, or a watched reload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Load {
    Startup,
    Reload,
}

// Reads and parses a contact plan file. What a missing or bad file means is
// the caller's to decide.
pub async fn load(path: &Path) -> Result<Vec<Contact>, LoadError> {
    let input = tokio::fs::read_to_string(path)
        .await
        .map_err(|error| match error.kind() {
            ErrorKind::NotFound => LoadError::NotFound(path.to_path_buf()),
            _ => LoadError::Io {
                path: path.to_path_buf(),
                error,
            },
        })?;
    parser::parse_contacts(&input).map_err(|errors| LoadError::Parse {
        path: path.to_path_buf(),
        errors: errors.join("\n"),
    })
}

// Brings the scheduler in line with the contact plan file. A file that is
// missing, or cannot be read or parsed, leaves the current contacts in
// place; an empty file withdraws them.
pub async fn reload(
    path: &Path,
    source: &str,
    priority: u32,
    scheduler: &SchedulerHandle,
    load: Load,
) {
    info!("Loading contact plan from '{}'", path.display());
    let contacts = match (self::load(path).await, load) {
        (Ok(contacts), _) => with_resolved_priority(contacts, priority),
        (Err(e @ LoadError::NotFound(_)), Load::Startup) => {
            warn!("No contacts installed: {e}");
            return;
        }
        (Err(e), Load::Startup) => {
            error!("No contacts installed: {e}");
            return;
        }
        (Err(e), Load::Reload) => {
            if matches!(e, LoadError::NotFound(_)) {
                error!("Keeping the current contacts: {e}. Write an empty file to withdraw them");
            } else {
                error!("Keeping the current contacts: {e}");
            }
            metrics::counter!("tvr_file_reloads", "outcome" => "error").increment(1);
            return;
        }
    };

    let Some(result) = scheduler.replace_contacts(source, contacts, priority).await else {
        debug!("Contact plan not applied: the scheduler has stopped");
        return;
    };
    info!(
        "Contact plan loaded: {} added, {} removed, {} unchanged",
        result.added, result.removed, result.unchanged
    );
    if load == Load::Reload {
        metrics::counter!("tvr_file_reloads", "outcome" => "success").increment(1);
    }
}

// Resolves each contact's priority against the default as the plan is
// loaded, so a contact that names the default and one that leaves it out
// compare equal, and an edit from one to the other changes nothing.
fn with_resolved_priority(contacts: Vec<Contact>, priority: u32) -> Vec<Contact> {
    contacts
        .into_iter()
        .map(|c| Contact {
            priority: Some(c.priority.unwrap_or(priority)),
            ..c
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::PathBuf,
        sync::{Arc, Mutex},
    };

    use hardy_async::{TaskPool, async_trait};
    use hardy_bpa::routing::{Result, RouteAction, RoutingSink};
    use hardy_eid_patterns::EidPattern;
    use tempfile::TempDir;

    use super::*;
    use crate::scheduler;

    const SOURCE: &str = "file:test";
    const PRIORITY: u32 = 100;
    const PLAN: &str = "ipn:2.*.* via ipn:2.1.0\n";

    #[derive(Debug, PartialEq, Eq)]
    enum Call {
        Add(EidPattern, RouteAction, u32),
        Remove(EidPattern, RouteAction, u32),
    }

    // Records every route change the scheduler makes, in order.
    #[derive(Default)]
    struct RecordingSink {
        calls: Mutex<Vec<Call>>,
    }

    #[async_trait]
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
            Ok(true)
        }
    }

    fn add() -> Call {
        Call::Add(
            "ipn:2.*.*".parse().unwrap(),
            RouteAction::Via("ipn:2.1.0".parse().unwrap()),
            PRIORITY,
        )
    }

    fn remove() -> Call {
        Call::Remove(
            "ipn:2.*.*".parse().unwrap(),
            RouteAction::Via("ipn:2.1.0".parse().unwrap()),
            PRIORITY,
        )
    }

    // A running scheduler over a recording sink, and a contact plan file.
    struct Fixture {
        _dir: TempDir,
        path: PathBuf,
        sink: Arc<RecordingSink>,
        scheduler: SchedulerHandle,
        tasks: TaskPool,
    }

    impl Fixture {
        // A contact plan file holding `contents`, not yet loaded.
        fn with_plan(contents: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("contact_plan");
            fs::write(&path, contents).unwrap();

            let sink = Arc::new(RecordingSink::default());
            let tasks = TaskPool::new();
            let (scheduler, rx) = scheduler::channel();
            scheduler::start(rx, sink.clone(), &tasks);

            Self {
                _dir: dir,
                path,
                sink,
                scheduler,
                tasks,
            }
        }

        // A contact plan file whose contact is already installed.
        async fn installed() -> Self {
            let fixture = Self::with_plan(PLAN);
            fixture.reload().await;
            fixture
        }

        async fn load(&self, load: Load) {
            reload(&self.path, SOURCE, PRIORITY, &self.scheduler, load).await;
        }

        async fn reload(&self) {
            self.load(Load::Reload).await;
        }

        // Stops the scheduler and returns the route changes it made. It
        // answers a replace only after every earlier command and its route
        // changes, so the calls are complete once a load has returned.
        async fn finish(self) -> Vec<Call> {
            self.tasks.shutdown().await;
            self.sink.calls.lock().unwrap().drain(..).collect()
        }

        // Restores the original plan, reloads it, and returns every route
        // change made.
        async fn restore(self) -> Vec<Call> {
            fs::write(&self.path, PLAN).unwrap();
            self.reload().await;
            self.finish().await
        }
    }

    #[tokio::test]
    async fn a_reload_that_fails_to_parse_keeps_the_contacts() {
        let fixture = Fixture::installed().await;

        fs::write(&fixture.path, "ipn:2.*.* via Broken\n").unwrap();
        fixture.reload().await;

        assert_eq!(fixture.restore().await, vec![add()]);
    }

    #[tokio::test]
    async fn a_reload_that_fails_to_read_keeps_the_contacts() {
        let fixture = Fixture::installed().await;

        // Not UTF-8, so the read itself fails.
        fs::write(&fixture.path, [0xff, 0xfe]).unwrap();
        fixture.reload().await;

        assert_eq!(fixture.restore().await, vec![add()]);
    }

    #[tokio::test]
    async fn a_deleted_plan_keeps_the_contacts() {
        let fixture = Fixture::installed().await;

        fs::remove_file(&fixture.path).unwrap();
        fixture.reload().await;

        assert_eq!(fixture.restore().await, vec![add()]);
    }

    #[tokio::test]
    async fn an_empty_plan_withdraws_the_contacts() {
        let fixture = Fixture::installed().await;

        fs::write(&fixture.path, "").unwrap();
        fixture.reload().await;

        assert_eq!(fixture.restore().await, vec![add(), remove(), add()]);
    }

    // Naming the default priority, or leaving it out, is the same contact:
    // an edit from one to the other withdraws and re-adds nothing.
    #[tokio::test]
    async fn naming_the_default_priority_leaves_the_contact_installed() {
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
    async fn a_missing_plan_at_startup_installs_nothing() {
        let fixture = Fixture::with_plan("");
        fs::remove_file(&fixture.path).unwrap();

        fixture.load(Load::Startup).await;

        assert_eq!(fixture.finish().await, vec![]);
    }

    #[tokio::test]
    async fn a_plan_that_fails_to_parse_at_startup_installs_nothing() {
        let fixture = Fixture::with_plan("ipn:2.*.* via Broken\n");

        fixture.load(Load::Startup).await;

        assert_eq!(fixture.finish().await, vec![]);
    }
}
