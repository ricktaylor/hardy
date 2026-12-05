use std::{future::Future, process::exit};

use anyhow::{Context as _, Error};
use tokio::runtime::Builder;

use crate::verbosity::Verbosity;

/// The code a subcommand exits with.
///
/// Each subcommand gives `1` a meaning of its own, so each has its own enum;
/// what an error that stopped the command exits with is the same everywhere.
pub trait Code: Copy + Into<i32> {
    /// The code for an error that stopped the command.
    const ERROR: Self;

    /// Prints `error` and the causes behind it to standard error, then exits
    /// with [`Self::ERROR`].
    fn fail(error: Error) -> ! {
        eprintln!("Error: {error:#}");
        exit(Self::ERROR.into())
    }

    /// The value in `result`, or [`Self::fail`] with the error in it.
    fn or_fail<T, E: Into<Error>>(result: Result<T, E>) -> T {
        match result {
            Ok(value) => value,
            Err(error) => Self::fail(error.into()),
        }
    }
}

/// Runs `command` on a new multi-threaded runtime and exits with the code it
/// returns.
///
/// Tracing is installed first, so the runtime's own diagnostics are subject
/// to `verbosity` too.
pub fn run<T: Code>(
    verbosity: Option<Verbosity>,
    command: impl Future<Output = anyhow::Result<T>>,
) -> ! {
    if let Some(verbosity) = verbosity {
        T::or_fail(
            verbosity
                .set_global_default()
                .context("Failed to install the tracing subscriber"),
        );
    }

    let runtime = T::or_fail(
        Builder::new_multi_thread()
            .enable_all()
            .build()
            .context("Failed to build the tokio runtime"),
    );

    match runtime.block_on(command) {
        Ok(code) => exit(code.into()),
        Err(e) => T::fail(e),
    }
}
