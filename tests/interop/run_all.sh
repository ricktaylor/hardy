#!/bin/bash
# Run All Interoperability Tests
#
# Runs the existing interop test scripts and extracts RTT statistics
# to produce a markdown comparison table.
#
# Usage:
#   ./tests/interop/run_all.sh [--skip-build] [--no-peer-build] [--refresh] [--count N] [--log-dir DIR]
#
# Options:
#   --skip-build     Skip building Hardy binaries AND skip building any missing peer
#                    Docker image (such peers are reported "No image"). Default: build
#                    both, so a plain run will build absent peer images on demand.
#   --no-peer-build  Build Hardy as usual but never build a missing peer image; such
#                    peers are reported "No image". CI uses this after building the
#                    peer images itself with a registry cache.
#   --refresh        Force a clean rebuild (docker build --no-cache) of every peer
#                    image — picks up upstream/Dockerfile changes (passed to each script).
#   --count N        Pings per implementation (default 20; higher = tighter averages)
#   --log-dir DIR    Write each peer script's full output to DIR/<peer>.log
#
# Writes a generated results table to tests/interop/interop_results.md (git-tracked,
# do not edit by hand) and prints it to stdout.
#
# Exits 1 if any test's result is unexpected: a failure not listed in
# KNOWN_FAILURES (lib/gate.sh), a listed failure that now passes, or a peer
# script that fails before printing its summary. Peers without an image are
# reported but do not fail the run.

set -e

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WORKSPACE_DIR="$(cd "$SCRIPT_DIR/../.." && pwd)"

# shellcheck source=lib/wait.sh
source "$SCRIPT_DIR/lib/wait.sh"
# shellcheck source=lib/gate.sh
source "$SCRIPT_DIR/lib/gate.sh"
# shellcheck source=lib/ping.sh
source "$SCRIPT_DIR/lib/ping.sh"
# shellcheck source=../lib/docker_pins.sh
source "$SCRIPT_DIR/../lib/docker_pins.sh"

# Hardy build under test (git tag/commit), recorded in the results for provenance.
HARDY_VERSION="$(git -C "$WORKSPACE_DIR" describe --tags --always --dirty 2>/dev/null || echo unknown)"

# Configuration
PING_COUNT=20

# Parse options
SKIP_BUILD_FLAG=""
# Whether missing peer Docker images are built on demand; when false, peers
# without an image are skipped.
BUILD_PEERS=true
LOG_DIR=""
# When set, force each peer image to be rebuilt (--no-cache); passed to peer scripts.
REFRESH_FLAG=""
while [[ $# -gt 0 ]]; do
    case $1 in
        --skip-build)
            SKIP_BUILD_FLAG="--skip-build"
            BUILD_PEERS=false
            shift
            ;;
        --no-peer-build)
            BUILD_PEERS=false
            shift
            ;;
        --refresh)
            REFRESH_FLAG="--refresh"
            shift
            ;;
        --count|-c)
            PING_COUNT="$2"
            shift 2
            ;;
        --log-dir)
            LOG_DIR="$2"
            mkdir -p "$LOG_DIR"
            shift 2
            ;;
        *)
            echo "Unknown option: $1"
            echo "Usage: $0 [--skip-build] [--no-peer-build] [--refresh] [--count N] [--log-dir DIR]"
            exit 1
            ;;
    esac
done

# Colors for output
RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
BLUE='\033[0;34m'
NC='\033[0m'

log_info() { echo -e "${GREEN}[INFO]${NC} $*"; }
log_step() { echo -e "${BLUE}[STEP]${NC} $*"; }
log_warn() { echo -e "${YELLOW}[WARN]${NC} $*"; }

# Results array (name|min|avg|max|stddev|loss|pings|avg_us)
declare -a RESULTS
BASELINE_AVG_US=""
BASELINE_SUMMARY=""

# Convert duration string to microseconds for comparison
# Handles compound formats like: "42ms 450us", "12ms 273us 726ns", "1s 500ms", etc.
duration_to_us() {
    local dur="$1"
    local total_us=0

    # Extract and sum each component
    # Seconds
    if [[ "$dur" =~ ([0-9]+)s ]]; then
        total_us=$((total_us + ${BASH_REMATCH[1]} * 1000000))
    fi
    # Milliseconds
    if [[ "$dur" =~ ([0-9]+)ms ]]; then
        total_us=$((total_us + ${BASH_REMATCH[1]} * 1000))
    fi
    # Microseconds
    if [[ "$dur" =~ ([0-9]+)us ]]; then
        total_us=$((total_us + ${BASH_REMATCH[1]}))
    fi
    # Nanoseconds (convert to us, rounding)
    if [[ "$dur" =~ ([0-9]+)ns ]]; then
        total_us=$((total_us + (${BASH_REMATCH[1]} + 500) / 1000))
    fi

    if [ "$total_us" -gt 0 ]; then
        echo "$total_us"
    else
        echo ""
    fi
}

# Function to extract RTT stats from test output
# Looks for "rtt min/avg/max/stddev = X/Y/Z/W" lines
extract_rtt_stats() {
    local output="$1"
    local name="$2"

    # Only TEST 1's RTT summary, the first in the output, goes in the table:
    # the size sweep and the delivery report test print their own.
    local rtt_lines=$(echo "$output" | grep -m1 "rtt min/avg/max/stddev" || true)

    if [ -z "$rtt_lines" ]; then
        RESULTS+=("$name|-|-|-|-|N/A|-|")
        # Surface why: run_all captures each peer's output, so a silent N/A is
        # otherwise undebuggable. Show the tail of what the peer test printed.
        log_warn "$name: no RTT summary produced — last 25 lines of its output:"
        printf '%s\n' "$output" | tail -25 | sed 's/^/    /'
        return
    fi

    # Process each RTT line
    while IFS= read -r rtt_line; do
        if [ -n "$rtt_line" ]; then
            # Parse the values after the "="
            local values=$(echo "$rtt_line" | sed 's/.*= //')
            local min=$(echo "$values" | cut -d'/' -f1)
            local avg=$(echo "$values" | cut -d'/' -f2)
            local max=$(echo "$values" | cut -d'/' -f3)
            local stddev=$(echo "$values" | cut -d'/' -f4)

            # Extract loss from nearby line
            local loss=$(echo "$output" | grep -oP '\d+(\.\d+)?(?=% loss)' | head -1 || echo "?")

            # Extract ping counts from "N bundles transmitted, M received" line
            # Format: "30 bundles transmitted, 30 received, 0% loss" or "30 transmitted, 30 received"
            local stats_line=$(echo "$output" | grep -E '[0-9]+ (bundles )?transmitted' | head -1)
            local transmitted=""
            local received=""
            if [ -n "$stats_line" ]; then
                # Extract first number (transmitted) and number before "received"
                transmitted=$(echo "$stats_line" | sed -E 's/^([0-9]+).*/\1/')
                received=$(echo "$stats_line" | sed -E 's/.*,\s*([0-9]+)\s+received.*/\1/')
            fi
            [ -z "$transmitted" ] && transmitted="?"
            [ -z "$received" ] && received="?"
            local pings="${received}/${transmitted}"

            # Convert avg to microseconds for comparison
            local avg_us=$(duration_to_us "$avg")

            RESULTS+=("$name|$min|$avg|$max|$stddev|${loss}%|$pings|$avg_us")
        fi
    done <<< "$rtt_lines"
}

# =============================================================================
# Run tests
# =============================================================================
echo ""
echo "============================================================"
log_info "DTN Implementation Benchmark ($PING_COUNT pings each)"
echo "============================================================"
echo ""

# Hardy-to-Hardy (baseline)
# Run a simple single-direction test as baseline
log_step "Running Hardy baseline test..."

BP_BIN="$WORKSPACE_DIR/target/release/bp"
HARDY_IMAGE="hardy-bpa-server-interop"
HARDY_SIDECAR_IMAGE="hardy-tcpclv4-server-interop"

# Build if needed: the bp ping client and hardy-bpa-server (host binaries) and
# the Hardy echo-server image. The peer scripts are invoked with --skip-build
# and expect both host binaries to exist — hardy-bpa-server serves their
# reverse-direction (peer pings Hardy) tests. The echo server runs in Docker on
# the same pinned trixie base as the peers, so its RTT carries the same
# container/bridge overhead — a fair baseline, not an inline best case.
if [ -z "$SKIP_BUILD_FLAG" ]; then
    NOCACHE=(); [ -n "$REFRESH_FLAG" ] && NOCACHE=(--no-cache)
    log_info "Building bp (ping client) and hardy-bpa-server..."
    if ! (cd "$WORKSPACE_DIR" && cargo build --release -p hardy-tools -p hardy-bpa-server); then
        log_warn "bp build failed, skipping Hardy baseline"
        RESULTS+=("Hardy|-|-|-|-|Build failed|-|")
        BP_BIN=""
    fi

    if [ -n "$BP_BIN" ]; then
        log_info "Building Hardy echo image ($HARDY_IMAGE)..."
        # The production Dockerfile floats on base-image tags; pin them by
        # digest for the test build (see tests/lib/docker_pins.sh).
        if ! build_pinned_image "$HARDY_IMAGE" "$WORKSPACE_DIR/bpa-server/Dockerfile" \
            "$WORKSPACE_DIR" "${NOCACHE[@]}"; then
            log_warn "Hardy echo image build failed, skipping baseline"
            RESULTS+=("Hardy|-|-|-|-|Build failed|-|")
            BP_BIN=""
        fi
    fi

    # The mutual static peer test runs this image beside $HARDY_IMAGE.
    log_info "Building Hardy TCPCLv4 server image ($HARDY_SIDECAR_IMAGE)..."
    if ! build_pinned_image "$HARDY_SIDECAR_IMAGE" "$WORKSPACE_DIR/tcpclv4-server/Dockerfile" \
        "$WORKSPACE_DIR" "${NOCACHE[@]}"; then
        log_warn "Hardy TCPCLv4 server image build failed; the mutual static peer test will fail"
    fi

    # Build the MTCP/STCP CLA client for ION interop
    MTCP_CLA_DIR="$SCRIPT_DIR/mtcp"
    if [ -d "$MTCP_CLA_DIR" ]; then
        log_info "Building MTCP/STCP CLA client..."
        (cd "$MTCP_CLA_DIR" && cargo build --release) || {
            log_warn "MTCP CLA client build failed, ION test may be skipped"
        }
    fi

    SKIP_BUILD_FLAG="--skip-build"
fi

if [ -n "$BP_BIN" ] && [ -x "$BP_BIN" ] && docker image inspect "$HARDY_IMAGE" >/dev/null 2>&1; then
    # Config for the containerised Hardy echo node: echo service on 7, TCPCLv4 on 4559,
    # and the status reports TEST 5 checks.
    HARDY_TEST_DIR=$(mktemp -d)
    cat > "$HARDY_TEST_DIR/config.toml" << EOF
log-level = "warn"
status-reports = true
node-ids = "ipn:99.0"
[built-in-services]
echo = [7]
[storage.metadata]
type = "memory"
[storage.bundle]
type = "memory"
[[clas]]
name = "cl0"
type = "tcpclv4"
listeners = ["[::]:4559"]
EOF

    # Run the Hardy echo node in a container like the peers (config mounted, the
    # TCPCLv4 port published to the host), then ping it from the host bp client.
    docker rm -f hardy-interop >/dev/null 2>&1 || true
    launched=true
    docker run -d --name hardy-interop \
        -p 4559:4559 \
        -v "$HARDY_TEST_DIR/config.toml:/etc/hardy/config.toml:ro" \
        "$HARDY_IMAGE" -c /etc/hardy/config.toml >/dev/null 2>&1 || launched=false

    # Wait up to 30s for the TCPCLv4 port (noisy hosts start slowly); bail early only
    # if the container has actually exited. Liveness is checked via docker inspect
    # rather than a name-filtered `docker ps`, which can transiently miss.
    READY=false
    if [ "$launched" = true ]; then
        # Wait for the TCPCLv4 port; fast-fails if the container exits (see lib/wait.sh).
        if wait_for_port 127.0.0.1 4559 30 hardy-interop; then
            READY=true
        fi
    else
        log_warn "Hardy echo container failed to launch (is port 4559 already in use?)"
    fi

    if [ "$READY" = true ]; then
        # Port-connectable != handshake-ready: let the TCPCLv4 server settle before
        # the measured ping (the peer scripts keep the same grace after readiness).
        sleep 2
        OUTPUT=$("$BP_BIN" ping "ipn:99.7" "127.0.0.1:4559" \
            --source "ipn:1.1" \
            --count "$PING_COUNT" \
            2>&1) || true

        extract_rtt_stats "$OUTPUT" "Hardy"

        # TESTS 3 to 5 against the same echo node: the Hardy-to-Hardy reference
        # for the peers' TESTS 3 to 5.
        BASELINE_LOG=/dev/null
        [ -n "$LOG_DIR" ] && BASELINE_LOG="$LOG_DIR/Hardy.log"
        {
            size_sweep "$BP_BIN" "ipn:99.7" "127.0.0.1:4559" --source "ipn:1.1"
            delivery_report_test "$BP_BIN" "ipn:99.7" "127.0.0.1:4559" --source "ipn:1.1"
        } > "$BASELINE_LOG"
        BASELINE_SUMMARY="  TEST 3 (bp pings the Hardy echo node, 64 KiB): ${SWEEP_RESULTS[0]}
  TEST 4 (bp pings the Hardy echo node, 1 MiB): ${SWEEP_RESULTS[1]}
  TEST 5 (Hardy reports delivery to bp): $REPORT_RESULT"

        # Set baseline from first result (8 fields: name|min|avg|max|stddev|loss|pings|avg_us)
        if [ ${#RESULTS[@]} -gt 0 ]; then
            IFS='|' read -r _ _ _ _ _ _ _ avg_us <<< "${RESULTS[0]}"
            if [ -n "$avg_us" ]; then
                BASELINE_AVG_US="$avg_us"
                log_info "Baseline RTT: ${avg_us}us"
            fi
        fi
    else
        log_warn "Hardy echo container failed to start"
        docker logs hardy-interop 2>&1 | tail -20 || true
        RESULTS+=("Hardy|-|-|-|-|Failed to start|-|")
    fi

    # Cleanup
    docker rm -f hardy-interop >/dev/null 2>&1 || true
    rm -rf "$HARDY_TEST_DIR"
    log_info "Hardy baseline complete"
else
    log_warn "bp binary or Hardy image not found, skipping baseline"
    RESULTS+=("Hardy|-|-|-|-|Not built|-|")
fi

record_baseline_result "${RESULTS[0]}"
if [ -n "$BASELINE_SUMMARY" ]; then
    record_peer_results "Hardy" 0 "$BASELINE_SUMMARY"
fi

# run_peer NAME IMAGE SCRIPT
# Runs one peer's test script and records its RTT row and per-direction results.
run_peer() {
    local name="$1" image="$2" script="$SCRIPT_DIR/$3"
    local output exit_status=0
    if [ ! -x "$script" ]; then
        log_warn "$name test script not found, skipping"
        return
    fi
    if [ "$BUILD_PEERS" = false ] && ! docker image inspect "$image" &>/dev/null; then
        log_warn "$image Docker image not found, skipping"
        RESULTS+=("$name|-|-|-|-|No image|-|")
        return
    fi
    log_step "Running $name test..."
    output=$("$script" $SKIP_BUILD_FLAG $REFRESH_FLAG --count "$PING_COUNT" 2>&1) || exit_status=$?
    if [ -n "$LOG_DIR" ]; then
        printf '%s\n' "$output" > "$LOG_DIR/${name// /-}.log"
    fi
    extract_rtt_stats "$output" "$name"
    record_peer_results "$name" "$exit_status" "$output"
    log_info "$name complete"
}

# Two Hardy nodes that dial each other (IOP-13): gated like a peer, but its
# pings cross two Hardy nodes, so it has no row in the benchmark table.
log_step "Running Hardy mutual static peer test..."
MUTUAL_STATUS=0
MUTUAL_OUTPUT=$("$SCRIPT_DIR/hardy/test_hardy_mutual_peers.sh" $SKIP_BUILD_FLAG 2>&1) || MUTUAL_STATUS=$?
if [ -n "$LOG_DIR" ]; then
    printf '%s\n' "$MUTUAL_OUTPUT" > "$LOG_DIR/Hardy-mutual-peers.log"
fi
record_peer_results "Hardy mutual peers" "$MUTUAL_STATUS" "$MUTUAL_OUTPUT"
log_info "Hardy mutual static peer test complete"

run_peer "dtn7-rs" dtn7-interop dtn7-rs/test_dtn7rs_ping.sh
run_peer "HDTN" hdtn-interop HDTN/test_hdtn_ping.sh
run_peer "DTNME" dtnme-interop DTNME/test_dtnme_ping.sh
run_peer "ION" ion-interop ION/test_ion_ping.sh
# ION's TCPCLv4 CLA exists only on ION master, so its mutual TLS tests run
# against a second image; they send too few pings for a benchmark row.
if [ "$BUILD_PEERS" = false ] && ! docker image inspect ion-tcpclv4-interop &>/dev/null; then
    log_warn "ion-tcpclv4-interop Docker image not found, skipping"
    TEST_RESULTS+=("ION master|-|-|No image|-")
else
    log_step "Running ION master mutual TLS test..."
    ION_MTLS_STATUS=0
    ION_MTLS_OUTPUT=$("$SCRIPT_DIR/ION/test_ion_mtls.sh" $SKIP_BUILD_FLAG $REFRESH_FLAG 2>&1) || ION_MTLS_STATUS=$?
    if [ -n "$LOG_DIR" ]; then
        printf '%s\n' "$ION_MTLS_OUTPUT" > "$LOG_DIR/ION-master-mtls.log"
    fi
    record_peer_results "ION master" "$ION_MTLS_STATUS" "$ION_MTLS_OUTPUT"
    log_info "ION master mutual TLS test complete"
fi
run_peer "ud3tn" ud3tn-interop ud3tn/test_ud3tn_ping.sh
run_peer "NASA cFS" cfs-interop NASA-cFS/test_cfs_ping.sh
run_peer "Unibo-BP" unibo-bp-interop Unibo-BP/test_unibo_bp_ping.sh
# ESA-BP builds from a private source export rather than a public clone, so a
# host without the export or an image skips it instead of failing.
if docker image inspect esa-bp-interop &>/dev/null || [ -d "${ESA_BP_SRC:-$WORKSPACE_DIR/../esa-bp}/src" ]; then
    run_peer "ESA-BP" esa-bp-interop ESA-BP/test_esa_bp_ping.sh
else
    log_warn "ESA-BP source not found (set ESA_BP_SRC), skipping"
    RESULTS+=("ESA-BP|-|-|-|-|No source|-|")
fi

# =============================================================================
# Generate Markdown Table
# =============================================================================
echo ""
echo "============================================================"
log_info "RESULTS"
echo "============================================================"
echo ""

# Helper to calculate comparison percentage
calc_comparison() {
    local avg_us="$1"
    # Validate inputs are non-empty numeric values
    if [ -z "$avg_us" ] || [ -z "$BASELINE_AVG_US" ] || [ "$BASELINE_AVG_US" = "0" ]; then
        echo "-"
        return
    fi
    # Check that both values are numeric (digits only)
    if ! [[ "$avg_us" =~ ^[0-9]+$ ]] || ! [[ "$BASELINE_AVG_US" =~ ^[0-9]+$ ]]; then
        echo "-"
        return
    fi
    local pct=$(( avg_us * 100 / BASELINE_AVG_US ))
    if [ "$pct" -eq 100 ]; then
        echo "baseline"
    elif [ "$pct" -lt 100 ]; then
        echo "${pct}% (faster)"
    else
        echo "${pct}% (slower)"
    fi
}

# Collect each implementation's version into VERSION[name]: the Hardy build plus,
# for each peer, the upstream ref recorded in its image (/interop-version) or pinned
# in its Dockerfile, so the results record exactly which versions were tested.
declare -A VERSION
collect_versions() {
    VERSION["Hardy"]="$HARDY_VERSION"
    local meta name image dir df ref
    for meta in \
        "dtn7-rs|dtn7-interop|dtn7-rs" \
        "HDTN|hdtn-interop|HDTN" \
        "DTNME|dtnme-interop|DTNME" \
        "ION|ion-interop|ION" \
        "ud3tn|ud3tn-interop|ud3tn" \
        "NASA cFS|cfs-interop|NASA-cFS" \
        "Unibo-BP|unibo-bp-interop|Unibo-BP" \
        "ESA-BP|esa-bp-interop|ESA-BP"; do
        IFS='|' read -r name image dir <<< "$meta"
        df="$SCRIPT_DIR/$dir/docker/Dockerfile"
        # Every peer bakes its version into /interop-version at build time (git
        # describe + declared manifest version); read it back, overriding the
        # image entrypoint. ESA-BP is captured from its pinned ref before the
        # proprietary-strip and baked in the same way (see test_esa_bp_ping.sh).
        ref=$(docker run --rm --entrypoint cat "$image" /interop-version 2>/dev/null | head -1)
        if [ -z "$ref" ]; then
            # Fallback: the upstream ref pinned in the Dockerfile (image not built yet).
            ref=$(grep -m1 -E '^ARG [A-Z0-9_]+_REF=' "$df" 2>/dev/null | sed -E 's/^ARG [A-Z0-9_]+_REF=//; s/[[:space:]].*//')
        fi
        ref="${ref:-not built}"
        VERSION["$name"]="$ref"
    done
}
collect_versions

# Print markdown table
echo "## DTN Implementation Ping Benchmark"
echo ""
echo "| Implementation | Version | Min | Avg | Max | Stddev | Loss | Pings | vs Hardy |"
echo "|----------------|---------|-----|-----|-----|--------|------|-------|----------|"

for result in "${RESULTS[@]}"; do
    IFS='|' read -r name min avg max stddev loss pings avg_us <<< "$result"
    comparison=$(calc_comparison "$avg_us")
    ver="${VERSION[$name]:-unknown}"
    echo "| $name | $ver | $min | $avg | $max | $stddev | $loss | $pings | $comparison |"
done

echo ""
echo "_Benchmark: $PING_COUNT pings, $(date '+%Y-%m-%d %H:%M:%S')_"
echo ""
echo "## Results per test"
echo ""
print_test_results_table
echo ""

# Also save to file
OUTPUT_FILE="$SCRIPT_DIR/interop_results.md"
{
    echo "# DTN Implementation Ping Benchmark"
    echo ""
    echo "_Generated $(date '+%Y-%m-%d %H:%M:%S') by \`tests/interop/run_all.sh\` — do not edit by hand._"
    echo ""
    echo "| Implementation | Version | Min | Avg | Max | Stddev | Loss | Pings | vs Hardy |"
    echo "|----------------|---------|-----|-----|-----|--------|------|-------|----------|"
    for result in "${RESULTS[@]}"; do
        IFS='|' read -r name min avg max stddev loss pings avg_us <<< "$result"
        comparison=$(calc_comparison "$avg_us")
        ver="${VERSION[$name]:-unknown}"
        echo "| $name | $ver | $min | $avg | $max | $stddev | $loss | $pings | $comparison |"
    done
    echo ""
    echo "## Results per test"
    echo ""
    print_test_results_table
    echo ""
    echo "## Notes"
    echo ""
    echo "- **Pings**: Received/Transmitted count"
    echo "- **vs Hardy**: Percentage relative to Hardy baseline (100% = same, >100% = slower)"
    echo "- **Verdict**: Known failures are listed, with their reasons, in \`KNOWN_FAILURES\` in \`tests/interop/lib/gate.sh\`"
    echo "- Hardy, dtn7-rs, HDTN, DTNME, Unibo-BP use TCPCLv4; ud3tn uses MTCP; ION, ESA-BP, NASA cFS use STCP via client CLA; ION master runs only the mutual TLS tests (TCPCLv4) and has no benchmark row"
    echo "- All implementations, including the Hardy baseline, run in Docker on the pinned trixie base, so container/bridge overhead is common to every row"
    echo "- The TCPCLv4 rows are directly comparable; MTCP/STCP rows carry an extra mtcp-cla bridge hop, so 'vs Hardy' reflects transport as well as implementation for those"
} > "$OUTPUT_FILE"

log_info "Results saved to: $OUTPUT_FILE"

if [ "$UNEXPECTED_COUNT" -gt 0 ]; then
    echo -e "${RED}[FAIL]${NC} $UNEXPECTED_COUNT unexpected result(s); see \"Results per test\""
    exit 1
fi
