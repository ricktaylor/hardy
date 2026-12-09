#!/bin/bash
# Interoperability test: Hardy <-> dtn7-rs ping/echo
#
# This script tests bidirectional ping/echo between Hardy and dtn7-rs:
#   1. dtn7-rs as server with echo service, Hardy pings it
#   2. Hardy as server with echo service, dtn7-rs pings it
#
# Prerequisites:
#   - Docker installed (for dtn7-rs container)
#   - Hardy tools and bpa-server built
#
# Usage:
#   ./tests/interop/dtn7-rs/test_dtn7rs_ping.sh [--skip-build]
#
# Options:
#   --skip-build   Skip building Hardy binaries

set -e

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WORKSPACE_DIR="$(cd "$SCRIPT_DIR/../../.." && pwd)"

# shellcheck source=../lib/wait.sh
source "$SCRIPT_DIR/../lib/wait.sh"
# shellcheck source=../lib/ping.sh
source "$SCRIPT_DIR/../lib/ping.sh"

# Configuration
HARDY_NODE_NUM=1
DTN7_NODE_NUM=23
TCPCLV4_PORT=4556
DTN7_WS_PORT=3000
DTN7_IMAGE="dtn7-interop"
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

# Cleanup function
DTN7_CONTAINER=""
DTND_PID=""
DTNECHO_PID=""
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
        # Force kill if still running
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

    # Stop and remove Docker container
    if [ -n "$DTN7_CONTAINER" ]; then
        docker stop -t 2 "$DTN7_CONTAINER" 2>/dev/null || true
        docker rm -f "$DTN7_CONTAINER" 2>/dev/null || true
    fi
    # Also clean up by name in case container ID wasn't captured
    docker rm -f dtn7-interop-test 2>/dev/null || true

    # Stop native processes with graceful then forced kill
    kill_process "$DTNECHO_PID" "dtnecho2"
    kill_process "$DTND_PID" "dtnd"
    kill_process "$HARDY_PID" "hardy-bpa-server"

    if [ -n "$TEST_DIR" ] && [ -d "$TEST_DIR" ]; then
        rm -rf "$TEST_DIR"
    fi

    log_info "Cleanup complete"
}
# Trap EXIT, INT (Ctrl+C), and TERM signals for reliable cleanup
trap cleanup EXIT INT TERM

# Create temporary directory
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

# Build or check for dtn7-rs
log_step "Checking for dtn7-interop Docker image..."
if [ "$REFRESH" = true ]; then
    log_info "Refreshing dtn7-interop image (--no-cache)..."
    docker build --no-cache -t "$DTN7_IMAGE" "$SCRIPT_DIR/docker"
elif ! docker image inspect "$DTN7_IMAGE" &>/dev/null; then
    log_info "Building dtn7-interop Docker image..."
    # Use docker directory as context - Dockerfile clones from GitHub, doesn't need workspace files
    docker build -t "$DTN7_IMAGE" "$SCRIPT_DIR/docker"
else
    log_info "Using existing dtn7-interop image"
fi

# =============================================================================
# TEST 1: dtn7-rs as server, Hardy pings it
# =============================================================================
echo ""
echo "============================================================"
log_info "TEST 1: dtn7-rs server with echo, Hardy pings"
echo "============================================================"

log_step "Starting dtn7-rs daemon with TCPCLv4..."

# Clean up any existing container with the same name
docker rm -f dtn7-interop-test 2>/dev/null || true

# Run dtn7-rs in Docker
# NODE_ID env var sets the node number for IPN naming (start_dtnd wrapper handles -n)
# dtnd flags: -d (debug), -i0 (interval), -p 1h (peer timeout), -r epidemic (routing), -C tcp:port=PORT
# -p 1h: Hardy connects as a no-IPND dynamic peer, and dtn7-rs reaps such peers at
# peer_timeout (default 20s) even while bundles are flowing (last_contact is only
# refreshed by IPND beacons, not traffic), which kills the return path at ~seq 22.
# A timeout longer than any test run holds the peer. (-p 0 would reap instantly.)
# -g: dtnd generates no status reports by default. -j 1s: dtnd queues each
# report and sends it on the next janitor run, every 10s by default.
DTN7_CONTAINER=$(docker run -d \
    --name dtn7-interop-test \
    --network host \
    -e NODE_ID="$DTN7_NODE_NUM" \
    "$DTN7_IMAGE" \
    -d -i0 -p 1h -r epidemic -g -j 1s -W /dev/shm/dtn7 -C "tcp:port=$TCPCLV4_PORT")

log_info "Started dtn7-rs container: ${DTN7_CONTAINER:0:12}"

# TEST 1 runs only if dtn7-rs comes up. The `for … in 1` block lets any setup
# step `break` out recording FAIL, so a peer-side failure falls through to the
# summary instead of aborting the whole script.
TEST1_RESULT="FAIL"
TEST3_RESULT="FAIL"
TEST4_RESULT="FAIL"
TEST5_RESULT="FAIL"
for _ in 1; do
    # Wait until dtnd is accepting TCPCLv4 connections (see lib/wait.sh).
    log_info "Waiting for dtnd to accept connections on port $TCPCLV4_PORT..."
    if ! wait_for_port 127.0.0.1 "$TCPCLV4_PORT" 30 "$DTN7_CONTAINER"; then
        log_error "dtn7-rs did not become ready on port $TCPCLV4_PORT; skipping TEST 1"
        docker logs "$DTN7_CONTAINER" 2>&1 | tail -50
        break
    fi
    log_info "dtnd is accepting connections on port $TCPCLV4_PORT"

    # Give dtnd time to finish internal setup after the port opens
    sleep 2

    # Start dtnecho2 and wait until it has registered its echo endpoint. Under load
    # it can lose the startup race with dtnd and exit before registering, leaving
    # TEST 1 with zero replies; poll dtnd's endpoint list (its HTTP API) until
    # ipn:NODE.7 appears rather than sleeping a fixed interval.
    log_step "Starting dtnecho2 service in container..."
    docker exec -d "$DTN7_CONTAINER" dtnecho2 -v

    echo_ready=false
    for _ in $(seq 1 30); do
        if docker exec "$DTN7_CONTAINER" curl -sf http://localhost:3000/status/eids 2>/dev/null \
            | grep -q "ipn:$DTN7_NODE_NUM\.7"; then
            echo_ready=true
            break
        fi
        sleep 0.5
    done
    if [ "$echo_ready" = true ]; then
        log_info "dtnecho2 registered ipn:$DTN7_NODE_NUM.7"
    else
        log_warn "dtnecho2 endpoint not confirmed within 15s; TEST 1 may fail"
    fi

    # Verify dtn7-rs is running
    if ! docker ps | grep -q dtn7-interop-test; then
        log_error "dtn7-rs container is not running; skipping TEST 1"
        docker logs "$DTN7_CONTAINER" 2>&1 || true
        break
    fi

    # Hardy pings dtn7-rs echo service (ipn:23.7)
    log_step "Hardy pinging dtn7-rs echo service at ipn:$DTN7_NODE_NUM.7..."
    echo ""

    # Exit codes: 0=success (replies received), 1=no replies (100% loss), 2=error
    # Capture output to check actual received count
    # --lax-rfc9171: dtn7-rs's dtnecho2 reflects bundles without a primary-block CRC,
    # which the default RFC9171 ingress filter would drop (the Hardy server config
    # relaxes the same check for TEST 2 via [rfc9171-validity]).
    PING_OUTPUT=$(timeout $((PING_COUNT * 2 + 40))s "$BP_BIN" ping "ipn:$DTN7_NODE_NUM.7" "127.0.0.1:$TCPCLV4_PORT" \
        --count "$PING_COUNT" \
        --timeout "$((PING_COUNT * 2 + 10))s" \
        --lax-rfc9171 \
        2>&1) && EXIT_CODE=0 || EXIT_CODE=$?

    echo "$PING_OUTPUT"
    echo ""

    # Extract received count from "N bundles transmitted, M received" line
    STATS_LINE=$(echo "$PING_OUTPUT" | grep -E '[0-9]+ (bundles )?transmitted' | head -1)
    TRANSMITTED=$(echo "$STATS_LINE" | sed -E 's/^([0-9]+).*/\1/')
    RECEIVED=$(echo "$STATS_LINE" | sed -E 's/.*, ([0-9]+) received.*/\1/')

    if [ $EXIT_CODE -eq 0 ] && [ "$RECEIVED" = "$TRANSMITTED" ] && [ -n "$RECEIVED" ]; then
        log_info "TEST 1 PASSED: Hardy successfully pinged dtn7-rs ($RECEIVED/$TRANSMITTED)"
        TEST1_RESULT="PASS"
    elif [ $EXIT_CODE -eq 0 ]; then
        log_error "TEST 1 FAILED: Partial loss - only $RECEIVED/$TRANSMITTED responses received"
    elif [ $EXIT_CODE -eq 1 ]; then
        log_error "TEST 1 FAILED: No echo responses received (100% loss)"
    else
        log_error "TEST 1 FAILED: Error during ping (exit code $EXIT_CODE)"
    fi

    # TESTS 3 and 4: the same echo with 64 KiB and 1 MiB bundles.
    size_sweep "$BP_BIN" "ipn:$DTN7_NODE_NUM.7" "127.0.0.1:$TCPCLV4_PORT" --lax-rfc9171
    TEST3_RESULT="${SWEEP_RESULTS[0]}"
    TEST4_RESULT="${SWEEP_RESULTS[1]}"

    # TEST 5 (IOP-07): bp ping requests every status report on each ping.
    delivery_report_test "$BP_BIN" "ipn:$DTN7_NODE_NUM.7" "127.0.0.1:$TCPCLV4_PORT" --lax-rfc9171
    TEST5_RESULT="$REPORT_RESULT"
done

if [ "$TEST1_RESULT" = "FAIL" ] && [ -n "$DTN7_CONTAINER" ]; then
    log_info "Last 80 lines of the dtnd log:"
    docker logs "$DTN7_CONTAINER" 2>&1 | tail -n 80 || true
fi

# Stop dtn7-rs for test 2
log_info "Stopping dtn7-rs..."
docker stop "$DTN7_CONTAINER" 2>/dev/null || true
docker rm -f "$DTN7_CONTAINER" 2>/dev/null || true
DTN7_CONTAINER=""

sleep 1

# =============================================================================
# TEST 2: Hardy as server, dtn7-rs pings it
# =============================================================================
echo ""
echo "============================================================"
log_info "TEST 2: Hardy server with echo, dtn7-rs pings"
echo "============================================================"

# Create Hardy config for server mode
cat > "$TEST_DIR/hardy_config.toml" << EOF
log-level = "info"
status-reports = true
node-ids = "ipn:$HARDY_NODE_NUM.0"

[built-in-services]
# Echo service on IPN service 7 only (no DTN since we only have IPN node ID)
echo = [7]

[storage.metadata]
type = "memory"

[storage.bundle]
type = "memory"

[rfc9171-validity]
primary-block-integrity = false

[[clas]]
name = "cl0"
type = "tcpclv4"
listeners = ["[::]:$TCPCLV4_PORT"]
EOF

log_step "Starting Hardy BPA server..."
"$BPA_BIN" -c "$TEST_DIR/hardy_config.toml" &
HARDY_PID=$!

sleep 3

if ! kill -0 "$HARDY_PID" 2>/dev/null; then
    log_error "Hardy BPA server failed to start"
    exit 1
fi
log_info "Hardy BPA server started with PID $HARDY_PID"

# Start dtn7-rs to ping Hardy
log_step "Starting dtn7-rs to ping Hardy..."

# Clean up any existing container with the same name
docker rm -f dtn7-interop-test 2>/dev/null || true

# Start dtn7-rs container — induct on unused port (Hardy has $TCPCLV4_PORT)
# -p 1h: hold the peer past peer_timeout (see TEST 1 note) so the dynamic peer
# isn't reaped mid-run while bundles are still flowing.
DTN7_CONTAINER=$(docker run -d \
    --name dtn7-interop-test \
    --network host \
    -e NODE_ID="$DTN7_NODE_NUM" \
    "$DTN7_IMAGE" \
    -d -i0 -p 1h -r epidemic -W /dev/shm/dtn7 -C "tcp:port=$((TCPCLV4_PORT+1))")

log_info "Started dtn7-rs container: ${DTN7_CONTAINER:0:12}"

# TEST 2 records FAIL by default; a peer-side failure below falls through to the
# summary (only the Hardy-server-start failure above hard-exits, as a harness error).
TEST2_RESULT="FAIL"

# Wait until dtnd is accepting connections on the reverse-link port.
log_info "Waiting for dtnd to accept connections on port $((TCPCLV4_PORT+1))..."
if wait_for_port 127.0.0.1 "$((TCPCLV4_PORT+1))" 30 "$DTN7_CONTAINER"; then
    log_info "dtn7-rs is accepting connections on port $((TCPCLV4_PORT+1))"
else
    log_warn "dtn7-rs not confirmed on port $((TCPCLV4_PORT+1)); continuing"
fi

# Give dtnd time to finish internal setup after port opens
sleep 2

if ! docker ps -q -f "id=$DTN7_CONTAINER" | grep -q .; then
    log_error "dtn7-rs container exited unexpectedly. Logs:"
    docker logs "$DTN7_CONTAINER" 2>&1 | tail -20
    docker rm "$DTN7_CONTAINER" 2>/dev/null || true
    TEST2_RESULT="FAIL"
fi

# Use dtnsend to send a bundle to Hardy's echo service
log_step "dtn7-rs sending bundle to Hardy echo service at ipn:$HARDY_NODE_NUM.7..."

# First, add Hardy as a peer via dtn7-rs REST API
# Format: /peers/add?p=<PEER_URL>&p_t=<STATIC|DYNAMIC>
# PEER_URL format for IPN: tcp://host:port/<node_number>
log_info "Adding Hardy as peer at 127.0.0.1:$TCPCLV4_PORT..."
docker exec "$DTN7_CONTAINER" \
    curl -s "http://127.0.0.1:$DTN7_WS_PORT/peers/add?p=tcp://127.0.0.1:$TCPCLV4_PORT/$HARDY_NODE_NUM&p_t=STATIC" \
    2>&1 || log_warn "Could not add peer"

sleep 1

# Register endpoint to receive echo responses
log_step "Registering endpoint ipn:$DTN7_NODE_NUM.0 to receive echoes..."
docker exec "$DTN7_CONTAINER" dtnrecv -r "ipn:$DTN7_NODE_NUM.0" >/dev/null 2>&1 || true

# Send pings to Hardy's echo service
log_step "Sending $PING_COUNT pings to Hardy echo service at ipn:$HARDY_NODE_NUM.7..."
for i in $(seq 1 $PING_COUNT); do
    echo "ping $i from dtn7-rs" | docker exec -i "$DTN7_CONTAINER" \
        dtnsend -r "ipn:$HARDY_NODE_NUM.7" >/dev/null 2>&1 || true
    sleep 0.5
done

# Wait for round-trips
sleep 3

# Fetch all received bundles
RECV_COUNT=0
for i in $(seq 1 $PING_COUNT); do
    RECV_OUTPUT="$TEST_DIR/dtnrecv_$i.txt"
    docker exec "$DTN7_CONTAINER" dtnrecv -e "ipn:$DTN7_NODE_NUM.0" > "$RECV_OUTPUT" 2>&1 || true
    if [ -s "$RECV_OUTPUT" ] && ! grep -q "Nothing to fetch" "$RECV_OUTPUT" 2>/dev/null; then
        RECV_COUNT=$((RECV_COUNT + 1))
    fi
done

# Report results
echo ""
echo "--- ipn:$HARDY_NODE_NUM.7 ping statistics ---"
echo "$PING_COUNT bundles transmitted, $RECV_COUNT received"

if [ "$RECV_COUNT" -eq "$PING_COUNT" ]; then
    log_info "TEST 2 PASSED: dtn7-rs received $RECV_COUNT/$PING_COUNT responses from Hardy"
    TEST2_RESULT="PASS"
elif [ "$RECV_COUNT" -gt 0 ]; then
    log_error "TEST 2 FAILED: Partial loss - only $RECV_COUNT/$PING_COUNT responses received"
    TEST2_RESULT="FAIL"
else
    log_error "TEST 2 FAILED: No echo responses received"
    TEST2_RESULT="FAIL"
fi

# =============================================================================
# Summary
# =============================================================================
echo ""
echo "============================================================"
log_info "TEST SUMMARY"
echo "============================================================"
echo ""
echo "  TEST 1 (Hardy pings dtn7-rs): $TEST1_RESULT"
echo "  TEST 2 (dtn7-rs pings Hardy): $TEST2_RESULT"
echo "  TEST 3 (Hardy pings dtn7-rs, 64 KiB): $TEST3_RESULT"
echo "  TEST 4 (Hardy pings dtn7-rs, 1 MiB): $TEST4_RESULT"
echo "  TEST 5 (dtn7-rs reports delivery to Hardy): $TEST5_RESULT"
echo ""

if [ "$TEST1_RESULT" = "PASS" ] && [ "$TEST2_RESULT" = "PASS" ] \
    && none_failed "$TEST3_RESULT" "$TEST4_RESULT" "$TEST5_RESULT"; then
    log_info "All interoperability tests passed"
    exit 0
else
    log_error "Some tests failed"
    exit 1
fi
