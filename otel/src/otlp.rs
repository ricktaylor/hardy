//! The OpenTelemetry export stack: OTLP/gRPC providers for traces,
//! metrics, and logs, bridged into `tracing` and the `metrics` facade.

use std::env::{var, var_os};

use metrics::set_global_recorder;
use opentelemetry::{KeyValue, global, metrics::MeterProvider as _, trace::TracerProvider as _};
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_otlp::{
    LogExporter, MetricExporter, OTEL_EXPORTER_OTLP_ENDPOINT, OTEL_EXPORTER_OTLP_LOGS_ENDPOINT,
    OTEL_EXPORTER_OTLP_METRICS_ENDPOINT, OTEL_EXPORTER_OTLP_TRACES_ENDPOINT, SpanExporter,
    WithTonicConfig as _,
};
use opentelemetry_sdk::{
    Resource, error::OTelSdkResult, logs::SdkLoggerProvider, metrics::SdkMeterProvider,
    trace::SdkTracerProvider,
};
use opentelemetry_semantic_conventions::{SCHEMA_URL, resource::SERVICE_VERSION};
use tracing::{info, warn};
use tracing_opentelemetry::OpenTelemetryLayer;
use tracing_subscriber::{
    EnvFilter, Layer as _, fmt, layer::SubscriberExt as _, registry, util::SubscriberInitExt as _,
};

use crate::{InitError, LogLevel, Signal, metrics_otel::OpenTelemetryRecorder, tls::tls_config};

fn endpoint_configured() -> bool {
    var_os("OTEL_EXPORTER_OTLP_ENDPOINT").is_some()
        || var_os("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT").is_some()
        || var_os("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT").is_some()
        || var_os("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT").is_some()
}

// The endpoint a gRPC exporter dials when no variable names one;
// opentelemetry-otlp does not export its own constant for it.
const DEFAULT_ENDPOINT: &str = "http://localhost:4317";

/// Returns the endpoint `signal`'s exporter dials: the value `lookup` gives
/// for the signal's own variable, else for `OTEL_EXPORTER_OTLP_ENDPOINT`,
/// else the gRPC default.
fn endpoint(signal: Signal, lookup: impl Fn(&str) -> Option<String>) -> String {
    let signal_var = match signal {
        Signal::Traces => OTEL_EXPORTER_OTLP_TRACES_ENDPOINT,
        Signal::Metrics => OTEL_EXPORTER_OTLP_METRICS_ENDPOINT,
        Signal::Logs => OTEL_EXPORTER_OTLP_LOGS_ENDPOINT,
    };
    lookup(signal_var)
        .or_else(|| lookup(OTEL_EXPORTER_OTLP_ENDPOINT))
        .unwrap_or_else(|| DEFAULT_ENDPOINT.to_owned())
}

/// Returns the variable's value, as the exporters read it: unset and empty
/// are alike.
fn env_value(name: &str) -> Option<String> {
    var(name).ok().filter(|value| !value.is_empty())
}

fn build_tracer_provider(resource: &Resource) -> Result<SdkTracerProvider, InitError> {
    let mut builder = SpanExporter::builder().with_tonic();
    if let Some(config) = tls_config(Signal::Traces, &endpoint(Signal::Traces, env_value))? {
        builder = builder.with_tls_config(config);
    }
    let exporter = builder.build().map_err(|source| InitError::Exporter {
        signal: Signal::Traces,
        source,
    })?;
    Ok(SdkTracerProvider::builder()
        .with_resource(resource.clone())
        .with_batch_exporter(exporter)
        .build())
}

fn build_meter_provider(resource: &Resource) -> Result<SdkMeterProvider, InitError> {
    let mut builder = MetricExporter::builder().with_tonic();
    if let Some(config) = tls_config(Signal::Metrics, &endpoint(Signal::Metrics, env_value))? {
        builder = builder.with_tls_config(config);
    }
    let exporter = builder.build().map_err(|source| InitError::Exporter {
        signal: Signal::Metrics,
        source,
    })?;
    Ok(SdkMeterProvider::builder()
        .with_periodic_exporter(exporter)
        .with_resource(resource.clone())
        .build())
}

fn build_logger_provider(resource: &Resource) -> Result<SdkLoggerProvider, InitError> {
    let mut builder = LogExporter::builder().with_tonic();
    if let Some(config) = tls_config(Signal::Logs, &endpoint(Signal::Logs, env_value))? {
        builder = builder.with_tls_config(config);
    }
    let exporter = builder.build().map_err(|source| InitError::Exporter {
        signal: Signal::Logs,
        source,
    })?;
    Ok(SdkLoggerProvider::builder()
        .with_resource(resource.clone())
        .with_batch_exporter(exporter)
        .build())
}

// These crates' logs reach the bridge without OpenTelemetry context and
// would loop through the exporter
// (https://github.com/open-telemetry/opentelemetry-rust/issues/2877).
// Each entry is the target the crate logs under: `opentelemetry-otlp`
// logs under its package name.
const SUPPRESSED_CRATES: &[&str] = &[
    "reqwest",
    "tonic",
    "tower",
    "h2",
    "hyper_util",
    "opentelemetry-otlp",
    "opentelemetry_sdk",
];

/// Returns `base` with the [`SUPPRESSED_CRATES`] off, for the OpenTelemetry
/// bridge.
fn bridge_filter(base: EnvFilter) -> EnvFilter {
    SUPPRESSED_CRATES.iter().fold(base, |filter, crate_name| {
        filter.add_directive(
            format!("{crate_name}=off")
                .parse()
                .expect("a crate name with `=off` is a valid directive"),
        )
    })
}

/// Returns `base` with `opentelemetry` off, for the console.
///
/// The console cannot loop, so it keeps the user's `RUST_LOG` directives
/// for the [`SUPPRESSED_CRATES`], which an `=off` directive would replace;
/// the `opentelemetry` prefix keeps export failures off the console.
fn console_filter(base: EnvFilter) -> EnvFilter {
    base.add_directive(
        "opentelemetry=off"
            .parse()
            .expect("`opentelemetry=off` is a valid directive"),
    )
}

/// Installs the `tracing` subscriber at `level`, with OpenTelemetry
/// tracing, metrics, and logging providers.
///
/// Sets up OTLP/gRPC exporters for traces, metrics, and logs, installs a
/// `tracing-subscriber` with both a formatted console layer and an
/// OpenTelemetry bridge layer, and registers a `metrics` recorder backed by
/// OpenTelemetry. The returned [`OtelGuard`] must be held for the lifetime
/// of the application; dropping it shuts down all providers, each
/// exporting what is pending.
///
/// The log level defaults to `level` but can be overridden via the
/// `RUST_LOG` environment variable.
///
/// An exporter whose endpoint is `https` connects over TLS. It trusts the
/// certificates in the PEM file named by its signal's
/// `OTEL_EXPORTER_OTLP_{TRACES,METRICS,LOGS}_CERTIFICATE` variable or,
/// when that is unset, by `OTEL_EXPORTER_OTLP_CERTIFICATE`. With neither
/// set, it trusts the platform's root certificates, which `SSL_CERT_FILE`
/// and `SSL_CERT_DIR` override.
///
/// # Errors
///
/// Returns [`InitError::Exporter`] if an OTLP exporter refuses its
/// configuration, read from the `OTEL_EXPORTER_OTLP_*` environment
/// variables, or [`InitError::Certificate`] if an exporter with an `https`
/// endpoint cannot load the trusted certificate file named for it. Nothing
/// global is installed then.
///
/// # Panics
///
/// Panics if a global `metrics` recorder, `tracing` subscriber or `log`
/// logger is already installed, or if called outside a Tokio runtime,
/// which the exporters' gRPC channels need.
pub fn init(
    pkg_name: &'static str,
    pkg_ver: &'static str,
    level: LogLevel,
) -> Result<OtelGuard, InitError> {
    let resource = Resource::builder()
        .with_service_name(pkg_name)
        .with_schema_url([KeyValue::new(SERVICE_VERSION, pkg_ver)], SCHEMA_URL)
        .build();

    let tracer_provider = build_tracer_provider(&resource)?;
    let meter_provider = build_meter_provider(&resource)?;
    let logger_provider = build_logger_provider(&resource)?;

    // The recorder goes first: a second `init` panics here, before it
    // replaces the global tracer provider.
    set_global_recorder(OpenTelemetryRecorder::new(meter_provider.meter(pkg_name)))
        .expect("no other `metrics` recorder is installed");
    // The global provider serves `global::tracer()` callers; the guard keeps
    // a clone to shut down.
    global::set_tracer_provider(tracer_provider.clone());

    let log_layer = OpenTelemetryTracingBridge::new(&logger_provider)
        .with_filter(bridge_filter(level.env_filter()));
    let console_layer = fmt::layer().with_filter(console_filter(level.env_filter()));
    let trace_layer = OpenTelemetryLayer::new(tracer_provider.tracer(pkg_name))
        .with_filter(bridge_filter(level.env_filter()));

    registry()
        .with(log_layer)
        .with(console_layer)
        .with(trace_layer)
        .init();

    info!(
        traces = %endpoint(Signal::Traces, env_value),
        metrics = %endpoint(Signal::Metrics, env_value),
        logs = %endpoint(Signal::Logs, env_value),
        "exporting telemetry over OTLP/gRPC"
    );

    Ok(OtelGuard {
        tracer_provider,
        meter_provider,
        logger_provider,
        endpoint_configured: endpoint_configured(),
    })
}

/// RAII guard that owns the OpenTelemetry trace, metric, and log providers.
///
/// Dropping this guard shuts down each provider, which exports what is
/// pending. Hold it in `main` until the application exits, and drop it
/// within a multi-threaded Tokio runtime: the drop blocks its thread while
/// the exports run, and on a current-thread runtime the exporters' gRPC
/// tasks cannot run meanwhile, so the exports wait out their timeouts and
/// are lost.
#[must_use = "dropping the OtelGuard immediately shuts down all telemetry exporters"]
#[derive(Debug)]
pub struct OtelGuard {
    tracer_provider: SdkTracerProvider,
    meter_provider: SdkMeterProvider,
    logger_provider: SdkLoggerProvider,
    endpoint_configured: bool,
}

impl OtelGuard {
    /// Exports all pending telemetry now, without waiting for the batch and
    /// periodic export intervals (60s for metrics).
    ///
    /// Dropping the guard needs no flush first: each provider's shutdown
    /// exports what is pending.
    pub fn force_flush(&self) {
        self.report(
            self.tracer_provider.force_flush(),
            "OTEL tracer flush failed",
        );
        self.report(self.meter_provider.force_flush(), "OTEL meter flush failed");
        self.report_logger(
            self.logger_provider.force_flush(),
            "OTEL logger flush failed",
        );
    }

    /// Logs `message` with the error if `result` is one and an endpoint is
    /// configured; without one, every export fails.
    fn report(&self, result: OTelSdkResult, message: &str) {
        if let Err(e) = result
            && self.endpoint_configured
        {
            warn!(error = %e, "{message}");
        }
    }

    /// As [`report`](Self::report), but writes to stderr: a failure of the
    /// logger provider is not logged through it.
    fn report_logger(&self, result: OTelSdkResult, message: &str) {
        if let Err(e) = result
            && self.endpoint_configured
        {
            eprintln!("Warning: {message}: {e}");
        }
    }
}

impl Drop for OtelGuard {
    fn drop(&mut self) {
        // The logger provider shuts down last, so the other two can still
        // log through it.
        self.report(
            self.tracer_provider.shutdown(),
            "OTEL tracer provider did not shut down cleanly",
        );
        self.report(
            self.meter_provider.shutdown(),
            "OTEL meter provider did not shut down cleanly",
        );
        self.report_logger(
            self.logger_provider.shutdown(),
            "OTEL logger provider did not shut down cleanly",
        );
    }
}

#[cfg(test)]
mod tests {
    use tracing::{Level, enabled, subscriber::with_default};

    use super::*;

    // What `LogLevel::env_filter` returns for `RUST_LOG=info,tonic=debug`.
    const RUST_LOG: &str = "info,tonic=debug";

    #[test]
    fn the_bridge_turns_the_exporters_crates_off() {
        let filter = bridge_filter(EnvFilter::new(RUST_LOG));

        assert_eq!(
            filter.to_string(),
            "opentelemetry-otlp=off,opentelemetry_sdk=off,hyper_util=off,reqwest=off,tower=off,tonic=off,h2=off,info"
        );
        with_default(registry().with(filter), || {
            assert!(enabled!(target: "hardy_bpa", Level::INFO));
            assert!(!enabled!(target: "hardy_bpa", Level::DEBUG));
            assert!(!enabled!(target: "tonic", Level::ERROR));
            assert!(!enabled!(target: "opentelemetry-otlp", Level::ERROR));
        });
    }

    #[test]
    fn the_console_keeps_rust_log_and_turns_opentelemetry_off() {
        let filter = console_filter(EnvFilter::new(RUST_LOG));

        assert_eq!(filter.to_string(), "opentelemetry=off,tonic=debug,info");
        with_default(registry().with(filter), || {
            assert!(enabled!(target: "tonic", Level::DEBUG));
            assert!(!enabled!(target: "opentelemetry_sdk", Level::ERROR));
            assert!(!enabled!(target: "opentelemetry-otlp", Level::ERROR));
        });
    }

    #[test]
    fn each_signal_reads_its_own_endpoint_first() {
        let lookup = |name: &str| Some(format!("http://{name}"));

        assert_eq!(
            endpoint(Signal::Traces, lookup),
            "http://OTEL_EXPORTER_OTLP_TRACES_ENDPOINT"
        );
        assert_eq!(
            endpoint(Signal::Metrics, lookup),
            "http://OTEL_EXPORTER_OTLP_METRICS_ENDPOINT"
        );
        assert_eq!(
            endpoint(Signal::Logs, lookup),
            "http://OTEL_EXPORTER_OTLP_LOGS_ENDPOINT"
        );
    }

    #[test]
    fn the_shared_endpoint_stands_in_for_a_signal_endpoint() {
        let lookup = |name: &str| {
            (name == "OTEL_EXPORTER_OTLP_ENDPOINT").then(|| "http://collector:4317".to_owned())
        };

        assert_eq!(endpoint(Signal::Metrics, lookup), "http://collector:4317");
    }

    #[test]
    fn without_a_variable_the_endpoint_is_the_grpc_default() {
        assert_eq!(endpoint(Signal::Logs, |_| None), "http://localhost:4317");
    }
}
