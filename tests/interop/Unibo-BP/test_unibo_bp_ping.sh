#!/bin/bash
# Interoperability test: Hardy <-> Unibo-BP ping/echo
#
# This script tests bidirectional ping/echo between Hardy and Unibo-BP over
# TCPCLv4:
#   1. Unibo-BP as server with echo service, Hardy pings it
#   2. Hardy as server with echo service, Unibo-BP pings it
#   6. As 1, over mutual TLS
#   7. As 2, over mutual TLS
#
# Prerequisites:
#   - Docker installed (for the Unibo-BP container)
#   - openssl (generates the TLS identities of TESTS 6 and 7)
#   - Hardy tools and bpa-server built
#
# Usage:
#   ./tests/interop/Unibo-BP/test_unibo_bp_ping.sh [--skip-build] [--refresh] [--count N]
#
# Options:
#   --skip-build   Skip building Hardy binaries
#   --refresh      Rebuild the Unibo-BP image with --no-cache
#   --count N      Pings per direction (default 5)

set -e

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WORKSPACE_DIR="$(cd "$SCRIPT_DIR/../../.." && pwd)"

# shellcheck source=../lib/wait.sh
source "$SCRIPT_DIR/../lib/wait.sh"
# shellcheck source=../lib/ping.sh
source "$SCRIPT_DIR/../lib/ping.sh"
# shellcheck source=../lib/tls.sh
source "$SCRIPT_DIR/../lib/tls.sh"

# Configuration
HARDY_NODE_NUM=1
UNIBO_NODE_NUM=2
TCPCLV4_PORT=4556
UNIBO_IMAGE="unibo-bp-interop"
UNIBO_CONTAINER_NAME="unibo-bp-interop-test"
PING_COUNT=5

# Colors for output
RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
BLUE='\033[0;34m'
NC='\033[0m' # No Color

log_info() { echo -e "${GREEN}[INFO]${NC} $*"; }
log_warn() { echo -e "${YELLOW}[WARN]${NC} $*"; }
log_error() { echo -e "${RED}[ERROR]${NC} $*"; }
log_step() { echo -e "${BLUE}[STEP]${NC} $*"; }

# Parse options
SKIP_BUILD=false
REFRESH=false
while [[ $# -gt 0 ]]; do
    case $1 in
        --skip-build)
            SKIP_BUILD=true
            shift
            ;;
        --refresh)
            REFRESH=true
            shift
            ;;
        --count|-c)
            PING_COUNT="$2"
            shift 2
            ;;
        *)
            echo "Unknown option: $1"
            exit 1
            ;;
    esac
done

UNIBO_CONTAINER=""
HARDY_PID=""
CLEANUP_IN_PROGRESS=""

# Helper to kill a process with SIGTERM, then SIGKILL if needed
kill_process() {
    local pid=$1
    local name=$2
    if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
        log_info "Stopping $name (PID $pid)..."
        kill "$pid" 2>/dev/null || true
        # Wait up to 3 seconds for graceful shutdown
        local count=0
        while kill -0 "$pid" 2>/dev/null && [ $count -lt 30 ]; do
            sleep 0.1
            count=$((count + 1))
        done
        if kill -0 "$pid" 2>/dev/null; then
            log_warn "Force killing $name (PID $pid)..."
            kill -9 "$pid" 2>/dev/null || true
        fi
        wait "$pid" 2>/dev/null || true
    fi
}

cleanup() {
    # Prevent re-entrant cleanup
    if [ -n "$CLEANUP_IN_PROGRESS" ]; then
        return
    fi
    CLEANUP_IN_PROGRESS=1

    log_info "Cleaning up..."

    if [ -n "$UNIBO_CONTAINER" ]; then
        docker stop -t 2 "$UNIBO_CONTAINER" 2>/dev/null || true
        docker rm -f "$UNIBO_CONTAINER" 2>/dev/null || true
    fi
    # Also clean up by name in case the container ID wasn't captured
    docker rm -f "$UNIBO_CONTAINER_NAME" 2>/dev/null || true

    kill_process "$HARDY_PID" "hardy-bpa-server"

    if [ -n "$TEST_DIR" ] && [ -d "$TEST_DIR" ]; then
        rm -rf "$TEST_DIR"
    fi

    log_info "Cleanup complete"
}
trap cleanup EXIT INT TERM

# wait_for_unibo_ready CONTAINER [TIMEOUT_SECS]
# Blocks until the entrypoint has configured the node and started the echo
# service, which it reports with "Unibo-BP ready". Returns 1 on timeout, 2 if
# the container exited (a configuration step failed).
wait_for_unibo_ready() {
    local container="$1" timeout_secs="${2:-60}" i
    for (( i = 0; i < timeout_secs * 2; i++ )); do
        if [ "$(docker inspect -f '{{.State.Running}}' "$container" 2>/dev/null)" != "true" ]; then
            return 2
        fi
        if docker logs "$container" 2>&1 | grep -q '^Unibo-BP ready$'; then
            return 0
        fi
        sleep 0.5
    done
    return 1
}

# start_unibo CONTAINER_ENV...
# Starts the Unibo-BP container with the given -e options and sets UNIBO_CONTAINER.
start_unibo() {
    docker rm -f "$UNIBO_CONTAINER_NAME" 2>/dev/null || true
    UNIBO_CONTAINER=$(docker run -d \
        --name "$UNIBO_CONTAINER_NAME" \
        --network host \
        -e NODE_ID="$UNIBO_NODE_NUM" \
        -e REMOTE_NODE="$HARDY_NODE_NUM" \
        "$@" \
        "$UNIBO_IMAGE")
    log_info "Started Unibo-BP container: ${UNIBO_CONTAINER:0:12}"
}

stop_unibo() {
    log_info "Stopping Unibo-BP..."
    docker stop -t 2 "$UNIBO_CONTAINER" 2>/dev/null || true
    docker rm -f "$UNIBO_CONTAINER" 2>/dev/null || true
    UNIBO_CONTAINER=""
}

TEST_DIR=$(mktemp -d)
log_info "Using test directory: $TEST_DIR"

# Build Hardy tools and server if needed
if [ "$SKIP_BUILD" = false ]; then
    log_step "Building Hardy tools and bpa-server..."
    cd "$WORKSPACE_DIR"
    cargo build --release -p hardy-tools -p hardy-bpa-server
fi

BP_BIN="$WORKSPACE_DIR/target/release/bp"
BPA_BIN="$WORKSPACE_DIR/target/release/hardy-bpa-server"

if [ ! -x "$BP_BIN" ]; then
    log_error "bp binary not found at $BP_BIN"
    exit 1
fi

log_step "Checking for $UNIBO_IMAGE Docker image..."
if [ "$REFRESH" = true ]; then
    log_info "Refreshing $UNIBO_IMAGE image (--no-cache)..."
    docker build --no-cache -t "$UNIBO_IMAGE" "$SCRIPT_DIR/docker"
elif ! docker image inspect "$UNIBO_IMAGE" &>/dev/null; then
    log_info "Building $UNIBO_IMAGE Docker image (this may take a while)..."
    docker build -t "$UNIBO_IMAGE" "$SCRIPT_DIR/docker"
elif ! docker run --rm --entrypoint grep "$UNIBO_IMAGE" -q TLS_CERT_FILE /usr/local/bin/start_unibo_bp; then
    # An image built before TESTS 6 and 7 ignores the TLS variables, so
    # both tests would fail against it.
    log_info "Rebuilding $UNIBO_IMAGE: the existing image predates mutual TLS..."
    docker build -t "$UNIBO_IMAGE" "$SCRIPT_DIR/docker"
else
    log_info "Using existing $UNIBO_IMAGE image"
fi

# =============================================================================
# TEST 1: Unibo-BP as server, Hardy pings it
# =============================================================================
echo ""
echo "============================================================"
log_info "TEST 1: Unibo-BP server with echo, Hardy pings"
echo "============================================================"

# No outduct: the echo replies return over the session bp ping opens, which
# Unibo-BP attaches to its static route for ipn:$HARDY_NODE_NUM.0.
log_step "Starting Unibo-BP with a TCPCL induct on port $TCPCLV4_PORT..."
start_unibo -e TCPCL_PORT="$TCPCLV4_PORT"

# TEST 1 runs only if Unibo-BP comes up. The `for … in 1` block lets any setup
# step `break` out recording FAIL, so a peer-side failure falls through to the
# summary instead of aborting the whole script.
TEST1_RESULT="FAIL"
# TESTS 3 and 4 are skipped: unibo-bp-echo drops payloads over 1024 B.
TEST3_RESULT="SKIP"
TEST4_RESULT="SKIP"
TEST5_RESULT="FAIL"
for _ in 1; do
    log_info "Waiting for Unibo-BP to finish its configuration..."
    if ! wait_for_unibo_ready "$UNIBO_CONTAINER" 60; then
        log_error "Unibo-BP did not become ready; skipping TEST 1"
        docker logs "$UNIBO_CONTAINER" 2>&1 | tail -50
        break
    fi
    if ! wait_for_port 127.0.0.1 "$TCPCLV4_PORT" 30 "$UNIBO_CONTAINER"; then
        log_error "Unibo-BP is not accepting connections on port $TCPCLV4_PORT; skipping TEST 1"
        docker logs "$UNIBO_CONTAINER" 2>&1 | tail -50
        break
    fi
    log_info "Unibo-BP is accepting connections on port $TCPCLV4_PORT"

    # unibo-bp-echo binds ipn:$UNIBO_NODE_NUM.7 after it has daemonised, so
    # give it time to register before the first ping.
    sleep 2

    log_step "Hardy pinging Unibo-BP echo service at ipn:$UNIBO_NODE_NUM.7..."
    echo ""

    # --source names a fixed node, ipn:$HARDY_NODE_NUM, so that it matches
    # Unibo-BP's static route; bp ping otherwise picks a random node number.
    # Exit codes: 0=success (replies received), 1=no replies (100% loss), 2=error
    PING_OUTPUT=$(timeout $((PING_COUNT * 2 + 40))s "$BP_BIN" ping "ipn:$UNIBO_NODE_NUM.7" "127.0.0.1:$TCPCLV4_PORT" \
        --source "ipn:$HARDY_NODE_NUM.12345" \
        --count "$PING_COUNT" \
        --timeout "$((PING_COUNT * 2 + 10))s" \
        2>&1) && EXIT_CODE=0 || EXIT_CODE=$?

    echo "$PING_OUTPUT"
    echo ""

    # Extract received count from "N bundles transmitted, M received" line
    STATS_LINE=$(echo "$PING_OUTPUT" | grep -E '[0-9]+ (bundles )?transmitted' | head -1)
    TRANSMITTED=$(echo "$STATS_LINE" | sed -E 's/^([0-9]+).*/\1/')
    RECEIVED=$(echo "$STATS_LINE" | sed -E 's/.*, ([0-9]+) received.*/\1/')

    if [ $EXIT_CODE -eq 0 ] && [ "$RECEIVED" = "$TRANSMITTED" ] && [ -n "$RECEIVED" ]; then
        log_info "TEST 1 PASSED: Hardy successfully pinged Unibo-BP ($RECEIVED/$TRANSMITTED)"
        TEST1_RESULT="PASS"
    elif [ $EXIT_CODE -eq 0 ]; then
        log_error "TEST 1 FAILED: Partial loss - only $RECEIVED/$TRANSMITTED responses received"
    elif [ $EXIT_CODE -eq 1 ]; then
        log_error "TEST 1 FAILED: No echo responses received (100% loss)"
    else
        log_error "TEST 1 FAILED: Error during ping (exit code $EXIT_CODE)"
    fi

    # TEST 5 (IOP-07): bp ping requests every status report on each ping.
    delivery_report_test "$BP_BIN" \
        "ipn:$UNIBO_NODE_NUM.7" \
        "127.0.0.1:$TCPCLV4_PORT" \
        --source "ipn:$HARDY_NODE_NUM.12345"
    TEST5_RESULT="$REPORT_RESULT"
done

if [ "$TEST1_RESULT" = "FAIL" ] && [ -n "$UNIBO_CONTAINER" ]; then
    log_info "Last 80 lines of the Unibo-BP log:"
    docker logs "$UNIBO_CONTAINER" 2>&1 | tail -n 80 || true
fi

stop_unibo
sleep 1

# write_hardy_config FILE [TLS_TOML]
# Writes a Hardy server config with an echo service and a TCPCLv4 listener on
# TCPCLV4_PORT; TLS_TOML, if given, is appended after the [[clas]] entry.
write_hardy_config() {
    cat > "$1" << CONFIG
log-level = "${HARDY_LOG_LEVEL:-info}"
status-reports = true
node-ids = "ipn:$HARDY_NODE_NUM.0"

[built-in-services]
# Echo service on IPN service 7
echo = [7]

[storage.metadata]
type = "memory"

[storage.bundle]
type = "memory"

[[clas]]
name = "cl0"
type = "tcpclv4"
listeners = ["[::]:$TCPCLV4_PORT"]
${2:-}
CONFIG
}

# start_hardy_server CONFIG
# Starts hardy-bpa-server with CONFIG and sets HARDY_PID; returns 1 if it is
# not accepting connections, or has exited, within 30 seconds.
start_hardy_server() {
    log_step "Starting Hardy BPA server..."
    "$BPA_BIN" -c "$1" &
    HARDY_PID=$!

    if ! wait_for_port 127.0.0.1 "$TCPCLV4_PORT" 30 || ! kill -0 "$HARDY_PID" 2>/dev/null; then
        log_error "Hardy BPA server failed to start"
        return 1
    fi
    log_info "Hardy BPA server started with PID $HARDY_PID"
}

# unibo_pings_hardy TEST_NAME
# Waits for the Unibo-BP container to finish its configuration, runs
# unibo-bp-ping against Hardy's echo service, and sets UNIBO_PING_RESULT to
# PASS or FAIL.
unibo_pings_hardy() {
    local test_name="$1" deadline stats_line transmitted received exit_code
    UNIBO_PING_RESULT="FAIL"

    log_info "Waiting for Unibo-BP to finish its configuration..."
    if ! wait_for_unibo_ready "$UNIBO_CONTAINER" 60; then
        log_error "Unibo-BP did not become ready; skipping $test_name"
        docker logs "$UNIBO_CONTAINER" 2>&1 | tail -50
        return
    fi

    # The outduct connects asynchronously; give the TCPCLv4 session time to
    # come up before the first ping.
    sleep 3

    log_step "Unibo-BP pinging Hardy echo service at ipn:$HARDY_NODE_NUM.7..."
    # -i 1: unibo-bp-ping takes whole seconds; 1 is the shortest interval
    #       that still paces the pings.
    # -w: without a deadline unibo-bp-ping stops one interval after the last
    #     send, cutting off late replies; with one it exits as soon as every
    #     reply has arrived. It exits 1 unless every ping got a reply.
    deadline=$((PING_COUNT + 10))
    PING_OUTPUT=$(timeout "$((deadline + 10))s" docker exec "$UNIBO_CONTAINER" unibo-bp-ping \
        "ipn:$HARDY_NODE_NUM.7" \
        -c "$PING_COUNT" \
        -i 1 \
        -w "$deadline" \
        2>&1) && exit_code=0 || exit_code=$?

    echo "$PING_OUTPUT"
    echo ""

    # unibo-bp-ping prints "N bundles transmitted, M received, ..."
    stats_line=$(echo "$PING_OUTPUT" | grep -E '[0-9]+ bundles transmitted' | head -1)
    transmitted=$(echo "$stats_line" | sed -E 's/^([0-9]+).*/\1/')
    received=$(echo "$stats_line" | sed -E 's/.*, ([0-9]+) received.*/\1/')

    if [ "$exit_code" -eq 0 ] && [ "$received" = "$PING_COUNT" ]; then
        log_info "$test_name PASSED: Unibo-BP received $received/$PING_COUNT responses from Hardy"
        UNIBO_PING_RESULT="PASS"
    elif [ -n "$received" ] && [ "$received" -ge 1 ]; then
        log_error "$test_name FAILED: Partial loss - only $received/$transmitted responses received"
    elif [ -n "$stats_line" ]; then
        log_error "$test_name FAILED: No echo responses received"
    else
        log_error "$test_name FAILED: unibo-bp-ping error (exit code $exit_code)"
    fi
}

# =============================================================================
# TEST 2: Hardy as server, Unibo-BP pings it
# =============================================================================
echo ""
echo "============================================================"
log_info "TEST 2: Hardy server with echo, Unibo-BP pings"
echo "============================================================"

write_hardy_config "$TEST_DIR/hardy_config.toml"

# Only a Hardy server that fails to start hard-exits, as a harness error; a
# peer-side failure records FAIL and falls through to the summary.
if ! start_hardy_server "$TEST_DIR/hardy_config.toml"; then
    exit 1
fi

# Unibo-BP listens on the next port up (Hardy has $TCPCLV4_PORT) and opens a
# TCPCLv4 outduct to Hardy.
log_step "Starting Unibo-BP with a TCPCLv4 outduct to Hardy..."
start_unibo \
    -e TCPCL_PORT="$((TCPCLV4_PORT + 1))" \
    -e REMOTE_HOST="127.0.0.1" \
    -e REMOTE_PORT="$TCPCLV4_PORT"

unibo_pings_hardy "TEST 2"
TEST2_RESULT="$UNIBO_PING_RESULT"

if [ "$TEST2_RESULT" = "FAIL" ] && [ -n "$UNIBO_CONTAINER" ]; then
    log_info "Last 80 lines of the Unibo-BP log:"
    docker logs "$UNIBO_CONTAINER" 2>&1 | tail -n 80 || true
fi

# TEST 6 runs Unibo-BP's induct on the port Hardy is listening on.
stop_unibo
kill_process "$HARDY_PID" "hardy-bpa-server"
HARDY_PID=""
sleep 1

# =============================================================================
# TLS identities for TESTS 6 and 7
# =============================================================================
# A test CA signs each node's certificate, and both sides trust only the CA
# (see lib/tls.sh). The directory is mounted into the Unibo-BP container
# read-only at /tls.
TLS_DIR="$TEST_DIR/tls"
mkdir -p "$TLS_DIR/hardy-ca"
UNIBO_TLS=(
    -v "$TLS_DIR:/tls:ro"
    -e TLS_CERT_FILE=/tls/unibo.crt
    -e TLS_KEY_FILE=/tls/unibo.key
    -e TLS_CA_FILE=/tls/ca.crt
)

log_step "Generating TLS identities..."
TLS_SETUP=true
if make_tls_ca "$TLS_DIR" ca \
    && make_tls_identity "$TLS_DIR" hardy "$HARDY_NODE_NUM" ca \
    && make_tls_identity "$TLS_DIR" unibo "$UNIBO_NODE_NUM" ca; then
    cp "$TLS_DIR/ca.crt" "$TLS_DIR/hardy-ca/"
else
    log_error "Generating TLS identities failed; TESTS 6 and 7 fail"
    TLS_SETUP=false
fi

# =============================================================================
# TEST 6: Unibo-BP as mutual TLS server, Hardy pings it
# =============================================================================
echo ""
echo "============================================================"
log_info "TEST 6: Unibo-BP mutual TLS server with echo, Hardy pings"
echo "============================================================"

TEST6_RESULT="FAIL"
for _ in 1; do
    [ "$TLS_SETUP" = true ] || break

    log_step "Starting Unibo-BP with a mutual TLS TCPCL induct on port $TCPCLV4_PORT..."
    start_unibo -e TCPCL_PORT="$TCPCLV4_PORT" "${UNIBO_TLS[@]}"

    log_info "Waiting for Unibo-BP to finish its configuration..."
    if ! wait_for_unibo_ready "$UNIBO_CONTAINER" 60; then
        log_error "Unibo-BP did not become ready; skipping TEST 6"
        docker logs "$UNIBO_CONTAINER" 2>&1 | tail -50
        break
    fi
    if ! wait_for_port 127.0.0.1 "$TCPCLV4_PORT" 30 "$UNIBO_CONTAINER"; then
        log_error "Unibo-BP is not accepting connections on port $TCPCLV4_PORT; skipping TEST 6"
        docker logs "$UNIBO_CONTAINER" 2>&1 | tail -50
        break
    fi

    # unibo-bp-echo binds ipn:$UNIBO_NODE_NUM.7 after it has daemonised, so
    # give it time to register before the first ping.
    sleep 2

    # A dial without a client certificate is refused: Unibo-BP requires one,
    # so the pings below pass only on the certificate Hardy presents.
    log_step "Hardy dialling Unibo-BP over TLS without a client certificate (expected to be refused)..."
    hardy_ping "$BP_BIN" 1 \
        "ipn:$UNIBO_NODE_NUM.7" "127.0.0.1:$TCPCLV4_PORT" \
        --source "ipn:$HARDY_NODE_NUM.12345" \
        --tls-ca "$TLS_DIR/hardy-ca"
    if ! peer_sent_tls_alert CertificateRequired; then
        log_error "TEST 6 FAILED: Unibo-BP did not refuse a dialer without a certificate with a CertificateRequired alert (bp ping exit code $PING_EXIT)"
        break
    fi

    # --tls-ca requires TLS and verifies Unibo-BP's certificate as localhost;
    # --tls-cert and --tls-key answer Unibo-BP's certificate request.
    log_step "Hardy pinging Unibo-BP echo service at ipn:$UNIBO_NODE_NUM.7 over mutual TLS..."
    hardy_ping "$BP_BIN" "$PING_COUNT" \
        "ipn:$UNIBO_NODE_NUM.7" "127.0.0.1:$TCPCLV4_PORT" \
        --source "ipn:$HARDY_NODE_NUM.12345" \
        --tls-ca "$TLS_DIR/hardy-ca" \
        --tls-cert "$TLS_DIR/hardy.crt" \
        --tls-key "$TLS_DIR/hardy.key"
    TEST6_RESULT=$(echo_result "$PING_OUTPUT" "$PING_EXIT")
    if [ "$TEST6_RESULT" = PASS ]; then
        log_info "TEST 6 PASSED: Hardy pinged Unibo-BP over mutual TLS"
    else
        log_error "TEST 6 FAILED (bp ping exit code $PING_EXIT)"
    fi
done

if [ "$TEST6_RESULT" = "FAIL" ] && [ -n "$UNIBO_CONTAINER" ]; then
    log_info "Last 80 lines of the Unibo-BP log:"
    docker logs "$UNIBO_CONTAINER" 2>&1 | tail -n 80 || true
fi

stop_unibo
sleep 1

# =============================================================================
# TEST 7: Hardy as mutual TLS server, Unibo-BP pings it
# =============================================================================
echo ""
echo "============================================================"
log_info "TEST 7: Hardy mutual TLS server with echo, Unibo-BP pings"
echo "============================================================"

TEST7_RESULT="FAIL"
for _ in 1; do
    [ "$TLS_SETUP" = true ] || break

    # Hardy requires TLS and a client certificate signed by the test CA;
    # Unibo-BP verifies Hardy's certificate against the address it dials,
    # 127.0.0.1.
    write_hardy_config "$TEST_DIR/hardy_tls_config.toml" "
[clas.tls]
required = true
ca-certs = \"$TLS_DIR/hardy-ca\"
client-auth = \"required\"

[clas.tls.identity]
cert-file = \"$TLS_DIR/hardy.crt\"
key-file = \"$TLS_DIR/hardy.key\""

    if ! start_hardy_server "$TEST_DIR/hardy_tls_config.toml"; then
        log_error "TEST 7 FAILED: Hardy BPA server with mutual TLS failed to start"
        break
    fi

    log_step "Starting Unibo-BP with a mutual TLS TCPCLv4 outduct to Hardy..."
    start_unibo \
        -e TCPCL_PORT="$((TCPCLV4_PORT + 1))" \
        -e REMOTE_HOST="127.0.0.1" \
        -e REMOTE_PORT="$TCPCLV4_PORT" \
        "${UNIBO_TLS[@]}"

    unibo_pings_hardy "TEST 7"
    TEST7_RESULT="$UNIBO_PING_RESULT"
done

if [ "$TEST7_RESULT" = "FAIL" ] && [ -n "$UNIBO_CONTAINER" ]; then
    log_info "Last 80 lines of the Unibo-BP log:"
    docker logs "$UNIBO_CONTAINER" 2>&1 | tail -n 80 || true
fi

# =============================================================================
# Summary
# =============================================================================
echo ""
echo "============================================================"
log_info "TEST SUMMARY"
echo "============================================================"
echo ""
echo "  TEST 1 (Hardy pings Unibo-BP): $TEST1_RESULT"
echo "  TEST 2 (Unibo-BP pings Hardy): $TEST2_RESULT"
echo "  TEST 3 (Hardy pings Unibo-BP, 64 KiB): $TEST3_RESULT"
echo "  TEST 4 (Hardy pings Unibo-BP, 1 MiB): $TEST4_RESULT"
echo "  TEST 5 (Unibo-BP reports delivery to Hardy): $TEST5_RESULT"
echo "  TEST 6 (Hardy pings Unibo-BP over mutual TLS): $TEST6_RESULT"
echo "  TEST 7 (Unibo-BP pings Hardy over mutual TLS): $TEST7_RESULT"
echo ""

if [ "$TEST1_RESULT" = "PASS" ] && [ "$TEST2_RESULT" = "PASS" ] \
    && [ "$TEST6_RESULT" = "PASS" ] && [ "$TEST7_RESULT" = "PASS" ] \
    && none_failed "$TEST3_RESULT" "$TEST4_RESULT" "$TEST5_RESULT"; then
    log_info "All interoperability tests passed"
    exit 0
else
    log_error "Some tests failed"
    exit 1
fi
