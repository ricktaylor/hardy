#!/bin/bash
# Interoperability test: Hardy <-> Unibo-BP ping/echo
#
# This script tests bidirectional ping/echo between Hardy and Unibo-BP over
# TCPCLv4:
#   1. Unibo-BP as server with echo service, Hardy pings it
#   2. Hardy as server with echo service, Unibo-BP pings it
#
# Prerequisites:
#   - Docker installed (for the Unibo-BP container)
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

# =============================================================================
# TEST 2: Hardy as server, Unibo-BP pings it
# =============================================================================
echo ""
echo "============================================================"
log_info "TEST 2: Hardy server with echo, Unibo-BP pings"
echo "============================================================"

cat > "$TEST_DIR/hardy_config.toml" << EOF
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
EOF

log_step "Starting Hardy BPA server..."
"$BPA_BIN" -c "$TEST_DIR/hardy_config.toml" &
HARDY_PID=$!

if ! wait_for_port 127.0.0.1 "$TCPCLV4_PORT" 30 || ! kill -0 "$HARDY_PID" 2>/dev/null; then
    log_error "Hardy BPA server failed to start"
    exit 1
fi
log_info "Hardy BPA server started with PID $HARDY_PID"

# Unibo-BP listens on the next port up (Hardy has $TCPCLV4_PORT) and opens a
# TCPCLv4 outduct to Hardy.
log_step "Starting Unibo-BP with a TCPCLv4 outduct to Hardy..."
start_unibo \
    -e TCPCL_PORT="$((TCPCLV4_PORT + 1))" \
    -e REMOTE_HOST="127.0.0.1" \
    -e REMOTE_PORT="$TCPCLV4_PORT"

# TEST 2 records FAIL by default; a peer-side failure below falls through to the
# summary (only the Hardy-server-start failure above hard-exits, as a harness error).
TEST2_RESULT="FAIL"
for _ in 1; do
    log_info "Waiting for Unibo-BP to finish its configuration..."
    if ! wait_for_unibo_ready "$UNIBO_CONTAINER" 60; then
        log_error "Unibo-BP did not become ready; skipping TEST 2"
        docker logs "$UNIBO_CONTAINER" 2>&1 | tail -50
        break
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
    PING_DEADLINE=$((PING_COUNT + 10))
    PING_OUTPUT=$(timeout "$((PING_DEADLINE + 10))s" docker exec "$UNIBO_CONTAINER" unibo-bp-ping \
        "ipn:$HARDY_NODE_NUM.7" \
        -c "$PING_COUNT" \
        -i 1 \
        -w "$PING_DEADLINE" \
        2>&1) && EXIT_CODE=0 || EXIT_CODE=$?

    echo "$PING_OUTPUT"
    echo ""

    # unibo-bp-ping prints "N bundles transmitted, M received, ..."
    STATS_LINE=$(echo "$PING_OUTPUT" | grep -E '[0-9]+ bundles transmitted' | head -1)
    TRANSMITTED=$(echo "$STATS_LINE" | sed -E 's/^([0-9]+).*/\1/')
    RECEIVED=$(echo "$STATS_LINE" | sed -E 's/.*, ([0-9]+) received.*/\1/')

    if [ $EXIT_CODE -eq 0 ] && [ "$RECEIVED" = "$PING_COUNT" ]; then
        log_info "TEST 2 PASSED: Unibo-BP received $RECEIVED/$PING_COUNT responses from Hardy"
        TEST2_RESULT="PASS"
    elif [ -n "$RECEIVED" ] && [ "$RECEIVED" -ge 1 ]; then
        log_error "TEST 2 FAILED: Partial loss - only $RECEIVED/$TRANSMITTED responses received"
    elif [ -n "$STATS_LINE" ]; then
        log_error "TEST 2 FAILED: No echo responses received"
    else
        log_error "TEST 2 FAILED: unibo-bp-ping error (exit code $EXIT_CODE)"
    fi
done

if [ "$TEST2_RESULT" = "FAIL" ] && [ -n "$UNIBO_CONTAINER" ]; then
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
echo ""

if [ "$TEST1_RESULT" = "PASS" ] && [ "$TEST2_RESULT" = "PASS" ] \
    && none_failed "$TEST3_RESULT" "$TEST4_RESULT" "$TEST5_RESULT"; then
    log_info "All interoperability tests passed"
    exit 0
else
    log_error "Some tests failed"
    exit 1
fi
