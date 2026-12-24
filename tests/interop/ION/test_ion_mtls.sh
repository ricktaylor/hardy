#!/bin/bash
# Interoperability test: Hardy <-> ION over TCPCLv4 mutual TLS
#
# ION's TCPCLv4 CLA exists only on ION master (see docker-tcpclv4/), so this
# script runs apart from test_ion_ping.sh, which tests an ION release over
# STCP. Both tests run over a session in which each side presents a
# certificate and verifies the other's:
#   6. ION's agent listens, Hardy pings ION's bpecho
#   7. ION's agent dials Hardy, ION's bping pings Hardy's echo service
#
# Prerequisites:
#   - Docker installed (for the ION container)
#   - openssl (generates the TLS identities)
#   - Hardy tools and bpa-server built
#
# Usage:
#   ./tests/interop/ION/test_ion_mtls.sh [--skip-build] [--refresh] [--count N]

set -e

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WORKSPACE_DIR="$(cd "$SCRIPT_DIR/../../.." && pwd)"

# shellcheck source=../lib/wait.sh
source "$SCRIPT_DIR/../lib/wait.sh"
# shellcheck source=../lib/ping.sh
source "$SCRIPT_DIR/../lib/ping.sh"
# shellcheck source=../lib/tls.sh
source "$SCRIPT_DIR/../lib/tls.sh"

HARDY_NODE_NUM=1
ION_NODE_NUM=2
WRONG_NODE_NUM=3
TCPCLV4_PORT=4556
ION_IMAGE="ion-tcpclv4-interop"
ION_CONTAINER_NAME="ion-tcpclv4-interop-test"
PING_COUNT=5

RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
BLUE='\033[0;34m'
NC='\033[0m'

log_info() { echo -e "${GREEN}[INFO]${NC} $*"; }
log_warn() { echo -e "${YELLOW}[WARN]${NC} $*"; }
log_error() { echo -e "${RED}[ERROR]${NC} $*"; }
log_step() { echo -e "${BLUE}[STEP]${NC} $*"; }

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

ION_CONTAINER=""
HARDY_PID=""
CLEANUP_IN_PROGRESS=""

# Helper to kill a process with SIGTERM, then SIGKILL if needed
kill_process() {
    local pid=$1
    local name=$2
    if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
        log_info "Stopping $name (PID $pid)..."
        kill "$pid" 2>/dev/null || true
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
    if [ -n "$CLEANUP_IN_PROGRESS" ]; then
        return
    fi
    CLEANUP_IN_PROGRESS=1

    log_info "Cleaning up..."
    docker rm -f "$ION_CONTAINER_NAME" 2>/dev/null || true
    kill_process "$HARDY_PID" "hardy-bpa-server"

    if [ -n "$TEST_DIR" ] && [ -d "$TEST_DIR" ]; then
        rm -rf "$TEST_DIR"
    fi

    log_info "Cleanup complete"
}
trap cleanup EXIT INT TERM

TEST_DIR=$(mktemp -d)
log_info "Using test directory: $TEST_DIR"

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

log_step "Checking for $ION_IMAGE Docker image..."
if [ "$REFRESH" = true ]; then
    log_info "Refreshing $ION_IMAGE image (--no-cache)..."
    docker build --no-cache -t "$ION_IMAGE" "$SCRIPT_DIR/docker-tcpclv4"
elif ! docker image inspect "$ION_IMAGE" &>/dev/null; then
    log_info "Building $ION_IMAGE Docker image (this may take a while)..."
    docker build -t "$ION_IMAGE" "$SCRIPT_DIR/docker-tcpclv4"
else
    log_info "Using existing $ION_IMAGE image"
fi
log_info "ION version: $(docker run --rm --entrypoint cat "$ION_IMAGE" /interop-version 2>/dev/null || echo unknown)"

# =============================================================================
# TLS identities
# =============================================================================
# A test CA signs each node's certificate, and both sides trust only the CA
# (see lib/tls.sh). Two certificates exist only to be refused by ION: one for
# ipn:$HARDY_NODE_NUM.0 signed by a CA neither side trusts, and one signed by
# the test CA for ipn:$WRONG_NODE_NUM.0, which does not match the Node ID
# Hardy sends. The directory is mounted into the ION container read-only at
# /tls.
TLS_DIR="$TEST_DIR/tls"
mkdir -p "$TLS_DIR/hardy-ca"
ION_TLS=(
    -v "$TLS_DIR:/tls:ro"
    -e TLS_CERT_FILE=/tls/ion.crt
    -e TLS_KEY_FILE=/tls/ion.key
    -e TLS_CA_FILE=/tls/ca.crt
)

log_step "Generating TLS identities..."
TLS_SETUP=true
if make_tls_ca "$TLS_DIR" ca \
    && make_tls_ca "$TLS_DIR" rogue-ca \
    && make_tls_identity "$TLS_DIR" hardy "$HARDY_NODE_NUM" ca \
    && make_tls_identity "$TLS_DIR" ion "$ION_NODE_NUM" ca \
    && make_tls_identity "$TLS_DIR" rogue "$HARDY_NODE_NUM" rogue-ca \
    && make_tls_identity "$TLS_DIR" wrong-node "$WRONG_NODE_NUM" ca; then
    cp "$TLS_DIR/ca.crt" "$TLS_DIR/hardy-ca/"
else
    log_error "Generating TLS identities failed; TESTS 6 and 7 fail"
    TLS_SETUP=false
fi

# start_ion DOCKER_RUN_ARGS...
# Starts the ION container with the TLS identity mounted and sets
# ION_CONTAINER. ION runs in the container's own IPC namespace, so its
# SysV and POSIX shared memory never outlives the container.
start_ion() {
    docker rm -f "$ION_CONTAINER_NAME" 2>/dev/null || true
    ION_CONTAINER=$(docker run -d \
        --name "$ION_CONTAINER_NAME" \
        --network host \
        --shm-size 256m \
        -e ION_NODE_NUM="$ION_NODE_NUM" \
        -e REMOTE_NODE="$HARDY_NODE_NUM" \
        "${ION_TLS[@]}" \
        "$@" \
        "$ION_IMAGE")
    log_info "Started ION container: ${ION_CONTAINER:0:12}"
}

# stop_ion
stop_ion() {
    if [ -n "$ION_CONTAINER" ]; then
        log_info "Stopping ION..."
        docker stop -t 5 "$ION_CONTAINER" 2>/dev/null || true
        docker rm -f "$ION_CONTAINER" 2>/dev/null || true
        ION_CONTAINER=""
    fi
}

# show_ion_log
show_ion_log() {
    if [ -n "$ION_CONTAINER" ]; then
        # A container whose agent has exited printed ion.log to its log.
        log_info "Last 120 lines of the ION container log:"
        docker logs "$ION_CONTAINER" 2>&1 | tail -n 120 || true
        if [ "$(docker inspect -f '{{.State.Running}}' "$ION_CONTAINER" 2>/dev/null)" = "true" ]; then
            log_info "Last 40 lines of ion.log:"
            docker exec "$ION_CONTAINER" tail -n 40 /ion/ion.log 2>&1 || true
        fi
    fi
}

# ion_log_count PATTERN
# Prints how many lines of ION's container log match the extended regular
# expression PATTERN.
ion_log_count() {
    docker logs "$ION_CONTAINER" 2>&1 | grep -cE "$1" || true
}

# The agent logs a session only once SESS_INIT has passed its Node ID check,
# and logs every inbound dial it ends, before or after that point.
ION_SESSION_LOG="TCPCL session established"
ION_DIAL_END_LOG="TCPCL session established|TCPCL session terminated|inbound session establishment failed"

# wait_for_dial_end COUNT_BEFORE DESCRIPTION
# Returns 1 unless ION's agent logs the end of a dial beyond the
# COUNT_BEFORE it had logged before the dial. The agent's stderr reaches the
# container log after bp ping returns, so a check that reads the log, or the
# next dial's count, waits for that line first. The 30 s bound only stops a
# hung run; the line follows the end of the dial at once.
wait_for_dial_end() {
    local count_before="$1" description="$2" waited=0
    while [ "$(ion_log_count "$ION_DIAL_END_LOG")" = "$count_before" ]; do
        if [ "$waited" -ge 30 ]; then
            log_error "TEST 6 FAILED: ION's agent logged no end to a dial $description"
            return 1
        fi
        sleep 1
        waited=$((waited + 1))
    done
}

# expect_refusal DESCRIPTION ALERT BP_PING_TLS_ARGS...
# Dials ION once with the given TLS options and returns 1 unless ION refuses
# the dial. ALERT names the fatal TLS alert, as rustls names it, with which
# ION refuses the handshake, or is "-" for a refusal at SESS_INIT, after the
# handshake. A refusal at SESS_INIT ends the session with SESS_TERM, and the
# ping bundle either fails to send (exit code 2) or is deleted for want of a
# route (exit code 1), depending on whether the SESS_TERM arrives first, so
# ION's own log is what shows the refusal: the agent logs the end of the
# dial and no new session.
expect_refusal() {
    local description="$1" alert="$2" sessions_before dial_ends_before
    shift 2
    sessions_before=$(ion_log_count "$ION_SESSION_LOG")
    dial_ends_before=$(ion_log_count "$ION_DIAL_END_LOG")
    log_step "Hardy dialling ION $description (expected to be refused)..."
    hardy_ping "$BP_BIN" 1 \
        "ipn:$ION_NODE_NUM.7" "127.0.0.1:$TCPCLV4_PORT" \
        --source "ipn:$HARDY_NODE_NUM.12345" \
        --tls-ca "$TLS_DIR/hardy-ca" \
        "$@"
    if [ "$alert" != "-" ]; then
        if ! peer_sent_tls_alert "$alert"; then
            log_error "TEST 6 FAILED: ION did not refuse a dial $description with a $alert alert (bp ping exit code $PING_EXIT)"
            return 1
        fi
        wait_for_dial_end "$dial_ends_before" "$description"
        return
    fi
    if [ "$PING_EXIT" -eq 0 ]; then
        log_error "TEST 6 FAILED: ION answered a ping over a dial $description"
        return 1
    fi
    wait_for_dial_end "$dial_ends_before" "$description" || return 1
    if [ "$(ion_log_count "$ION_SESSION_LOG")" != "$sessions_before" ]; then
        log_error "TEST 6 FAILED: ION established a session with a dial $description"
        return 1
    fi
}

# =============================================================================
# TEST 6: ION as mutual TLS server, Hardy pings it
# =============================================================================
echo ""
echo "============================================================"
log_info "TEST 6: ION mutual TLS server with bpecho, Hardy pings"
echo "============================================================"

TEST6_RESULT="FAIL"
for _ in 1; do
    [ "$TLS_SETUP" = true ] || break

    log_step "Starting ION with a mutual TLS TCPCLv4 agent listening on port $TCPCLV4_PORT..."
    start_ion -e TCPCL_LISTEN="0.0.0.0:$TCPCLV4_PORT"

    if ! wait_for_port 127.0.0.1 "$TCPCLV4_PORT" 60 "$ION_CONTAINER"; then
        log_error "ION's agent did not listen on port $TCPCLV4_PORT; skipping TEST 6"
        break
    fi
    sleep 2

    log_step "Starting bpecho service on ipn:$ION_NODE_NUM.7..."
    docker exec -d "$ION_CONTAINER" bpecho "ipn:$ION_NODE_NUM.7"
    sleep 2

    # ION requires a client certificate, chained to the test CA, whose
    # id-on-bundleEID is the Node ID Hardy sends, so the pings below pass
    # only on the certificate Hardy presents.
    expect_refusal "without a client certificate" CertificateRequired || break
    expect_refusal "with a client certificate from an untrusted CA" UnknownCA \
        --tls-cert "$TLS_DIR/rogue.crt" --tls-key "$TLS_DIR/rogue.key" || break
    expect_refusal "with a client certificate for ipn:$WRONG_NODE_NUM.0" - \
        --tls-cert "$TLS_DIR/wrong-node.crt" --tls-key "$TLS_DIR/wrong-node.key" || break

    # --tls-ca requires TLS and verifies ION's certificate as localhost;
    # --tls-cert and --tls-key answer ION's certificate request.
    log_step "Hardy pinging ION bpecho at ipn:$ION_NODE_NUM.7 over mutual TLS..."
    hardy_ping "$BP_BIN" "$PING_COUNT" \
        "ipn:$ION_NODE_NUM.7" "127.0.0.1:$TCPCLV4_PORT" \
        --source "ipn:$HARDY_NODE_NUM.12345" \
        --tls-ca "$TLS_DIR/hardy-ca" \
        --tls-cert "$TLS_DIR/hardy.crt" \
        --tls-key "$TLS_DIR/hardy.key"
    TEST6_RESULT=$(echo_result "$PING_OUTPUT" "$PING_EXIT")
    if [ "$TEST6_RESULT" = PASS ]; then
        log_info "TEST 6 PASSED: Hardy pinged ION over mutual TLS"
    else
        log_error "TEST 6 FAILED (bp ping exit code $PING_EXIT)"
    fi
done

if [ "$TEST6_RESULT" = "FAIL" ]; then
    show_ion_log
fi

stop_ion
sleep 1

# =============================================================================
# TEST 7: Hardy as mutual TLS server, ION pings it
# =============================================================================
echo ""
echo "============================================================"
log_info "TEST 7: Hardy mutual TLS server with echo, ION pings"
echo "============================================================"

TEST7_RESULT="FAIL"
for _ in 1; do
    [ "$TLS_SETUP" = true ] || break

    # Hardy requires TLS and a client certificate signed by the test CA;
    # ION verifies Hardy's certificate against the address it dials,
    # 127.0.0.1, and its id-on-bundleEID against Hardy's Node ID.
    cat > "$TEST_DIR/hardy_tls_config.toml" << CONFIG
log-level = "${HARDY_LOG_LEVEL:-info}"
status-reports = true
node-ids = "ipn:$HARDY_NODE_NUM.0"

[built-in-services]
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

[clas.tls]
required = true
ca-certs = "$TLS_DIR/hardy-ca"
client-auth = "required"

[clas.tls.identity]
cert-file = "$TLS_DIR/hardy.crt"
key-file = "$TLS_DIR/hardy.key"
CONFIG

    log_step "Starting Hardy BPA server..."
    "$BPA_BIN" -c "$TEST_DIR/hardy_tls_config.toml" &
    HARDY_PID=$!
    if ! wait_for_port 127.0.0.1 "$TCPCLV4_PORT" 30 || ! kill -0 "$HARDY_PID" 2>/dev/null; then
        log_error "TEST 7 FAILED: Hardy BPA server with mutual TLS failed to start"
        break
    fi
    log_info "Hardy BPA server started with PID $HARDY_PID"

    log_step "Starting ION with a mutual TLS TCPCLv4 agent dialling Hardy..."
    start_ion -e TCPCL_CONNECT="127.0.0.1:$TCPCLV4_PORT"

    # The agent logs each session it establishes; bping is sent only once
    # the session is up, so no ping waits out a redial.
    log_info "Waiting for ION's agent to establish its session with Hardy..."
    SESSION_UP=false
    for _ in $(seq 1 120); do
        if docker logs "$ION_CONTAINER" 2>&1 | grep -q "TCPCL session established.*(TLS)"; then
            SESSION_UP=true
            break
        fi
        if [ "$(docker inspect -f '{{.State.Running}}' "$ION_CONTAINER" 2>/dev/null)" != "true" ]; then
            break
        fi
        sleep 0.5
    done
    if [ "$SESSION_UP" = false ]; then
        log_error "TEST 7 FAILED: ION's agent established no TLS session with Hardy"
        break
    fi
    log_info "ION's agent established a TLS session with Hardy"

    log_step "ION bping to Hardy echo service at ipn:$HARDY_NODE_NUM.7..."
    PING_OUTPUT=$(timeout "$((PING_COUNT * 2 + 10))s" docker exec "$ION_CONTAINER" \
        bping -c "$PING_COUNT" -q 5 \
        "ipn:$ION_NODE_NUM.1" "ipn:$HARDY_NODE_NUM.7" \
        2>&1) || true
    echo "$PING_OUTPUT"
    echo ""

    # bping reports "N bundles transmitted, M bundles received, X% bundle loss"
    STATS_LINE=$(echo "$PING_OUTPUT" | grep "bundle loss" | head -1)
    RECEIVED=$(echo "$STATS_LINE" | sed -E 's/.*, ([0-9]+) bundles received.*/\1/')
    # "0.00% bundle loss" also matches inside "20.00% bundle loss", so the
    # count is what shows that every ping was answered.
    if [ "$RECEIVED" = "$PING_COUNT" ]; then
        log_info "TEST 7 PASSED: ION received $RECEIVED responses from Hardy over mutual TLS"
        TEST7_RESULT="PASS"
    elif [ -n "$STATS_LINE" ]; then
        log_error "TEST 7 FAILED: $STATS_LINE"
    else
        log_error "TEST 7 FAILED: No echo responses received"
    fi
done

if [ "$TEST7_RESULT" = "FAIL" ]; then
    show_ion_log
fi

# =============================================================================
# Summary
# =============================================================================
echo ""
echo "============================================================"
log_info "TEST SUMMARY"
echo "============================================================"
echo ""
echo "  TEST 6 (Hardy pings ION over mutual TLS): $TEST6_RESULT"
echo "  TEST 7 (ION pings Hardy over mutual TLS): $TEST7_RESULT"
echo ""

if [ "$TEST6_RESULT" = "PASS" ] && [ "$TEST7_RESULT" = "PASS" ]; then
    log_info "All ION mutual TLS interoperability tests passed"
    exit 0
else
    log_error "Some tests failed"
    exit 1
fi
