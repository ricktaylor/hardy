//! The OpenTelemetry export stack: OTLP/gRPC providers for traces,
//! metrics, and logs, bridged into `tracing` and the `metrics` facade.

use std::{env::var_os, error::Error};

use metrics::set_global_recorder;
use opentelemetry::{KeyValue, global, metrics::MeterProvider as _, trace::TracerProvider as _};
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_otlp::{LogExporter, MetricExporter, SpanExporter};
use opentelemetry_sdk::{
    Resource,
    error::{OTelSdkError, OTelSdkResult},
    logs::SdkLoggerProvider,
    metrics::SdkMeterProvider,
    trace::SdkTracerProvider,
};
use opentelemetry_semantic_conventions::{SCHEMA_URL, resource::SERVICE_VERSION};
use tracing::warn;
use tracing_opentelemetry::OpenTelemetryLayer;
use tracing_subscriber::{
    EnvFilter, Layer as _, fmt, layer::SubscriberExt as _, registry, util::SubscriberInitExt as _,
};

use crate::{LogLevel, SUPPRESSED_CRATES, metrics_otel::OpenTelemetryRecorder};

fn endpoint_configured() -> bool {
    var_os("OTEL_EXPORTER_OTLP_ENDPOINT").is_some()
        || var_os("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT").is_some()
        || var_os("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT").is_some()
        || var_os("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT").is_some()
}

fn init_tracer(resource: &Resource) -> SdkTracerProvider {
    let exporter = SpanExporter::builder()
        .with_tonic()
        .build()
        .expect("Failed to create span exporter");

    let tracer_provider = SdkTracerProvider::builder()
        .with_resource(resource.clone())
        .with_batch_exporter(exporter)
        .build();

    // The global provider serves `global::tracer()` callers; the returned
    // clone is the one `OtelGuard` shuts down.
    global::set_tracer_provider(tracer_provider.clone());

    tracer_provider
}

fn init_metrics(resource: &Resource, pkg_name: &'static str) -> SdkMeterProvider {
    let exporter = MetricExporter::builder()
        .with_tonic()
        .build()
        .expect("Failed to create metric exporter");

    let meter_provider = SdkMeterProvider::builder()
        .with_periodic_exporter(exporter)
        .with_resource(resource.clone())
        .build();

    let meter = meter_provider.meter(pkg_name);
    let recorder = OpenTelemetryRecorder::new(meter);
    set_global_recorder(recorder).expect("failed to install recorder");

    meter_provider
}

fn init_logs(resource: &Resource) -> SdkLoggerProvider {
    let exporter = LogExporter::builder()
        .with_tonic()
        .build()
        .expect("Failed to create log exporter");

    SdkLoggerProvider::builder()
        .with_resource(resource.clone())
        .with_batch_exporter(exporter)
        .build()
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
/// # Panics
///
/// Panics if an OTLP exporter cannot be built, or if a global `metrics`
/// recorder or `tracing` subscriber is already installed.
pub fn init(pkg_name: &'static str, pkg_ver: &'static str, level: LogLevel) -> OtelGuard {
    let resource = Resource::builder()
        .with_service_name(pkg_name)
        .with_schema_url([KeyValue::new(SERVICE_VERSION, pkg_ver)], SCHEMA_URL)
        .build();

    let tracer_provider = init_tracer(&resource);
    let meter_provider = init_metrics(&resource, pkg_name);
    let logger_provider = init_logs(&resource);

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

    OtelGuard {
        tracer_provider,
        meter_provider,
        logger_provider,
        endpoint_configured: endpoint_configured(),
    }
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
            ("traces", self.tracer_provider.force_flush()),
            ("metrics", self.meter_provider.force_flush()),
        ] {
            if let Some(e) = self.failure(result) {
                warn!(
                    error = &e as &dyn Error,
                    otlp.signal = signal,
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
            ("traces", self.tracer_provider.shutdown()),
            ("metrics", self.meter_provider.shutdown()),
        ] {
            if let Some(e) = self.failure(result) {
                warn!(
                    error = &e as &dyn Error,
                    otlp.signal = signal,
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
}
