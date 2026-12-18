//! Logging and OpenTelemetry integration for Hardy binaries.
//!
//! [`LogLevel`] is the `log-level` setting every Hardy server binary reads
//! from its configuration, and [`init`] installs the binary's `tracing`
//! subscriber at that level, returning an [`OtelGuard`] to hold until exit.
//! Without the `otlp` feature, `init` installs console logging only and the
//! guard holds nothing. With it, `init` also installs the full OpenTelemetry
//! observability stack — distributed traces, metrics, and structured logs
//! exported via OTLP/gRPC — and the guard's [`Drop`] shuts down every
//! provider, each exporting what is pending. A binary calls `init` the same
//! way in both builds.
//!
//! Either way, the `RUST_LOG` environment variable overrides the configured
//! level.
//!
//! # Key types
//!
//! - [`LogLevel`] — the `log-level` setting, `info` unless configured.
//! - [`init`] / [`OtelGuard`] — the subscriber, and the guard to hold.
//! - [`InitError`] — an OTLP exporter refusing its configuration, or a
//!   trusted certificate file it cannot load.
//!
//! # Feature flags
//!
//! - `serde` — adds `Serialize`/`Deserialize` impls to [`LogLevel`].
//! - `otlp` — adds the OTLP/gRPC exporters for traces, metrics, and logs,
//!   with TLS to an `https` endpoint, and the `metrics` facade recorder, to
//!   what [`init`] installs.

#[cfg(not(feature = "otlp"))]
mod console;
#[cfg(feature = "otlp")]
mod metrics_otel;
#[cfg(feature = "otlp")]
mod otlp;
#[cfg(feature = "otlp")]
mod tls;

use core::{
    fmt::{self, Display, Formatter},
    str::FromStr,
};
use std::env::var;
#[cfg(feature = "otlp")]
use std::{io, path::PathBuf};

#[cfg(feature = "otlp")]
pub use opentelemetry_otlp::ExporterBuildError;
#[cfg(feature = "serde")]
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};
use thiserror::Error;
use tracing::{Level, level_filters::LevelFilter};
use tracing_subscriber::EnvFilter;

#[cfg(not(feature = "otlp"))]
pub use self::console::{OtelGuard, init};
#[cfg(feature = "otlp")]
pub use self::otlp::{OtelGuard, init};

/// The crates whose logs reach the bridge without OpenTelemetry context and
/// would loop through the exporter
/// ([opentelemetry-rust#2877](https://github.com/open-telemetry/opentelemetry-rust/issues/2877)).
///
/// Each entry is the target the crate logs under: `opentelemetry-otlp` logs
/// under its package name.
const SUPPRESSED_CRATES: &[&str] = &[
    "reqwest",
    "tonic",
    "tower",
    "h2",
    "hyper_util",
    "opentelemetry-otlp",
    "opentelemetry_sdk",
];

/// The `log-level` setting of a Hardy server binary: [`Level::INFO`]
/// unless configured.
///
/// Parses from `error`, `warn`, `info`, `debug`, or `trace` (in any case)
/// or their numeric forms `1` to `5`; `off` is refused, so errors are
/// logged unless `RUST_LOG` says otherwise. With the `serde` feature it
/// (de)serializes the same way, writing the lowercase name. The
/// `RUST_LOG` environment variable, when it holds a valid directive,
/// overrides it.
///
/// Levels order as [`Level`]s do: a more verbose level is the greater, so
/// `TRACE` is greater than `ERROR`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LogLevel(Level);

impl LogLevel {
    /// Returns the filter every subscriber layer starts from: `RUST_LOG`
    /// when it holds a valid directive, otherwise this level.
    pub(crate) fn env_filter(self) -> EnvFilter {
        EnvFilter::builder()
            .with_default_directive(self.0.into())
            .from_env_lossy()
    }

    /// Returns the console layer's filter: [`env_filter`](Self::env_filter)
    /// with the [`SUPPRESSED_CRATES`] and `opentelemetry` off, unless
    /// `RUST_LOG` names them.
    pub(crate) fn console_filter(self) -> EnvFilter {
        console_filter(
            self.env_filter(),
            &var(EnvFilter::DEFAULT_ENV).unwrap_or_default(),
        )
    }
}

/// Returns `base` with the [`SUPPRESSED_CRATES`] and `opentelemetry` off,
/// then with the directives in `rust_log` added again.
///
/// `opentelemetry` matches every `opentelemetry*` target, so the exporters'
/// own failures stay off the console. An `EnvFilter` keeps the directive
/// added last for a target, so a target that `rust_log` names keeps the
/// level given there.
fn console_filter(base: EnvFilter, rust_log: &str) -> EnvFilter {
    let filter = SUPPRESSED_CRATES
        .iter()
        .chain(&["opentelemetry"])
        .fold(base, |filter, target| {
            filter.add_directive(
                format!("{target}=off")
                    .parse()
                    .expect("a target with `=off` is a valid directive"),
            )
        });
    rust_log
        .split(',')
        .filter_map(|directive| directive.parse().ok())
        .fold(filter, EnvFilter::add_directive)
}

impl Default for LogLevel {
    fn default() -> Self {
        Self(Level::INFO)
    }
}

impl From<Level> for LogLevel {
    fn from(level: Level) -> Self {
        Self(level)
    }
}

impl From<LogLevel> for Level {
    fn from(level: LogLevel) -> Self {
        level.0
    }
}

impl PartialEq<Level> for LogLevel {
    fn eq(&self, other: &Level) -> bool {
        self.0 == *other
    }
}

impl PartialEq<LogLevel> for Level {
    fn eq(&self, other: &LogLevel) -> bool {
        *self == other.0
    }
}

impl Display for LogLevel {
    /// Writes the lowercase level name, the spelling the config files use.
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        Display::fmt(&LevelFilter::from_level(self.0), f)
    }
}

/// An error from [`init`].
///
/// Without the `otlp` feature `init` cannot fail, and this enum has no
/// variants.
#[derive(Debug, Error)]
pub enum InitError {
    /// An OTLP exporter refused its configuration, read from the
    /// `OTEL_EXPORTER_OTLP_*` environment variables.
    #[cfg(feature = "otlp")]
    #[error("the OTLP {signal} exporter refused its configuration")]
    Exporter {
        /// The signal whose exporter failed.
        signal: Signal,
        /// The exporter's error, naming the setting.
        source: ExporterBuildError,
    },
    /// An OTLP exporter with an `https` endpoint cannot load the trusted
    /// certificate file its `OTEL_EXPORTER_OTLP_*CERTIFICATE` variable
    /// names.
    #[cfg(feature = "otlp")]
    #[error(
        "the OTLP {signal} exporter cannot load the trusted certificate file '{}' named by {var}",
        path.display()
    )]
    Certificate {
        /// The signal whose exporter failed.
        signal: Signal,
        /// The variable that names the file.
        var: &'static str,
        /// The file.
        path: PathBuf,
        /// The read error, or an [`InvalidData`](io::ErrorKind::InvalidData)
        /// error for a file that holds no PEM certificate or a malformed one.
        source: io::Error,
    },
}

/// An OpenTelemetry signal, each exported by its own OTLP exporter.
#[cfg(feature = "otlp")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Signal {
    /// Spans.
    Traces,
    /// Measurements from the `metrics` facade.
    Metrics,
    /// Log records.
    Logs,
}

#[cfg(feature = "otlp")]
impl Display for Signal {
    /// Writes the lowercase name, as in `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`.
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.pad(match self {
            Self::Traces => "traces",
            Self::Metrics => "metrics",
            Self::Logs => "logs",
        })
    }
}

/// An error from parsing a [`LogLevel`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ParseLogLevelError {
    /// The input names no level.
    #[error("invalid log level '{0}': expected error, warn, info, debug, trace, or a number 1-5")]
    Unknown(String),
}

impl FromStr for LogLevel {
    type Err = ParseLogLevelError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        s.parse()
            .map(Self)
            .map_err(|_| ParseLogLevelError::Unknown(s.to_owned()))
    }
}

#[cfg(feature = "serde")]
impl Serialize for LogLevel {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

#[cfg(feature = "serde")]
impl<'de> Deserialize<'de> for LogLevel {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(D::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use tracing::{enabled, subscriber::with_default};
    use tracing_subscriber::{layer::SubscriberExt as _, registry};

    use super::*;

    #[test]
    fn the_console_turns_the_exporters_crates_off() {
        // What `LogLevel::env_filter` returns at `debug` with `RUST_LOG`
        // unset.
        let filter = console_filter(EnvFilter::new("debug"), "");

        assert_eq!(
            filter.to_string(),
            "opentelemetry-otlp=off,opentelemetry_sdk=off,opentelemetry=off,hyper_util=off,reqwest=off,tower=off,tonic=off,h2=off,debug"
        );
        with_default(registry().with(filter), || {
            assert!(enabled!(target: "hardy_bpa", Level::DEBUG));
            assert!(!enabled!(target: "tonic", Level::ERROR));
            assert!(!enabled!(target: "opentelemetry", Level::ERROR));
        });
    }

    #[test]
    fn a_crate_that_rust_log_names_keeps_its_level_on_the_console() {
        let rust_log = "info,tonic=debug";
        let filter = console_filter(EnvFilter::new(rust_log), rust_log);

        assert_eq!(
            filter.to_string(),
            "opentelemetry-otlp=off,opentelemetry_sdk=off,opentelemetry=off,hyper_util=off,reqwest=off,tower=off,tonic=debug,h2=off,info"
        );
        with_default(registry().with(filter), || {
            assert!(enabled!(target: "tonic", Level::DEBUG));
            assert!(!enabled!(target: "h2", Level::ERROR));
            assert!(!enabled!(target: "opentelemetry", Level::ERROR));
        });
    }
}
