//! `spawn!` with the `instrument` feature.

use hardy_async::{TaskPool, spawn};
use tracing::{Level, Span, subscriber::set_default};
use tracing_subscriber::{filter::LevelFilter, layer::SubscriberExt as _, registry};

// hardy-otel exports the spans at the configured level, `info` by default.
// A task span below it would not be exported, and its `follows_from` link
// to the spawning span would be lost with it.
#[tokio::test]
async fn the_task_span_is_enabled_at_info() {
    let _subscriber = set_default(registry().with(LevelFilter::INFO));
    let pool = TaskPool::new();

    let level = spawn!(pool, "task", async {
        Span::current().metadata().map(|metadata| *metadata.level())
    })
    .await
    .unwrap();

    assert_eq!(level, Some(Level::INFO));
}

#[tokio::test]
async fn the_task_span_with_fields_is_enabled_at_info() {
    let _subscriber = set_default(registry().with(LevelFilter::INFO));
    let pool = TaskPool::new();

    let level = spawn!(pool, "task", (n = 1), async {
        Span::current().metadata().map(|metadata| *metadata.level())
    })
    .await
    .unwrap();

    assert_eq!(level, Some(Level::INFO));
}
