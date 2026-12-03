// Every TCPCLv4 metric description is registered with the global `metrics`
// recorder, so OTEL instruments carry their units and descriptions from first
// use. Called once at CLA startup.
pub fn init() {
    metrics::describe_counter!(
        "tcpclv4.session.established",
        metrics::Unit::Count,
        "TCPCLv4 sessions established"
    );
    metrics::describe_counter!(
        "tcpclv4.session.terminated",
        metrics::Unit::Count,
        "TCPCLv4 sessions terminated (by reason)"
    );
    metrics::describe_counter!(
        "tcpclv4.session.bytes.sent",
        metrics::Unit::Bytes,
        "Total bytes written to TCP connections"
    );
    metrics::describe_counter!(
        "tcpclv4.session.bytes.received",
        metrics::Unit::Bytes,
        "Total bytes read from TCP connections"
    );
    metrics::describe_counter!(
        "tcpclv4.transfers.sent",
        metrics::Unit::Count,
        "Complete bundles forwarded to peers"
    );
    metrics::describe_counter!(
        "tcpclv4.transfers.received",
        metrics::Unit::Count,
        "Complete bundles received from peers"
    );
    metrics::describe_counter!(
        "tcpclv4.transfers.refused",
        metrics::Unit::Count,
        "Transfers refused by peer (by reason)"
    );
    metrics::describe_counter!(
        "tcpclv4.segments.sent",
        metrics::Unit::Count,
        "XFER_SEGMENT messages sent"
    );
    metrics::describe_counter!(
        "tcpclv4.segments.received",
        metrics::Unit::Count,
        "XFER_SEGMENT messages received"
    );
    metrics::describe_gauge!(
        "tcpclv4.pool.idle",
        metrics::Unit::Count,
        "Idle connections available for reuse"
    );
    metrics::describe_counter!(
        "tcpclv4.pool.reused",
        metrics::Unit::Count,
        "Connections reused from the idle pool"
    );
}
