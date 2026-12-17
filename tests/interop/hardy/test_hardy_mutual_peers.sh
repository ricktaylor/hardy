#!/bin/bash
# Interoperability test: two Hardy TCPCLv4 entities that dial each other
#
# Runs two Hardy nodes, each a hardy-bpa-server with a hardy-tcpclv4-server
# sidecar, and lists each sidecar as a static peer of the other, so both
# dial. Checks:
#   1. Each BPA holds one TCPCLv4 peer for the other node, at the address
#      its own sidecar dialled; the session the other side dialled in is
#      withheld.
#   2. Bundles each way ride the sending side's dialled session, never the
#      session the other side dialled in.
#   3. After node 2's sidecar restarts, node 1's sidecar dials it again and
#      checks 1 and 2 hold again.
#
# The pings come from bp, run on the host as a third node (ipn:3 or ipn:4)
# that connects to one sidecar and routes through that node to the other
# node's echo service, so each ping crosses the link between the two
# sidecars. Each BPA has a static route back to the bp node on the other side.
#
# By default the BPAs and sidecars run in Docker, from the Hardy production
# images (mutual_peers_docker.sh). With --native they run as local processes
# (mutual_peers_native.sh).
#
# Usage:
#   ./tests/interop/hardy/test_hardy_mutual_peers.sh [--native] [--skip-build] [--refresh] [--count N]
#
# Options:
#   --native       Run the nodes as local processes instead of containers
#   --skip-build   Skip building bp and the Hardy images (with --native, the
#                  Hardy binaries)
#   --refresh      Build the Hardy images without the Docker cache
#   --count N      Number of pings each way (default: 5)
#
# Environment:
#   CARGO_TARGET_DIR  Where the binaries are (default: <workspace>/target)
#   KEEP_TEST_DIR     If set, keep the configs (and, with --native, the logs)
#                     in the test directory

set -e

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WORKSPACE_DIR="$(cd "$SCRIPT_DIR/../../.." && pwd)"
TARGET_DIR="${CARGO_TARGET_DIR:-$WORKSPACE_DIR/target}"
BP_BIN="$TARGET_DIR/release/bp"

# shellcheck source=../lib/wait.sh
source "$SCRIPT_DIR/../lib/wait.sh"

# Node N runs its BPA as ipn:N.0, and its sidecar's TCPCLv4 port is
# TCPCL_PORT[N] on the host. With --native, its gRPC port is GRPC_PORT[N]. The
# bp node pinging through node N is ipn:PINGER[N].
GRPC_PORT=(0 50071 50072)
TCPCL_PORT=(0 4570 4571)
PINGER=(0 3 4)
PING_COUNT=5
PING_SERVICE=12345
# How long to wait for a sidecar to connect or an adjacency to settle. Each
# wait ends at the event; this only bounds an event that never comes.
EVENT_WAIT=30

# The log lines the checks read, each with the crate and function that logs
# it. A change to one of these events updates this block.
#
# hardy-proto GrpcServer::new, once the gRPC socket is bound.
LOG_GRPC_LISTENING="gRPC server hosting .* listening on "
# hardy-tcpclv4-server Tcpclv4Server::dial_and_hold, once the dialled session
# is registered and any pool it displaces withdrawn.
LOG_CONNECTED="Connected to peer"
# hardy-tcpclv4-server Tcpclv4Server::dial_and_hold, then the peer as listed
# in the sidecar's peers.
LOG_NO_SESSION="No session left to peer"
# hardy-tcpclv4 ConnectionRegistry::register_session and reconcile, then
# "<address> for <node ID>".
LOG_WITHHOLDING="Withholding"
# hardy-tcpclv4 Tcpclv4::forward, at debug, then the peer's address.
LOG_FORWARDING="Forwarding bundle to TCPCLv4 peer at"
# hardy-bpa ClaRegistry::add_peer, at debug, as
# "Added new peer <peer ID>: [<node IDs>] at <address> via CLA <name>".
LOG_PEER_ADDED="Added new peer"
LOG_PEER_ADDED_VIA="via CLA"
# hardy-bpa ClaRegistry::remove_peer, at debug, then the peer ID.
LOG_PEER_REMOVED="Removed peer"
# hardy-bpa ClaRegistry::withdraw_peers, then the CLA's name.
LOG_CLA_UNREGISTERED="Unregistered CLA:"
# hardy-bpa ClaAddress's Display form of a TCP address, in every address
# above.
LOG_TCP_ADDRESS="tcp:"
# hardy-bpv7 IpnNodeId's Debug form ends in "node_number: <N> }", in
# LOG_PEER_ADDED's node IDs.
LOG_NODE_NUMBER="node_number:"

RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
BLUE='\033[0;34m'
NC='\033[0m'

log_info() { echo -e "${GREEN}[INFO]${NC} $*"; }
log_warn() { echo -e "${YELLOW}[WARN]${NC} $*"; }
log_error() { echo -e "${RED}[ERROR]${NC} $*"; }
log_step() { echo -e "${BLUE}[STEP]${NC} $*"; }

BACKEND=docker
SKIP_BUILD=false
REFRESH=false
while [[ $# -gt 0 ]]; do
    case $1 in
        --native)
            BACKEND=native
            shift
            ;;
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

# shellcheck source=mutual_peers_docker.sh
source "$SCRIPT_DIR/mutual_peers_$BACKEND.sh"

CLEANUP_IN_PROGRESS=""
cleanup() {
    if [ -n "$CLEANUP_IN_PROGRESS" ]; then
        return
    fi
    CLEANUP_IN_PROGRESS=1
    log_info "Cleaning up..."
    backend_cleanup
    if [ -z "$KEEP_TEST_DIR" ] && [ -n "$TEST_DIR" ] && [ -d "$TEST_DIR" ]; then
        rm -rf "$TEST_DIR"
    fi
    log_info "Cleanup complete"
}
trap cleanup EXIT INT TERM

# other N
# Prints the number of the node that is not N.
other() {
    echo $((3 - $1))
}

# write_bpa_config N GRPC_ADDRESS CONFIG_DIR
# Writes node N's BPA config, and its route back to the bp node on the other
# side, to TEST_DIR. CONFIG_DIR is where the BPA sees TEST_DIR. The BPA runs at
# debug level, so it logs each TCPCLv4 peer the sidecar adds and removes.
write_bpa_config() {
    local n=$1 o
    o=$(other "$n")
    echo "ipn:${PINGER[$o]}.* via ipn:$o.0" > "$TEST_DIR/routes_$n"
    cat > "$TEST_DIR/bpa_$n.toml" << EOF
log-level = "debug"
node-ids = "ipn:$n.0"

[grpc]
address = "$2"
services = ["cla"]

[built-in-services]
echo = [7]

[static-routes]
routes-file = "$3/routes_$n"
watch = "none"

[storage.metadata]
type = "memory"

[storage.bundle]
type = "memory"
EOF
}

# write_sidecar_config N BPA_ADDRESS PEER LISTENER
# Writes node N's sidecar config to TEST_DIR, with PEER as its static peer.
# The sidecar runs at debug level, so it logs the address of every bundle it
# forwards.
write_sidecar_config() {
    cat > "$TEST_DIR/sidecar_$1.yaml" << EOF
log-level: debug
bpa-address: "$2"
cla-name: "tcpclv4-node$1"
peers: ["$3"]
cla:
  listeners: ["$4"]
EOF
}

# log_lines NAME [FROM_LINE]
# Prints the log of NAME from FROM_LINE (default 1) without its ANSI colour
# codes.
log_lines() {
    node_log "$1" | tail -n +"${2:-1}" | sed 's/\x1b\[[0-9;]*m//g'
}

# log_count NAME PATTERN [FROM_LINE]
# Prints how many lines of NAME's log from FROM_LINE (default 1) match the
# extended regex PATTERN.
log_count() {
    log_lines "$1" "${3:-1}" | grep -cE "$2" || true
}

# wait_for_log NAME PATTERN COUNT [FROM_LINE]
# Waits up to EVENT_WAIT seconds for COUNT lines of NAME's log from FROM_LINE
# to match PATTERN.
wait_for_log() {
    local i
    for (( i = 0; i < EVENT_WAIT * 10; i++ )); do
        if [ "$(log_count "$1" "$2" "${4:-1}")" -ge "$3" ]; then
            return 0
        fi
        sleep 0.1
    done
    return 1
}

# lines NAME
# Prints the number of lines in NAME's log.
lines() {
    node_log "$1" | wc -l
}

# inbound_addr N FROM_LINE
# Prints the address of the session the other node's sidecar dialled in to
# node N's sidecar, from the line that withholds it.
inbound_addr() {
    local o
    o=$(other "$1")
    log_lines "sidecar_$1" "$2" \
        | grep -oE "$LOG_WITHHOLDING $LOG_TCP_ADDRESS[^ ]+ for ipn:$o\.0" | tail -1 \
        | awk -v prefix="$LOG_TCP_ADDRESS" '{print substr($(NF - 2), length(prefix) + 1)}'
}

# peers_of N NODE
# Prints the address of each TCPCLv4 peer node N's BPA holds for ipn:NODE.0,
# one per line: each peer added for the node and neither removed since nor
# dropped with its CLA's registration (the BPA has one CLA).
peers_of() {
    log_lines "bpa_$1" | awk \
        -v added="$LOG_PEER_ADDED " -v via=" $LOG_PEER_ADDED_VIA " \
        -v removed="$LOG_PEER_REMOVED " -v unregistered="$LOG_CLA_UNREGISTERED " \
        -v at=" at $LOG_TCP_ADDRESS" -v node="$LOG_NODE_NUMBER $2 }" '
        # Prints the number that follows PREFIX on the line.
        function number_after(prefix,    rest) {
            rest = substr($0, index($0, prefix) + length(prefix))
            match(rest, /^[0-9]+/)
            return substr(rest, 1, RLENGTH)
        }
        index($0, added) {
            id = number_after(added)
            if (index($0, node) && match($0, at "[^ ]+" via)) {
                live[id] = substr($0, RSTART + length(at), RLENGTH - length(at) - length(via))
            }
        }
        index($0, removed) { delete live[number_after(removed)] }
        index($0, unregistered) { split("", live) }
        END { for (id in live) print live[id] }
    '
}

# adjacency_result N FROM_LINE
# Prints PASS if node N's BPA holds one peer for the other node, at the other
# sidecar's listening address, and node N's sidecar has withheld the session
# the other sidecar dialled in since FROM_LINE of its log.
adjacency_result() {
    local n=$1 o peers inbound
    o=$(other "$n")
    peers=$(peers_of "$n" "$o")
    inbound=$(inbound_addr "$n" "$2")
    log_info "Node $n: peers held for ipn:$o.0: [$(echo "$peers" | paste -sd ' ')], withheld inbound session: [$inbound]" >&2
    if [ "$peers" = "$(listen_addr "$o")" ] && [ -n "$inbound" ]; then
        echo PASS
    else
        echo FAIL
    fi
}

# wait_for_adjacency N FROM_LINE
# Waits until node N's sidecar has withheld the other sidecar's session.
wait_for_adjacency() {
    local o
    o=$(other "$1")
    wait_for_log "sidecar_$1" "$LOG_WITHHOLDING [^ ]+ for ipn:$o\.0" 1 "$2"
}

# ping_through N
# Pings the other node's echo service from bp node ipn:PINGER[N], through
# node N. Sets PING_PASS to PASS if every ping came back.
ping_through() {
    local n=$1 o output exit_code=0 transmitted received
    o=$(other "$n")
    log_step "bp (ipn:${PINGER[$n]}.0) pinging ipn:$o.7 through node $n..."
    output=$(timeout $((PING_COUNT * 2 + 40))s "$BP_BIN" ping "ipn:$o.7" "127.0.0.1:${TCPCL_PORT[$n]}" \
        --via "ipn:$n.0" \
        --source "ipn:${PINGER[$n]}.$PING_SERVICE" \
        --count "$PING_COUNT" \
        --timeout "$((PING_COUNT * 2 + 10))s" \
        2>&1) || exit_code=$?
    echo "$output"
    echo ""
    transmitted=$(grep -oE '^[0-9]+ bundles transmitted' <<< "$output" | grep -oE '^[0-9]+' || true)
    received=$(grep -oE 'transmitted, [0-9]+ received' <<< "$output" | grep -oE '[0-9]+' || true)
    if [ "$exit_code" -eq 0 ] && [ -n "$received" ] && [ "$received" = "$transmitted" ]; then
        PING_PASS=PASS
    else
        PING_PASS=FAIL
    fi
}

# forwarding_result N FROM_LINE
# Prints PASS if, since FROM_LINE of its log, node N's sidecar forwarded
# 2 * PING_COUNT bundles to the other sidecar's listening address, its own
# pinger's requests and the other pinger's replies, and none to the session
# the other sidecar dialled in.
forwarding_result() {
    local n=$1 o dialled inbound to_dialled to_inbound=0
    o=$(other "$n")
    dialled=$(listen_addr "$o")
    inbound=$(inbound_addr "$n" "$2")
    to_dialled=$(log_count "sidecar_$n" "$LOG_FORWARDING $dialled\$" "$2")
    if [ -n "$inbound" ]; then
        to_inbound=$(log_count "sidecar_$n" "$LOG_FORWARDING $inbound\$" "$2")
    fi
    log_info "Node $n sidecar: $to_dialled bundles forwarded to $dialled (dialled), $to_inbound to ${inbound:-?} (inbound)" >&2
    if [ "$to_dialled" -eq $((2 * PING_COUNT)) ] && [ -n "$inbound" ] && [ "$to_inbound" -eq 0 ]; then
        echo PASS
    else
        echo FAIL
    fi
}

# all_pass RESULT...
# Prints PASS if every RESULT is PASS.
all_pass() {
    local result
    for result in "$@"; do
        if [ "$result" != PASS ]; then
            echo FAIL
            return
        fi
    done
    echo PASS
}

# show_logs
# Prints each node's whole log, which cleanup removes with the containers.
show_logs() {
    local name
    for name in bpa_1 sidecar_1 bpa_2 sidecar_2; do
        log_info "The $name log:"
        node_log "$name" || true
    done
}

banner() {
    echo ""
    echo "============================================================"
    log_info "$*"
    echo "============================================================"
}

# start_nodes
# Starts both BPAs, then both sidecars, and waits until each sidecar has
# connected to its peer.
start_nodes() {
    local n
    log_step "Starting both BPAs..."
    for n in 1 2; do
        if ! start_bpa "$n"; then
            log_error "bpa-server $n is not accepting gRPC connections"
            return 1
        fi
    done
    log_step "Starting both sidecars, each listing the other as a static peer..."
    start_sidecar 1
    start_sidecar 2
    # The dial loop logs LOG_CONNECTED once the session is registered and any
    # pool it displaces withdrawn, so each BPA's peers are settled when it
    # appears.
    for n in 1 2; do
        if ! wait_for_log "sidecar_$n" "$LOG_CONNECTED" 1; then
            log_error "Sidecar $n did not connect to its peer"
            return 1
        fi
    done
    log_info "Both sidecars connected to their peer"
}

# run_test1
# Sets TEST1_RESULT: each BPA holds one peer for the other node.
run_test1() {
    banner "TEST 1: each BPA holds one peer for the other node"
    wait_for_adjacency 1 1 || true
    wait_for_adjacency 2 1 || true
    TEST1_RESULT=$(all_pass "$(adjacency_result 1 1)" "$(adjacency_result 2 1)")
}

# run_test2
# Sets TEST2_RESULT: bundles each way ride the sender's dialled session.
run_test2() {
    local ping1 ping2
    banner "TEST 2: bundles each way ride the sender's dialled session"
    ping_through 1
    ping1=$PING_PASS
    ping_through 2
    ping2=$PING_PASS
    TEST2_RESULT=$(all_pass "$ping1" "$ping2" \
        "$(forwarding_result 1 1)" "$(forwarding_result 2 1)")
}

# run_test3
# Sets TEST3_RESULT: node 1 redials node 2's sidecar after it restarts, and
# tests 1 and 2 hold again on the lines logged since.
run_test3() {
    local from1 from2 adjacency1 adjacency2 ping1 ping2
    banner "TEST 3: node 1 redials node 2's sidecar after it restarts"
    from1=$(($(lines sidecar_1) + 1))
    from2=$(($(lines sidecar_2) + 1))
    stop_sidecar 2
    if ! wait_for_log sidecar_1 "$LOG_NO_SESSION $(peer_name 2)" 1 "$from1"; then
        log_error "Sidecar 1 did not see its session to node 2 end"
        return
    fi
    log_step "Restarting node 2's sidecar..."
    start_sidecar 2
    if ! wait_for_log sidecar_1 "$LOG_CONNECTED" 1 "$from1"; then
        log_error "Sidecar 1 did not redial node 2"
        return
    fi
    if ! wait_for_log sidecar_2 "$LOG_CONNECTED" 1 "$from2"; then
        log_error "Restarted sidecar 2 did not connect to node 1"
        return
    fi
    wait_for_adjacency 1 "$from1" || true
    wait_for_adjacency 2 "$from2" || true
    adjacency1=$(adjacency_result 1 "$from1")
    adjacency2=$(adjacency_result 2 "$from2")
    ping_through 1
    ping1=$PING_PASS
    ping_through 2
    ping2=$PING_PASS
    TEST3_RESULT=$(all_pass "$adjacency1" "$adjacency2" "$ping1" "$ping2" \
        "$(forwarding_result 1 "$from1")" "$(forwarding_result 2 "$from2")")
}

TEST1_RESULT="FAIL"
TEST2_RESULT="FAIL"
TEST3_RESULT="FAIL"

TEST_DIR=$(mktemp -d)
log_info "Using test directory: $TEST_DIR ($BACKEND backend)"

if [ "$SKIP_BUILD" = false ]; then
    backend_build
fi
backend_prepare

if start_nodes; then
    run_test1
    run_test2
    run_test3
fi

if [ "$TEST1_RESULT" != PASS ] || [ "$TEST2_RESULT" != PASS ] || [ "$TEST3_RESULT" != PASS ]; then
    show_logs
fi

banner "TEST SUMMARY"
echo ""
echo "  TEST 1 (one adjacency each): $TEST1_RESULT"
echo "  TEST 2 (dialled session each way): $TEST2_RESULT"
echo "  TEST 3 (redial after restart): $TEST3_RESULT"
echo ""

if [ "$TEST1_RESULT" = PASS ] && [ "$TEST2_RESULT" = PASS ] && [ "$TEST3_RESULT" = PASS ]; then
    log_info "Mutual static peer test completed successfully"
    exit 0
else
    log_error "Some tests failed"
    exit 1
fi
