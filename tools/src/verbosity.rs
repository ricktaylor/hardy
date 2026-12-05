use std::io::stderr;

use clap::ValueEnum;
use tracing::{
    Level,
    subscriber::{SetGlobalDefaultError, set_global_default},
};
use tracing_subscriber::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Verbosity {
    /// Most verbose, all internal details
    #[value(name = "trace")]
    Trace,

    /// Debug information
    #[value(name = "debug")]
    Debug,

    /// Informational messages
    #[value(name = "info")]
    Info,

    /// Warnings only
    #[value(name = "warn")]
    Warn,

    /// Errors only
    #[value(name = "error")]
    Error,
}

impl From<Verbosity> for Level {
    fn from(value: Verbosity) -> Self {
        match value {
            Verbosity::Trace => Level::TRACE,
            Verbosity::Debug => Level::DEBUG,
            Verbosity::Info => Level::INFO,
            Verbosity::Warn => Level::WARN,
            Verbosity::Error => Level::ERROR,
        }
    }
}

impl Verbosity {
    // Diagnostics go to standard error, leaving standard output to the
    // lines a caller reads.
    pub fn set_global_default(self) -> Result<(), SetGlobalDefaultError> {
        let level = Level::from(self);
        set_global_default(
            fmt()
                .with_max_level(level)
                .with_target(level > Level::INFO)
                .with_writer(stderr)
                .finish(),
        )
    }
}
