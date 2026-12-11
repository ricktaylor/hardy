use metrics::Unit;

// Every TCPCLv4 metric description is registered with the global `metrics`
// recorder, so OTEL instruments carry their units and descriptions from first
// use. Called once at CLA startup.
pub fn init() {
    metrics::describe_counter!(
        "tcpclv4.session.established",
        Unit::Count,
        "TCPCLv4 sessions established"
    );
    metrics::describe_counter!(
        "tcpclv4.session.terminated",
        Unit::Count,
        "TCPCLv4 sessions terminated (by reason)"
    );
    metrics::describe_counter!(
        "tcpclv4.session.bytes.sent",
        Unit::Bytes,
        "Total bytes written to TCP connections"
    );
    metrics::describe_counter!(
        "tcpclv4.session.bytes.received",
        Unit::Bytes,
        "Total bytes read from TCP connections"
    );
    metrics::describe_counter!(
        "tcpclv4.transfers.sent",
        Unit::Count,
        "Complete bundles forwarded to peers"
    );
    metrics::describe_counter!(
        "tcpclv4.transfers.received",
        Unit::Count,
        "Complete bundles received from peers"
    );
    metrics::describe_counter!(
        "tcpclv4.transfers.refused",
        Unit::Count,
        "Transfers refused by peer (by reason)"
    );
    metrics::describe_counter!(
        "tcpclv4.segments.sent",
        Unit::Count,
        "XFER_SEGMENT messages sent"
    );
    metrics::describe_counter!(
        "tcpclv4.segments.received",
        Unit::Count,
        "XFER_SEGMENT messages received"
    );
    metrics::describe_gauge!(
        "tcpclv4.pool.idle",
        Unit::Count,
        "Idle connections available for reuse"
    );
    metrics::describe_counter!(
        "tcpclv4.pool.reused",
        Unit::Count,
        "Connections reused from the idle pool"
    );
    metrics::describe_counter!(
        "tcpclv4.contact_headers.refused",
        Unit::Count,
        "Contact headers refused (by reason)"
    );
    metrics::describe_counter!(
        "tcpclv4.session.refused",
        Unit::Count,
        "SESS_INIT messages refused (by reason)"
    );
    metrics::describe_counter!(
        "tcpclv4.messages.rejected",
        Unit::Count,
        "Peer messages rejected with MSG_REJECT (by reason)"
    );
    metrics::describe_counter!(
        "tcpclv4.transfers.mru_refused",
        Unit::Count,
        "Transfers refused for exceeding the transfer MRU"
    );
}
