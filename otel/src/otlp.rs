//! The OpenTelemetry export stack: OTLP/gRPC providers for traces,
//! metrics, and logs, bridged into `tracing` and the `metrics` facade.

use std::{env::var, error::Error};

use metrics::set_global_recorder;
use opentelemetry::{KeyValue, global, metrics::MeterProvider as _, trace::TracerProvider as _};
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_otlp::{
    LogExporter, MetricExporter, OTEL_EXPORTER_OTLP_ENDPOINT, OTEL_EXPORTER_OTLP_INSECURE,
    OTEL_EXPORTER_OTLP_LOGS_ENDPOINT, OTEL_EXPORTER_OTLP_LOGS_INSECURE,
    OTEL_EXPORTER_OTLP_METRICS_ENDPOINT, OTEL_EXPORTER_OTLP_METRICS_INSECURE,
    OTEL_EXPORTER_OTLP_TRACES_ENDPOINT, OTEL_EXPORTER_OTLP_TRACES_INSECURE, SpanExporter,
    WithTonicConfig as _,
};
use opentelemetry_sdk::{
    Resource,
    error::{OTelSdkError, OTelSdkResult},
    logs::SdkLoggerProvider,
    metrics::SdkMeterProvider,
    trace::SdkTracerProvider,
};
use opentelemetry_semantic_conventions::{SCHEMA_URL, resource::SERVICE_VERSION};
use tracing::{info, warn};
use tracing_opentelemetry::OpenTelemetryLayer;
use tracing_subscriber::{
    EnvFilter, Layer as _, fmt, layer::SubscriberExt as _, registry, util::SubscriberInitExt as _,
};

use crate::{
    InitError, LogLevel, SUPPRESSED_CRATES, Signal, metrics_otel::OpenTelemetryRecorder,
    tls::tls_config,
};

/// Returns whether `lookup` finds an endpoint variable, an empty one
/// counting as unset, as opentelemetry-otlp reads it.
fn endpoint_configured(lookup: impl Fn(&str) -> Option<String>) -> bool {
    [
        OTEL_EXPORTER_OTLP_ENDPOINT,
        OTEL_EXPORTER_OTLP_TRACES_ENDPOINT,
        OTEL_EXPORTER_OTLP_METRICS_ENDPOINT,
        OTEL_EXPORTER_OTLP_LOGS_ENDPOINT,
    ]
    .into_iter()
    .any(|name| lookup(name).is_some_and(|value| !value.is_empty()))
}

/// The endpoint a gRPC exporter dials when no variable names one.
///
/// opentelemetry-otlp does not export its own constant for it.
const DEFAULT_ENDPOINT: &str = "http://localhost:4317";

/// Returns the endpoint `signal`'s exporter dials, resolved from the
/// variables `lookup` reads as opentelemetry-otlp resolves it.
///
/// The endpoint is the signal's own variable, else
/// `OTEL_EXPORTER_OTLP_ENDPOINT`, else the gRPC default, and an empty
/// variable counts as unset. An endpoint without a scheme gets `http://`
/// if the signal's `INSECURE` variable, or `OTEL_EXPORTER_OTLP_INSECURE`
/// when that is unset, is `true`, and `https://` otherwise.
fn endpoint(signal: Signal, lookup: impl Fn(&str) -> Option<String>) -> String {
    let (endpoint_var, insecure_var) = match signal {
        Signal::Traces => (
            OTEL_EXPORTER_OTLP_TRACES_ENDPOINT,
            OTEL_EXPORTER_OTLP_TRACES_INSECURE,
        ),
        Signal::Metrics => (
            OTEL_EXPORTER_OTLP_METRICS_ENDPOINT,
            OTEL_EXPORTER_OTLP_METRICS_INSECURE,
        ),
        Signal::Logs => (
            OTEL_EXPORTER_OTLP_LOGS_ENDPOINT,
            OTEL_EXPORTER_OTLP_LOGS_INSECURE,
        ),
    };
    let endpoint = [endpoint_var, OTEL_EXPORTER_OTLP_ENDPOINT]
        .into_iter()
        .find_map(|name| lookup(name).filter(|value| !value.is_empty()))
        .unwrap_or_else(|| DEFAULT_ENDPOINT.to_owned());
    // opentelemetry-otlp's test: a scheme ends at a `://` that no `/`, `?`
    // or `#` precedes.
    if endpoint
        .split_once("://")
        .is_some_and(|(scheme, _)| !scheme.contains(['/', '?', '#']))
    {
        return endpoint;
    }
    let insecure = lookup(insecure_var)
        .or_else(|| lookup(OTEL_EXPORTER_OTLP_INSECURE))
        .is_some_and(|value| value.eq_ignore_ascii_case("true"));
    let scheme = if insecure { "http" } else { "https" };
    format!("{scheme}://{endpoint}")
}

fn env_value(name: &str) -> Option<String> {
    var(name).ok()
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
    let console_layer = fmt::layer().with_filter(level.console_filter());
    let trace_layer = OpenTelemetryLayer::new(tracer_provider.tracer(pkg_name))
        .with_filter(bridge_filter(level.env_filter()));

    registry()
        .with(log_layer)
        .with(console_layer)
        .with(trace_layer)
        .init();

    info!(
        otlp.traces.endpoint = %endpoint(Signal::Traces, env_value),
        otlp.metrics.endpoint = %endpoint(Signal::Metrics, env_value),
        otlp.logs.endpoint = %endpoint(Signal::Logs, env_value),
        "exporting telemetry over OTLP/gRPC"
    );

    Ok(OtelGuard {
        tracer_provider,
        meter_provider,
        logger_provider,
        endpoint_configured: endpoint_configured(env_value),
    })
}

/// RAII guard that owns the OpenTelemetry trace, metric, and log providers.
///
/// Dropping this guard shuts down each provider, which exports what is
/// pending. Hold it in `main` until the application exits, and drop it
/// within a multi-threaded Tokio runtime: the drop blocks its thread while
/// the exports run, and on a current-thread runtime the exporters' gRPC
/// tasks cannot run meanwhile, so the exports wait until their timeouts
/// expire and are lost.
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
        for (signal, result) in [
            (Signal::Traces, self.tracer_provider.force_flush()),
            (Signal::Metrics, self.meter_provider.force_flush()),
        ] {
            if let Some(e) = self.failure(result) {
                warn!(
                    error = &e as &dyn Error,
                    otlp.signal = %signal,
                    "OTLP provider flush failed"
                );
            }
        }
        if let Some(e) = self.failure(self.logger_provider.force_flush()) {
            eprintln!("Warning: OTLP logs provider flush failed: {e}");
        }
    }

    /// Returns the error in `result` if an endpoint is configured.
    ///
    /// Without an endpoint every export fails, so the failure says nothing.
    /// A failure of the logger provider cannot be logged through it, so the
    /// callers write that one to stderr.
    fn failure(&self, result: OTelSdkResult) -> Option<OTelSdkError> {
        result.err().filter(|_| self.endpoint_configured)
    }
}

impl Drop for OtelGuard {
    fn drop(&mut self) {
        // The logger provider shuts down last, so the other two can still
        // log through it.
        for (signal, result) in [
            (Signal::Traces, self.tracer_provider.shutdown()),
            (Signal::Metrics, self.meter_provider.shutdown()),
        ] {
            if let Some(e) = self.failure(result) {
                warn!(
                    error = &e as &dyn Error,
                    otlp.signal = %signal,
                    "OTLP provider shutdown failed"
                );
            }
        }
        if let Some(e) = self.failure(self.logger_provider.shutdown()) {
            eprintln!("Warning: OTLP logs provider shutdown failed: {e}");
        }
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

    #[test]
    fn an_empty_variable_counts_as_unset() {
        let lookup = |name: &str| match name {
            OTEL_EXPORTER_OTLP_TRACES_ENDPOINT => Some(String::new()),
            OTEL_EXPORTER_OTLP_ENDPOINT => Some("http://collector:4317".to_owned()),
            _ => None,
        };

        assert_eq!(endpoint(Signal::Traces, lookup), "http://collector:4317");
    }

    #[test]
    fn an_endpoint_without_a_scheme_is_https_unless_insecure() {
        let lookup = |insecure: Option<&'static str>| {
            move |name: &str| match name {
                OTEL_EXPORTER_OTLP_ENDPOINT => Some("collector:4317".to_owned()),
                OTEL_EXPORTER_OTLP_INSECURE => insecure.map(str::to_owned),
                _ => None,
            }
        };

        assert_eq!(
            endpoint(Signal::Logs, lookup(None)),
            "https://collector:4317"
        );
        assert_eq!(
            endpoint(Signal::Logs, lookup(Some("false"))),
            "https://collector:4317"
        );
        assert_eq!(
            endpoint(Signal::Logs, lookup(Some("TRUE"))),
            "http://collector:4317"
        );
    }

    #[test]
    fn a_signal_insecure_variable_overrides_the_shared_one() {
        let lookup = |name: &str| match name {
            OTEL_EXPORTER_OTLP_ENDPOINT => Some("collector:4317".to_owned()),
            OTEL_EXPORTER_OTLP_INSECURE => Some("true".to_owned()),
            OTEL_EXPORTER_OTLP_METRICS_INSECURE => Some(String::new()),
            _ => None,
        };

        assert_eq!(endpoint(Signal::Metrics, lookup), "https://collector:4317");
        assert_eq!(endpoint(Signal::Traces, lookup), "http://collector:4317");
    }

    #[test]
    fn an_endpoint_with_a_scheme_is_dialled_as_given() {
        let lookup = |name: &str| match name {
            OTEL_EXPORTER_OTLP_TRACES_ENDPOINT => Some("unix:///run/otel.sock".to_owned()),
            OTEL_EXPORTER_OTLP_LOGS_ENDPOINT => Some("https://collector:4317".to_owned()),
            _ => Some("true".to_owned()),
        };

        assert_eq!(endpoint(Signal::Traces, lookup), "unix:///run/otel.sock");
        assert_eq!(endpoint(Signal::Logs, lookup), "https://collector:4317");
    }

    #[test]
    fn an_empty_endpoint_variable_is_not_configured() {
        let empty = |name: &str| (name == OTEL_EXPORTER_OTLP_ENDPOINT).then(String::new);
        let logs = |name: &str| {
            (name == OTEL_EXPORTER_OTLP_LOGS_ENDPOINT).then(|| "collector:4317".to_owned())
        };

        assert!(!endpoint_configured(empty));
        assert!(endpoint_configured(logs));
    }
}
