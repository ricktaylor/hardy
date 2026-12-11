# Pass/fail gate for run_all.sh.
#
# Each peer script ends with a summary of one line per test, such as
# "  TEST 2 (DTNME pings Hardy): FAIL". record_peer_results reads those lines
# and run_all.sh exits non-zero if any result is unexpected.

# Tests that are known to fail, keyed "<peer> TEST <n>", with the reason.
# A listed test that starts passing is also unexpected, so the list
# cannot go stale.
KNOWN_FAILURES=(
    # dtn7-rs acknowledges the last segment of a multi-segment transfer
    # without the END flag (core/dtn7/src/cla/tcp/mod.rs, XferAck in the
    # Receiving branch), so Hardy rejects the transfer and closes the session
    # for any bundle over dtn7-rs's 64,000 B segment MRU.
    "dtn7-rs TEST 3"
    "dtn7-rs TEST 4"
    # DTNME encodes each status assertion's flag as an unsigned integer, not
    # the boolean RFC 9171 §6.1.1 requires (BundleStatusReport.cc), so Hardy
    # cannot parse its status reports.
    "DTNME TEST 5"
    # ud3tn creates every status report with sequence number 1 and a
    # millisecond creation time (components/bundle7/reports.c), so the
    # received and delivered reports of one bundle share a bundle ID and
    # Hardy discards the delivered report as a duplicate.
    "ud3tn TEST 5"
)

# One row per test: name|test|description|result|verdict.
declare -a TEST_RESULTS
UNEXPECTED_COUNT=0

is_known_failure() {
    local key="$1" known
    for known in "${KNOWN_FAILURES[@]}"; do
        [ "$known" = "$key" ] && return 0
    done
    return 1
}

# classify_result NAME TEST RESULT
# Prints the verdict for one direction; returns 1 if the result is unexpected.
classify_result() {
    local key="$1 TEST $2" result="$3"
    case "$result" in
        SKIP) echo "skipped" ;;
        PASS)
            if is_known_failure "$key"; then
                echo "**known failure now passes; remove it from KNOWN_FAILURES**"
                return 1
            fi
            echo "pass"
            ;;
        *)
            if is_known_failure "$key"; then
                echo "known failure"
            else
                echo "**unexpected failure**"
                return 1
            fi
            ;;
    esac
}

# record_peer_results NAME EXIT_STATUS OUTPUT
# Appends the peer's tests to TEST_RESULTS. A peer that exits non-zero
# without a summary failed in the harness (missing binary, Hardy server did
# not start) and is recorded as one unexpected row.
record_peer_results() {
    local name="$1" exit_status="$2" output="$3"
    local summary_re='^[[:space:]]*TEST ([0-9]+) \((.*)\):[[:space:]]*([A-Z]+)'
    local line test description result verdict found=false
    while IFS= read -r line; do
        [[ "$line" =~ $summary_re ]] || continue
        found=true
        test="${BASH_REMATCH[1]}"
        description="${BASH_REMATCH[2]}"
        result="${BASH_REMATCH[3]}"
        verdict=$(classify_result "$name" "$test" "$result") || UNEXPECTED_COUNT=$((UNEXPECTED_COUNT + 1))
        TEST_RESULTS+=("$name|$test|$description|$result|$verdict")
    done <<< "$output"
    if [ "$found" = false ]; then
        TEST_RESULTS+=("$name|-|-|ERROR|**harness error (exit $exit_status, no summary)**")
        UNEXPECTED_COUNT=$((UNEXPECTED_COUNT + 1))
    fi
}

# record_baseline_result RESULT_ROW
# Gates the Hardy baseline: it passes only if every ping got a reply.
record_baseline_result() {
    local pings
    IFS='|' read -r _ _ _ _ _ _ pings _ <<< "$1"
    local received="${pings%/*}" transmitted="${pings#*/}"
    if [[ "$received" =~ ^[0-9]+$ ]] && [ "$received" -gt 0 ] && [ "$received" = "$transmitted" ]; then
        TEST_RESULTS+=("Hardy|1|bp pings the Hardy echo node|PASS|pass")
    else
        TEST_RESULTS+=("Hardy|1|bp pings the Hardy echo node|FAIL|**unexpected failure**")
        UNEXPECTED_COUNT=$((UNEXPECTED_COUNT + 1))
    fi
}

# print_test_results_table
# Prints TEST_RESULTS as a markdown table.
print_test_results_table() {
    local row name test description result verdict
    echo "| Implementation | Test | Description | Result | Verdict |"
    echo "|----------------|------|-------------|--------|---------|"
    for row in "${TEST_RESULTS[@]}"; do
        IFS='|' read -r name test description result verdict <<< "$row"
        echo "| $name | $test | $description | $result | $verdict |"
    done
}
