use std::{
    io::{self, ErrorKind},
    path::{Path, PathBuf},
};

use thiserror::Error;
use tokio::fs::read_to_string;
use tracing::{debug, error, info, warn};

use crate::{
    contacts::Contact,
    parser::parse_contacts,
    scheduler::{ReplaceResult, SchedulerHandle},
};

#[derive(Debug, Error)]
pub enum LoadError {
    /// The file does not exist.
    #[error("'{path}' not found")]
    NotFound { path: PathBuf },

    /// The file could not be read.
    ///
    /// The cause is in the message, which is what the logs print, so it is
    /// not also a `#[source]`, which would print it twice in a chain.
    #[error("failed to read '{path}': {error}")]
    Io { path: PathBuf, error: io::Error },

    /// The file does not parse.
    ///
    /// `errors` holds the rendered diagnostics.
    #[error("failed to parse '{path}':\n{errors}")]
    Parse { path: PathBuf, errors: String },
}

#[derive(Debug, Error)]
enum ReloadError {
    /// The contact plan failed to load.
    #[error(transparent)]
    Load(#[from] LoadError),

    /// The scheduler has stopped, so the plan was not applied.
    #[error("the scheduler has stopped")]
    SchedulerStopped,
}

/// Reads and parses a contact plan file.
///
/// What a missing or bad file means is the caller's to decide.
async fn load(path: &Path) -> Result<Vec<Contact>, LoadError> {
    let input = read_to_string(path)
        .await
        .map_err(|error| match error.kind() {
            ErrorKind::NotFound => LoadError::NotFound {
                path: path.to_path_buf(),
            },
            _ => LoadError::Io {
                path: path.to_path_buf(),
                error,
            },
        })?;
    parse_contacts(&input).map_err(|errors| LoadError::Parse {
        path: path.to_path_buf(),
        errors: errors.join("\n"),
    })
}

/// Loads the contact plan at startup, logging what it installed or why it
/// installed nothing.
pub async fn load_at_startup(
    path: &Path,
    source: &str,
    priority: u32,
    scheduler: &SchedulerHandle,
) {
    info!("Loading contact plan from '{}'", path.display());
    match reload(path, source, priority, scheduler).await {
        Ok(result) => info!(
            "Contact plan loaded: {} added, {} removed, {} unchanged",
            result.added, result.removed, result.unchanged
        ),
        Err(ReloadError::Load(e @ LoadError::NotFound { .. })) => {
            warn!("No contacts installed: {e}")
        }
        Err(ReloadError::Load(e)) => error!("No contacts installed: {e}"),
        Err(e @ ReloadError::SchedulerStopped) => debug!("Contact plan not applied: {e}"),
    }
}

/// Reloads the contact plan after its file changes, logging the outcome and
/// counting it in `tvr_file_reloads`.
pub async fn reload_on_change(
    path: &Path,
    source: &str,
    priority: u32,
    scheduler: &SchedulerHandle,
) {
    info!("Loading contact plan from '{}'", path.display());
    match reload(path, source, priority, scheduler).await {
        Ok(result) => {
            info!(
                "Contact plan loaded: {} added, {} removed, {} unchanged",
                result.added, result.removed, result.unchanged
            );
            metrics::counter!("tvr_file_reloads", "outcome" => "success").increment(1);
        }
        Err(ReloadError::Load(e @ LoadError::NotFound { .. })) => {
            error!("Keeping the current contacts: {e}. Write an empty file to withdraw them");
            metrics::counter!("tvr_file_reloads", "outcome" => "error").increment(1);
        }
        Err(ReloadError::Load(e)) => {
            error!("Keeping the current contacts: {e}");
            metrics::counter!("tvr_file_reloads", "outcome" => "error").increment(1);
        }
        Err(e @ ReloadError::SchedulerStopped) => debug!("Contact plan not applied: {e}"),
    }
}

/// Brings the scheduler in line with the contact plan file.
///
/// A file that is missing, or cannot be read or parsed, leaves the current
/// contacts in place and returns the error. A file that contains no contacts
/// withdraws them.
async fn reload(
    path: &Path,
    source: &str,
    priority: u32,
    scheduler: &SchedulerHandle,
) -> Result<ReplaceResult, ReloadError> {
    let mut contacts = load(path).await?;
    let no_contacts = contacts.is_empty();
    resolve_priorities(&mut contacts, priority);
    let result = scheduler
        .replace_contacts(source, contacts, priority)
        .await
        .ok_or(ReloadError::SchedulerStopped)?;
    if no_contacts && result.removed > 0 {
        warn!(
            "'{}' contains no contacts: withdrew {} contacts",
            path.display(),
            result.removed
        );
    }
    Ok(result)
}

/// Gives each contact that names no priority the default.
///
/// The scheduler compares contacts by the priority they carry, so without
/// this a contact that names the default and one that leaves it out differ,
/// and an edit from one to the other withdraws the contact and adds it again.
fn resolve_priorities(contacts: &mut [Contact], default_priority: u32) {
    for contact in contacts {
        contact.priority.get_or_insert(default_priority);
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::PathBuf,
        sync::{Arc, Mutex},
    };

    use hardy_async::{TaskPool, async_trait};
    use hardy_bpa::routing::{self, RouteAction, RoutingSink};
    use hardy_eid_patterns::EidPattern;
    use tempfile::{TempDir, tempdir};

    use super::*;
    use crate::scheduler::{channel, start};

    const SOURCE: &str = "file:test";
    // The configured priority: not the built-in default, so a test can tell
    // which of the two a contact was installed at.
    const PRIORITY: u32 = 7;
    const PLAN: &str = "ipn:2.*.* via ipn:2.1.0\n";

    #[derive(Debug, PartialEq, Eq)]
    enum Call {
        Add(EidPattern, RouteAction, u32),
        Remove(EidPattern, RouteAction, u32),
    }

    #[derive(Default)]
    struct RecordingSink {
        calls: Mutex<Vec<Call>>,
    }

    #[async_trait]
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

    struct Fixture {
        _dir: TempDir,
        path: PathBuf,
        sink: Arc<RecordingSink>,
        scheduler: SchedulerHandle,
        tasks: TaskPool,
    }

    impl Fixture {
        fn without_plan() -> Self {
            let dir = tempdir().unwrap();
            let path = dir.path().join("contact_plan");

            let sink = Arc::new(RecordingSink::default());
            let tasks = TaskPool::new();
            let (scheduler, rx) = channel();
            start(rx, sink.clone(), &tasks);

            Self {
                _dir: dir,
                path,
                sink,
                scheduler,
                tasks,
            }
        }

        fn with_plan(contents: &str) -> Self {
            let fixture = Self::without_plan();
            fs::write(&fixture.path, contents).unwrap();
            fixture
        }

        async fn installed() -> Self {
            let fixture = Self::with_plan(PLAN);
            fixture.reload().await.unwrap();
            fixture
        }

        async fn reload(&self) -> Result<ReplaceResult, ReloadError> {
            reload(&self.path, SOURCE, PRIORITY, &self.scheduler).await
        }

        // The scheduler answers a replace only after every earlier command
        // and its route changes, so the calls are complete once a load has
        // returned.
        async fn finish(self) -> Vec<Call> {
            self.tasks.shutdown().await;
            self.sink.calls.lock().unwrap().drain(..).collect()
        }

        async fn restore(self) -> Vec<Call> {
            fs::write(&self.path, PLAN).unwrap();
            self.reload().await.unwrap();
            self.finish().await
        }
    }

    #[tokio::test]
    async fn a_reload_that_fails_to_parse_keeps_the_contacts() {
        let fixture = Fixture::installed().await;

        fs::write(&fixture.path, "ipn:2.*.* via Broken\n").unwrap();
        assert!(matches!(
            fixture.reload().await,
            Err(ReloadError::Load(LoadError::Parse { .. }))
        ));

        assert_eq!(fixture.restore().await, vec![add()]);
    }

    #[tokio::test]
    async fn a_reload_that_fails_to_read_keeps_the_contacts() {
        let fixture = Fixture::installed().await;

        // Not UTF-8, so the read itself fails.
        fs::write(&fixture.path, [0xff, 0xfe]).unwrap();
        assert!(matches!(
            fixture.reload().await,
            Err(ReloadError::Load(LoadError::Io { .. }))
        ));

        assert_eq!(fixture.restore().await, vec![add()]);
    }

    #[tokio::test]
    async fn a_deleted_plan_keeps_the_contacts() {
        let fixture = Fixture::installed().await;

        fs::remove_file(&fixture.path).unwrap();
        assert!(matches!(
            fixture.reload().await,
            Err(ReloadError::Load(LoadError::NotFound { .. }))
        ));

        assert_eq!(fixture.restore().await, vec![add()]);
    }

    #[tokio::test]
    async fn an_empty_plan_withdraws_the_contacts() {
        let fixture = Fixture::installed().await;

        fs::write(&fixture.path, "").unwrap();
        fixture.reload().await.unwrap();

        assert_eq!(fixture.restore().await, vec![add(), remove(), add()]);
    }

    #[tokio::test]
    async fn naming_the_default_priority_leaves_the_contact_installed() {
        let fixture = Fixture::installed().await;

        fs::write(
            &fixture.path,
            format!("ipn:2.*.* via ipn:2.1.0 priority {PRIORITY}\n"),
        )
        .unwrap();
        fixture.reload().await.unwrap();

        assert_eq!(fixture.restore().await, vec![add()]);
    }

    #[tokio::test]
    async fn a_missing_plan_at_startup_installs_nothing() {
        let fixture = Fixture::without_plan();

        assert!(matches!(
            fixture.reload().await,
            Err(ReloadError::Load(LoadError::NotFound { .. }))
        ));

        assert_eq!(fixture.finish().await, vec![]);
    }

    #[tokio::test]
    async fn a_plan_that_fails_to_parse_at_startup_installs_nothing() {
        let fixture = Fixture::with_plan("ipn:2.*.* via Broken\n");

        assert!(matches!(
            fixture.reload().await,
            Err(ReloadError::Load(LoadError::Parse { .. }))
        ));

        assert_eq!(fixture.finish().await, vec![]);
    }
}
