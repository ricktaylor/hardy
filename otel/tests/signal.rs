//! `Signal`: the names OpenTelemetry gives its signals.

use hardy_otel::Signal;

#[test]
fn displays_the_lowercase_signal_name() {
    assert_eq!(Signal::Traces.to_string(), "traces");
    assert_eq!(Signal::Metrics.to_string(), "metrics");
    assert_eq!(Signal::Logs.to_string(), "logs");
}
