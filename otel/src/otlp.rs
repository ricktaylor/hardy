//! The OpenTelemetry export stack: OTLP/gRPC providers for traces,
//! metrics, and logs, bridged into `tracing` and the `metrics` facade.

use std::env::var_os;

use metrics::set_global_recorder;
use opentelemetry::{KeyValue, global, metrics::MeterProvider as _, trace::TracerProvider as _};
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_otlp::{LogExporter, MetricExporter, SpanExporter, WithTonicConfig as _};
use opentelemetry_sdk::{
    Resource, logs::SdkLoggerProvider, metrics::SdkMeterProvider, trace::SdkTracerProvider,
};
use opentelemetry_semantic_conventions::{SCHEMA_URL, resource::SERVICE_VERSION};
use tracing_opentelemetry::OpenTelemetryLayer;
use tracing_subscriber::{
    Layer as _, fmt, layer::SubscriberExt as _, registry, util::SubscriberInitExt as _,
};

use crate::{
    InitError, LogLevel,
    metrics_otel::OpenTelemetryRecorder,
    tls::{LOGS, METRICS, TRACES, tls_config},
};

fn endpoint_configured() -> bool {
    var_os("OTEL_EXPORTER_OTLP_ENDPOINT").is_some()
        || var_os("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT").is_some()
        || var_os("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT").is_some()
        || var_os("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT").is_some()
}

fn build_tracer_provider(resource: &Resource) -> Result<SdkTracerProvider, InitError> {
    let mut builder = SpanExporter::builder().with_tonic();
    if let Some(config) = tls_config(&TRACES)? {
        builder = builder.with_tls_config(config);
    }
    let exporter = builder.build().map_err(|source| InitError::Exporter {
        signal: TRACES.name,
        source,
    })?;
    Ok(SdkTracerProvider::builder()
        .with_resource(resource.clone())
        .with_batch_exporter(exporter)
        .build())
}

fn build_meter_provider(resource: &Resource) -> Result<SdkMeterProvider, InitError> {
    let mut builder = MetricExporter::builder().with_tonic();
    if let Some(config) = tls_config(&METRICS)? {
        builder = builder.with_tls_config(config);
    }
    let exporter = builder.build().map_err(|source| InitError::Exporter {
        signal: METRICS.name,
        source,
    })?;
    Ok(SdkMeterProvider::builder()
        .with_periodic_exporter(exporter)
        .with_resource(resource.clone())
        .build())
}

fn build_logger_provider(resource: &Resource) -> Result<SdkLoggerProvider, InitError> {
    let mut builder = LogExporter::builder().with_tonic();
    if let Some(config) = tls_config(&LOGS)? {
        builder = builder.with_tls_config(config);
    }
    let exporter = builder.build().map_err(|source| InitError::Exporter {
        signal: LOGS.name,
        source,
    })?;
    Ok(SdkLoggerProvider::builder()
        .with_resource(resource.clone())
        .with_batch_exporter(exporter)
        .build())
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
/// Panics if a global `metrics` recorder or `tracing` subscriber is already
/// installed, or if called outside a Tokio runtime, which the exporters'
/// gRPC channels need.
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

    let otel_layer = OpenTelemetryTracingBridge::new(&logger_provider);

    // These crates' logs reach the bridge without OpenTelemetry context and
    // would loop through the exporter
    // (https://github.com/open-telemetry/opentelemetry-rust/issues/2877).
    const SUPPRESSED_CRATES: &[&str] = &[
        "reqwest",
        "tonic",
        "tower",
        "h2",
        "hyper_util",
        "opentelemetry_otlp",
        "opentelemetry_sdk",
    ];

    let filter_otel = SUPPRESSED_CRATES
        .iter()
        .fold(level.env_filter(), |filter, crate_name| {
            filter.add_directive(
                format!("{crate_name}=off")
                    .parse()
                    .expect("a crate name with `=off` is a valid directive"),
            )
        });
    let otel_layer = otel_layer.with_filter(filter_otel);

    // The console cannot loop, so it keeps the user's `RUST_LOG` directives
    // for the crates above, which an `=off` directive would replace; the
    // `opentelemetry` prefix keeps export failures off the console.
    let filter_console = level.env_filter().add_directive(
        "opentelemetry=off"
            .parse()
            .expect("`opentelemetry=off` is a valid directive"),
    );
    let console_layer = fmt::layer().with_filter(filter_console);

    let tracer = tracer_provider.tracer("tracing-otel-subscriber");

    registry()
        .with(otel_layer)
        .with(console_layer)
        .with(OpenTelemetryLayer::new(tracer))
        .init();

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
/// pending. Hold it in `main` until the application exits.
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
        self.tracer_provider.force_flush().unwrap_or_else(|e| {
            if self.endpoint_configured {
                tracing::warn!(error = %e, "OTEL tracer flush failed");
            }
        });
        self.meter_provider.force_flush().unwrap_or_else(|e| {
            if self.endpoint_configured {
                tracing::warn!(error = %e, "OTEL meter flush failed");
            }
        });
        self.logger_provider.force_flush().unwrap_or_else(|e| {
            if self.endpoint_configured {
                // The logger provider is what failed, so this is not logged
                // through it.
                eprintln!("Warning: OTEL logger flush failed: {e}");
            }
        });
    }
}

impl Drop for OtelGuard {
    fn drop(&mut self) {
        self.tracer_provider.shutdown().unwrap_or_else(|e| {
            if self.endpoint_configured {
                tracing::warn!(error = %e, "OTEL tracer provider did not shut down cleanly");
            }
        });
        self.meter_provider.shutdown().unwrap_or_else(|e| {
            if self.endpoint_configured {
                tracing::warn!(error = %e, "OTEL meter provider did not shut down cleanly");
            }
        });
        self.logger_provider.shutdown().unwrap_or_else(|e| {
            if self.endpoint_configured {
                // The logger provider is what failed, so this is not logged
                // through it.
                eprintln!("Warning: OTEL logger provider did not shut down cleanly: {e}");
            }
        });
    }
}
