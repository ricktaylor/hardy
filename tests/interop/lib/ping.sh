# Shared bp ping helpers for the interop test suite.
#
# Sourced by run_all.sh and each peer's test_*_ping.sh, after log_step is
# defined. Every Hardy-pings-peer test reads the same two lines of bp ping's
# summary:
#   "N bundles transmitted, M received[, C corrupted], L% loss"
#   "pings reported by remote nodes: R received, F forwarded, D delivered, X deleted"

# Bundle sizes of the size sweep, in bytes, and their labels. Over TCPCLv4,
# Hardy splits a bundle at the receiver's segment MRU, so these span several
# segments for every TCPCLv4 peer except DTNME (10 MB segment MRU).
SWEEP_SIZES=(65536 1048576)
SWEEP_LABELS=("64 KiB" "1 MiB")
# Pings per sweep size. Large bundles exercise the CLA, not RTT statistics, so
# a few suffice.
SWEEP_COUNT=3

# ping_transmitted OUTPUT
ping_transmitted() {
    grep -oE '^[0-9]+ bundles transmitted' <<< "$1" | head -1 | grep -oE '^[0-9]+'
}

# ping_received OUTPUT
ping_received() {
    grep -oE 'transmitted, [0-9]+ received' <<< "$1" | head -1 | grep -oE '[0-9]+'
}

# ping_reported_delivered OUTPUT
ping_reported_delivered() {
    grep -oE '^pings reported by remote nodes: .* ([0-9]+) delivered' <<< "$1" \
        | head -1 | grep -oE '[0-9]+ delivered' | grep -oE '[0-9]+'
}

# echo_result OUTPUT EXIT_CODE
# Prints PASS if bp ping exited 0 and every ping it sent came back intact.
echo_result() {
    local output="$1" exit_code="$2" transmitted received
    transmitted=$(ping_transmitted "$output")
    received=$(ping_received "$output")
    if [ "$exit_code" -eq 0 ] && [ -n "$received" ] && [ "$received" = "$transmitted" ] \
        && ! grep -q ' corrupted' <<< "$output"; then
        echo PASS
    else
        echo FAIL
    fi
}

# delivery_report_result OUTPUT
# Prints PASS if a remote node reported the delivery of every ping sent
# (RFC 9171 §6.1.1). bp ping requests every status report on each ping.
delivery_report_result() {
    local output="$1" transmitted delivered
    transmitted=$(ping_transmitted "$output")
    delivered=$(ping_reported_delivered "$output")
    if [ -n "$transmitted" ] && [ "$transmitted" -gt 0 ] && [ "$delivered" = "$transmitted" ]; then
        echo PASS
    else
        echo FAIL
    fi
}

# hardy_ping BP_BIN COUNT BP_PING_ARGS...
# Sends COUNT pings with BP_PING_ARGS (destination, peer address or CLA
# options, source), prints bp ping's output, and sets PING_OUTPUT and
# PING_EXIT.
hardy_ping() {
    local bp_bin="$1" count="$2"
    shift 2
    PING_EXIT=0
    PING_OUTPUT=$(timeout $((count * 2 + 40))s "$bp_bin" ping "$@" \
        --count "$count" \
        --timeout "$((count * 2 + 10))s" \
        2>&1) || PING_EXIT=$?
    echo "$PING_OUTPUT"
    echo ""
}

# size_sweep BP_BIN BP_PING_ARGS...
# Pings once per entry of SWEEP_SIZES and sets SWEEP_RESULTS to one PASS or
# FAIL per size, in the same order.
size_sweep() {
    local bp_bin="$1" i
    shift
    SWEEP_RESULTS=()
    for i in "${!SWEEP_SIZES[@]}"; do
        log_step "Pinging with ${SWEEP_LABELS[$i]} bundles..."
        hardy_ping "$bp_bin" "$SWEEP_COUNT" --size "${SWEEP_SIZES[$i]}" "$@"
        SWEEP_RESULTS+=("$(echo_result "$PING_OUTPUT" "$PING_EXIT")")
    done
}

# Pings of the delivery report test, and how long bp ping waits for the last
# reply and delivery report. The wait returns as soon as every ping is
# answered; it only bounds a peer that never reports.
REPORT_COUNT=3
REPORT_WAIT=10s

# delivery_report_test BP_BIN BP_PING_ARGS...
# Pings until each ping's reply and delivery report have arrived, and sets
# REPORT_RESULT to PASS or FAIL (IOP-07).
delivery_report_test() {
    local bp_bin="$1"
    shift
    log_step "Pinging and waiting for delivery reports..."
    hardy_ping "$bp_bin" "$REPORT_COUNT" --wait-for-delivery-reports --wait "$REPORT_WAIT" "$@"
    REPORT_RESULT=$(delivery_report_result "$PING_OUTPUT")
}

# none_failed RESULT...
# Returns 0 if no RESULT is FAIL; SKIP counts as not failed.
none_failed() {
    local result
    for result in "$@"; do
        [ "$result" = FAIL ] && return 1
    done
    return 0
}
