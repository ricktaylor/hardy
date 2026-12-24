#!/bin/bash
# Interoperability test: Hardy <-> DTNME ping/echo
#
# This script tests bidirectional ping/echo between Hardy and DTNME:
#   1. DTNME as server with echo service, Hardy pings it
#   2. Hardy as server with echo service, DTNME pings it
#   3, 4. As 1, with 64 KiB and 1 MiB bundles
#   5. As 1, waiting for DTNME's delivery reports
#   6. As 1, over mutual TLS
#   7. As 2, over mutual TLS
#
# Prerequisites:
#   - Docker installed (for DTNME container)
#   - openssl (generates the TLS identities of TESTS 6 and 7)
#   - Hardy tools and bpa-server built
#   - DTNME Docker image built (dtnme-interop)
#
# Usage:
#   ./tests/interop/DTNME/test_dtnme_ping.sh [--skip-build]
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
# shellcheck source=../lib/tls.sh
source "$SCRIPT_DIR/../lib/tls.sh"

# Configuration
HARDY_NODE_NUM=1
DTNME_NODE_NUM=2
TCPCLV4_PORT=4556
DTNME_IMAGE="dtnme-interop"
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
DTNME_CONTAINER=""
DTNME_PID=""
DTNME_ECHO_PID=""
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
    if [ -n "$DTNME_CONTAINER" ]; then
        docker stop -t 2 "$DTNME_CONTAINER" 2>/dev/null || true
        docker rm -f "$DTNME_CONTAINER" 2>/dev/null || true
    fi
    # Also clean up by name in case container ID wasn't captured
    docker rm -f dtnme-interop-test 2>/dev/null || true

    # Stop native processes with graceful then forced kill
    kill_process "$DTNME_ECHO_PID" "dtnme-echo"
    kill_process "$DTNME_PID" "dtnme"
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

# Build or check for DTNME
log_step "Checking for dtnme-interop Docker image..."
if [ "$REFRESH" = true ]; then
    log_info "Refreshing dtnme-interop image (--no-cache)..."
    docker build --no-cache -t "$DTNME_IMAGE" "$SCRIPT_DIR/docker"
elif ! docker image inspect "$DTNME_IMAGE" &>/dev/null; then
    log_info "Building dtnme-interop Docker image (this may take a while)..."
    docker build -t "$DTNME_IMAGE" "$SCRIPT_DIR/docker"
elif ! docker run --rm --entrypoint grep "$DTNME_IMAGE" -q TLS_CERT_FILE /dtn/bin/start_dtnme; then
    # An image built before TESTS 6 and 7 ignores the TLS variables, so
    # both tests would fail against it.
    log_info "Rebuilding dtnme-interop: the existing image predates mutual TLS..."
    docker build -t "$DTNME_IMAGE" "$SCRIPT_DIR/docker"
else
    log_info "Using existing dtnme-interop image"
fi

# =============================================================================
# TEST 1: DTNME as server, Hardy pings it
# =============================================================================
echo ""
echo "============================================================"
log_info "TEST 1: DTNME server with echo, Hardy pings"
echo "============================================================"

log_step "Starting DTNME daemon with TCP CL and static routing..."

# Clean up any existing container with the same name
docker rm -f dtnme-interop-test 2>/dev/null || true

# Run DTNME in Docker with flood routing enabled (default)
# REMOTE_HOST must be set so DTNME creates a link back to Hardy
# Even though Hardy initiates the connection, DTNME needs an outbound
# link definition to route response bundles back
DTNME_CONTAINER=$(docker run -d \
    --name dtnme-interop-test \
    --network host \
    -e NODE_ID="$DTNME_NODE_NUM" \
    -e TCPCL_PORT="$TCPCLV4_PORT" \
    -e REMOTE_HOST="127.0.0.1" \
    -e REMOTE_PORT="$((TCPCLV4_PORT+1))" \
    -e REMOTE_NODE="$HARDY_NODE_NUM" \
    "$DTNME_IMAGE")

log_info "Started DTNME container: ${DTNME_CONTAINER:0:12}"

# TEST 1 runs only if DTNME comes up. The `for … in 1` block lets any setup
# step `break` out recording FAIL, so a peer-side failure falls through to the
# summary instead of aborting the whole script.
TEST1_RESULT="FAIL"
TEST3_RESULT="FAIL"
TEST4_RESULT="FAIL"
TEST5_RESULT="FAIL"
for _ in 1; do
    # Wait until DTNME is accepting TCPCLv4 connections (see lib/wait.sh).
    log_info "Waiting for DTNME to accept connections on port $TCPCLV4_PORT..."
    if ! wait_for_port 127.0.0.1 "$TCPCLV4_PORT" 30 "$DTNME_CONTAINER"; then
        log_error "DTNME did not become ready on port $TCPCLV4_PORT; skipping TEST 1"
        docker logs "$DTNME_CONTAINER" 2>&1 | tail -50
        break
    fi
    log_info "DTNME is accepting connections on port $TCPCLV4_PORT"

    # Give DTNME time to finish internal setup after the port opens
    sleep 2

    # Start echo service in the container
    log_step "Starting echo_me service in container..."
    # -p: echo_me truncates echoes to 1024 B unless given a larger maximum
    # payload size, and TEST 4 sends 1 MiB bundles.
    docker exec -d "$DTNME_CONTAINER" /dtn/bin/echo_me -B 5010 -s "ipn:$DTNME_NODE_NUM.7" -p 2000000

    # Give echo service time to start
    sleep 2

    # Verify DTNME is running
    if ! docker ps | grep -q dtnme-interop-test; then
        log_error "DTNME container is not running; skipping TEST 1"
        docker logs "$DTNME_CONTAINER" 2>&1 || true
        break
    fi

    # Hardy pings DTNME echo service (ipn:2.7)
    log_step "Hardy pinging DTNME echo service at ipn:$DTNME_NODE_NUM.7..."
    echo ""

    # Exit codes: 0=success (replies received), 1=no replies (100% loss), 2=error
    # Use --source to specify an EID that matches DTNME's route (ipn:$HARDY_NODE_NUM.*)
    # Note: --no-payload-crc is needed because DTNME has a bug where it doesn't validate
    #       payload block CRC but rejects bundles when CRC validation fails.
    # Capture output to check actual received count
    PING_OUTPUT=$(timeout $((PING_COUNT * 2 + 40))s "$BP_BIN" ping "ipn:$DTNME_NODE_NUM.7" "127.0.0.1:$TCPCLV4_PORT" \
        --source "ipn:$HARDY_NODE_NUM.12345" \
        --count "$PING_COUNT" \
        --timeout "$((PING_COUNT * 2 + 10))s" \
        --no-payload-crc \
        2>&1) && EXIT_CODE=0 || EXIT_CODE=$?

    echo "$PING_OUTPUT"
    echo ""

    # Extract received count from "N bundles transmitted, M received" line
    STATS_LINE=$(echo "$PING_OUTPUT" | grep -E '[0-9]+ (bundles )?transmitted' | head -1)
    TRANSMITTED=$(echo "$STATS_LINE" | sed -E 's/^([0-9]+).*/\1/')
    RECEIVED=$(echo "$STATS_LINE" | sed -E 's/.*, ([0-9]+) received.*/\1/')

    if [ $EXIT_CODE -eq 0 ] && [ "$RECEIVED" = "$TRANSMITTED" ] && [ -n "$RECEIVED" ]; then
        log_info "TEST 1 PASSED: Hardy successfully pinged DTNME ($RECEIVED/$TRANSMITTED)"
        TEST1_RESULT="PASS"
    elif [ $EXIT_CODE -eq 0 ]; then
        log_error "TEST 1 FAILED: Partial loss - only $RECEIVED/$TRANSMITTED responses received"
    elif [ $EXIT_CODE -eq 1 ]; then
        log_error "TEST 1 FAILED: No echo responses received (100% loss)"
    else
        log_error "TEST 1 FAILED: Error during ping (exit code $EXIT_CODE)"
    fi

    # TESTS 3 and 4: the same echo with 64 KiB and 1 MiB bundles.
    size_sweep "$BP_BIN" \
        "ipn:$DTNME_NODE_NUM.7" \
        "127.0.0.1:$TCPCLV4_PORT" \
        --source "ipn:$HARDY_NODE_NUM.12345" \
        --no-payload-crc
    TEST3_RESULT="${SWEEP_RESULTS[0]}"
    TEST4_RESULT="${SWEEP_RESULTS[1]}"

    # TEST 5 (IOP-07): bp ping requests every status report on each ping.
    delivery_report_test "$BP_BIN" \
        "ipn:$DTNME_NODE_NUM.7" \
        "127.0.0.1:$TCPCLV4_PORT" \
        --source "ipn:$HARDY_NODE_NUM.12345" \
        --no-payload-crc
    TEST5_RESULT="$REPORT_RESULT"
done

# Stop DTNME for test 2
log_info "Stopping DTNME..."
docker stop "$DTNME_CONTAINER" 2>/dev/null || true
docker rm -f "$DTNME_CONTAINER" 2>/dev/null || true
DTNME_CONTAINER=""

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

[rfc9171-validity]
primary-block-integrity = false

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

# start_dtnme DOCKER_RUN_ARGS...
# Starts the DTNME container as node DTNME_NODE_NUM with a route to Hardy and
# sets DTNME_CONTAINER.
start_dtnme() {
    docker rm -f dtnme-interop-test 2>/dev/null || true
    DTNME_CONTAINER=$(docker run -d \
        --name dtnme-interop-test \
        --network host \
        -e NODE_ID="$DTNME_NODE_NUM" \
        -e REMOTE_HOST="127.0.0.1" \
        -e REMOTE_NODE="$HARDY_NODE_NUM" \
        "$@" \
        "$DTNME_IMAGE")
    log_info "Started DTNME container: ${DTNME_CONTAINER:0:12}"
}

# stop_dtnme
stop_dtnme() {
    if [ -n "$DTNME_CONTAINER" ]; then
        log_info "Stopping DTNME..."
        docker stop "$DTNME_CONTAINER" 2>/dev/null || true
        docker rm -f "$DTNME_CONTAINER" 2>/dev/null || true
        DTNME_CONTAINER=""
    fi
}

# dtnme_pings_hardy TEST_NAME DTNME_PORT
# Waits for the DTNME container to listen on DTNME_PORT, opens its link to
# Hardy, runs ping_me against Hardy's echo service, and sets
# DTNME_PING_RESULT to PASS or FAIL.
dtnme_pings_hardy() {
    local test_name="$1" dtnme_port="$2" ping_output response_count
    DTNME_PING_RESULT="FAIL"

    log_info "Waiting for DTNME to accept connections on port $dtnme_port..."
    if wait_for_port 127.0.0.1 "$dtnme_port" 30 "$DTNME_CONTAINER"; then
        log_info "DTNME is accepting connections on port $dtnme_port"
    else
        log_warn "DTNME not confirmed on port $dtnme_port; continuing"
    fi

    # Give DTNME time to finish internal setup after the port opens
    sleep 2

    if ! docker ps -q -f "id=$DTNME_CONTAINER" | grep -q .; then
        log_error "DTNME container exited unexpectedly. Logs:"
        docker logs "$DTNME_CONTAINER" 2>&1 | tail -20
        return
    fi

    # Establish DTNME link to Hardy before pinging
    log_info "Establishing DTNME -> Hardy TCP connection..."
    docker exec "$DTNME_CONTAINER" /dtn/bin/send_me -s "ipn:$DTNME_NODE_NUM.1" -d "127.0.0.1:$TCPCLV4_PORT" -p "link warmup" 2>/dev/null || true

    # Wait for connection to stabilize (prevents losing first pings)
    log_info "Waiting for connection to stabilize..."
    sleep 3

    log_step "DTNME ping_me to Hardy echo service at ipn:$HARDY_NODE_NUM.7..."
    # -e 2: 2 second expiration (loopback is fast, connection already established)
    # -c N: send N pings (configurable via --count)
    # timeout: allow ~2s per ping plus 10s margin, safety net in case ping_me hangs
    ping_output=$(timeout "$((PING_COUNT * 2 + 10))s" docker exec "$DTNME_CONTAINER" /dtn/bin/ping_me \
        -B 5010 \
        -s "ipn:$DTNME_NODE_NUM.1" \
        -e 2 \
        -c "$PING_COUNT" \
        "ipn:$HARDY_NODE_NUM.7" \
        2>&1) || true

    echo "$ping_output"
    echo ""

    # Count responses - look for "time=" which indicates a successful reply
    response_count=$(echo "$ping_output" | grep -c "time=" || true)

    if [ "$response_count" = "$PING_COUNT" ]; then
        log_info "$test_name PASSED: DTNME received $response_count/$PING_COUNT responses from Hardy"
        DTNME_PING_RESULT="PASS"
    elif [ "$response_count" -ge 1 ]; then
        log_error "$test_name FAILED: Partial loss - only $response_count/$PING_COUNT responses received"
    else
        log_error "$test_name FAILED: No echo responses received"
    fi
    if [ "$DTNME_PING_RESULT" = "FAIL" ]; then
        log_info "Last 60 lines of the DTNME daemon log:"
        docker exec "$DTNME_CONTAINER" tail -n 60 /dtn/data/dtn.log 2>&1 || true
    fi
}

# =============================================================================
# TEST 2: Hardy as server, DTNME pings it
# =============================================================================
echo ""
echo "============================================================"
log_info "TEST 2: Hardy server with echo, DTNME pings"
echo "============================================================"

write_hardy_config "$TEST_DIR/hardy_config.toml"
start_hardy_server "$TEST_DIR/hardy_config.toml" || exit 1

# Start DTNME container — induct on 4557 (Hardy has 4556)
log_step "Starting DTNME to ping Hardy..."
start_dtnme \
    -e TCPCL_PORT="$((TCPCLV4_PORT + 1))" \
    -e REMOTE_PORT="$TCPCLV4_PORT"

# TEST 2 records FAIL by default; a peer-side failure falls through to the
# summary (only the Hardy-server-start failure above hard-exits, as a harness error).
dtnme_pings_hardy "TEST 2" "$((TCPCLV4_PORT + 1))"
TEST2_RESULT="$DTNME_PING_RESULT"

stop_dtnme
kill_process "$HARDY_PID" "hardy-bpa-server"
HARDY_PID=""
sleep 1

# =============================================================================
# TLS identities for TESTS 6 and 7
# =============================================================================
# A test CA signs each node's certificate, and both sides trust only the CA
# (see lib/tls.sh). A second CA that neither side trusts signs a certificate
# for ipn:$HARDY_NODE_NUM.0 that DTNME must refuse. The directory is mounted
# into the DTNME container read-only at /tls.
TLS_DIR="$TEST_DIR/tls"
mkdir -p "$TLS_DIR/hardy-ca"
DTNME_TLS=(
    -v "$TLS_DIR:/tls:ro"
    -e TLS_CERT_FILE=/tls/dtnme.crt
    -e TLS_KEY_FILE=/tls/dtnme.key
    -e TLS_CA_FILE=/tls/ca.crt
)

log_step "Generating TLS identities..."
TLS_SETUP=true
if make_tls_ca "$TLS_DIR" ca \
    && make_tls_ca "$TLS_DIR" rogue-ca \
    && make_tls_identity "$TLS_DIR" hardy "$HARDY_NODE_NUM" ca \
    && make_tls_identity "$TLS_DIR" dtnme "$DTNME_NODE_NUM" ca \
    && make_tls_identity "$TLS_DIR" rogue "$HARDY_NODE_NUM" rogue-ca; then
    cp "$TLS_DIR/ca.crt" "$TLS_DIR/hardy-ca/"
    # openssl writes the key readable only by its owner, and the container
    # runs as the dtn user, whose UID differs from the host user's. The key
    # is a one-day test key.
    chmod 644 "$TLS_DIR/dtnme.key"
else
    log_error "Generating TLS identities failed; TESTS 6 and 7 fail"
    TLS_SETUP=false
fi

# =============================================================================
# TEST 6: DTNME as mutual TLS server, Hardy pings it
# =============================================================================
echo ""
echo "============================================================"
log_info "TEST 6: DTNME mutual TLS server with echo, Hardy pings"
echo "============================================================"

TEST6_RESULT="FAIL"
for _ in 1; do
    [ "$TLS_SETUP" = true ] || break

    log_step "Starting DTNME with a mutual TLS TCP CL interface on port $TCPCLV4_PORT..."
    start_dtnme \
        -e TCPCL_PORT="$TCPCLV4_PORT" \
        -e REMOTE_PORT="$((TCPCLV4_PORT + 1))" \
        "${DTNME_TLS[@]}"

    if ! wait_for_port 127.0.0.1 "$TCPCLV4_PORT" 30 "$DTNME_CONTAINER"; then
        log_error "DTNME did not become ready on port $TCPCLV4_PORT; skipping TEST 6"
        docker logs "$DTNME_CONTAINER" 2>&1 | tail -50
        break
    fi
    sleep 2
    docker exec -d "$DTNME_CONTAINER" /dtn/bin/echo_me -B 5010 -s "ipn:$DTNME_NODE_NUM.7"
    sleep 2

    # A client certificate from a CA DTNME does not trust is refused, so the
    # pings below pass only on a certificate DTNME has verified.
    log_step "Hardy dialling DTNME with an untrusted client certificate (expected to be refused)..."
    hardy_ping "$BP_BIN" 1 \
        "ipn:$DTNME_NODE_NUM.7" "127.0.0.1:$TCPCLV4_PORT" \
        --source "ipn:$HARDY_NODE_NUM.12345" \
        --no-payload-crc \
        --tls-ca "$TLS_DIR/hardy-ca" \
        --tls-cert "$TLS_DIR/rogue.crt" \
        --tls-key "$TLS_DIR/rogue.key"
    if ! peer_sent_tls_alert UnknownCA; then
        log_error "TEST 6 FAILED: DTNME did not refuse an untrusted client certificate with an UnknownCA alert (bp ping exit code $PING_EXIT)"
        break
    fi

    # DTNME requests a client certificate but never sets
    # SSL_VERIFY_FAIL_IF_NO_PEER_CERT, so this dial only records whether it
    # accepts a dialer that presents none.
    log_step "Hardy dialling DTNME without a client certificate (recorded, not judged)..."
    hardy_ping "$BP_BIN" 1 \
        "ipn:$DTNME_NODE_NUM.7" "127.0.0.1:$TCPCLV4_PORT" \
        --source "ipn:$HARDY_NODE_NUM.12345" \
        --no-payload-crc \
        --tls-ca "$TLS_DIR/hardy-ca"
    case "$PING_EXIT" in
        0) log_warn "DTNME accepted a dialer without a client certificate" ;;
        2) log_info "DTNME refused a dialer without a client certificate" ;;
        *) log_warn "Dial without a client certificate ended with bp ping exit code $PING_EXIT" ;;
    esac

    # --tls-ca requires TLS and verifies DTNME's certificate as localhost;
    # --tls-cert and --tls-key answer DTNME's certificate request.
    log_step "Hardy pinging DTNME echo service at ipn:$DTNME_NODE_NUM.7 over mutual TLS..."
    hardy_ping "$BP_BIN" "$PING_COUNT" \
        "ipn:$DTNME_NODE_NUM.7" "127.0.0.1:$TCPCLV4_PORT" \
        --source "ipn:$HARDY_NODE_NUM.12345" \
        --no-payload-crc \
        --tls-ca "$TLS_DIR/hardy-ca" \
        --tls-cert "$TLS_DIR/hardy.crt" \
        --tls-key "$TLS_DIR/hardy.key"
    TEST6_RESULT=$(echo_result "$PING_OUTPUT" "$PING_EXIT")
    if [ "$TEST6_RESULT" = PASS ]; then
        log_info "TEST 6 PASSED: Hardy pinged DTNME over mutual TLS"
    else
        log_error "TEST 6 FAILED (bp ping exit code $PING_EXIT)"
    fi
done

if [ "$TEST6_RESULT" = "FAIL" ] && [ -n "$DTNME_CONTAINER" ]; then
    log_info "Last 80 lines of the DTNME daemon log:"
    docker exec "$DTNME_CONTAINER" tail -n 80 /dtn/data/dtn.log 2>&1 || true
fi

stop_dtnme
sleep 1

# =============================================================================
# TEST 7: Hardy as mutual TLS server, DTNME pings it
# =============================================================================
echo ""
echo "============================================================"
log_info "TEST 7: Hardy mutual TLS server with echo, DTNME pings"
echo "============================================================"

TEST7_RESULT="FAIL"
for _ in 1; do
    [ "$TLS_SETUP" = true ] || break

    # Hardy requires TLS and a client certificate signed by the test CA;
    # DTNME verifies Hardy's certificate against the CA only.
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

    log_step "Starting DTNME with a mutual TLS TCP CL link to Hardy..."
    start_dtnme \
        -e TCPCL_PORT="$((TCPCLV4_PORT + 1))" \
        -e REMOTE_PORT="$TCPCLV4_PORT" \
        "${DTNME_TLS[@]}"

    dtnme_pings_hardy "TEST 7" "$((TCPCLV4_PORT + 1))"
    TEST7_RESULT="$DTNME_PING_RESULT"
done

# =============================================================================
# Summary
# =============================================================================
echo ""
echo "============================================================"
log_info "TEST SUMMARY"
echo "============================================================"
echo ""
echo "  TEST 1 (Hardy pings DTNME): $TEST1_RESULT"
echo "  TEST 2 (DTNME pings Hardy): $TEST2_RESULT"
echo "  TEST 3 (Hardy pings DTNME, 64 KiB): $TEST3_RESULT"
echo "  TEST 4 (Hardy pings DTNME, 1 MiB): $TEST4_RESULT"
echo "  TEST 5 (DTNME reports delivery to Hardy): $TEST5_RESULT"
echo "  TEST 6 (Hardy pings DTNME over mutual TLS): $TEST6_RESULT"
echo "  TEST 7 (DTNME pings Hardy over mutual TLS): $TEST7_RESULT"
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
