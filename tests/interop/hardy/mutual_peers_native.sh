# Native backend for test_hardy_mutual_peers.sh: each BPA and sidecar runs
# as a local process, with its log in TEST_DIR.
#
# Every backend defines the same functions; the test script sources one.

BPA_PID=(0 "" "")
SIDECAR_PID=(0 "" "")

# kill_process PID NAME
# Sends SIGTERM, then SIGKILL if the process is still running after 3 s.
kill_process() {
    local pid=$1 name=$2 count=0
    if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
        log_info "Stopping $name (PID $pid)..."
        kill "$pid" 2>/dev/null || true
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

# backend_build
# Builds the bp, hardy-bpa-server and hardy-tcpclv4-server binaries.
backend_build() {
    log_step "Building Hardy tools, bpa-server and tcpclv4-server..."
    (cd "$WORKSPACE_DIR" && cargo build --release -p hardy-tools -p hardy-bpa-server -p hardy-tcpclv4-server)
}

# backend_prepare
# Checks that the binaries exist.
backend_prepare() {
    BPA_BIN="$TARGET_DIR/release/hardy-bpa-server"
    SIDECAR_BIN="$TARGET_DIR/release/hardy-tcpclv4-server"
    local bin
    for bin in "$BP_BIN" "$BPA_BIN" "$SIDECAR_BIN"; do
        if [ ! -x "$bin" ]; then
            log_error "Binary not found at $bin"
            return 1
        fi
    done
}

backend_cleanup() {
    kill_process "${SIDECAR_PID[1]}" "tcpclv4-server 1"
    kill_process "${SIDECAR_PID[2]}" "tcpclv4-server 2"
    kill_process "${BPA_PID[1]}" "bpa-server 1"
    kill_process "${BPA_PID[2]}" "bpa-server 2"
}

# start_bpa N
# Starts node N's BPA and waits until it accepts gRPC connections.
start_bpa() {
    local n=$1
    write_bpa_config "$n" "[::1]:${GRPC_PORT[$n]}" "$TEST_DIR"
    "$BPA_BIN" -c "$TEST_DIR/bpa_$n.toml" > "$TEST_DIR/bpa_$n.log" 2>&1 &
    BPA_PID[n]=$!
    wait_for_port ::1 "${GRPC_PORT[$n]}" "$EVENT_WAIT"
}

# start_sidecar N
# Starts node N's sidecar. Appends to its log, so a restart keeps the earlier
# lines.
start_sidecar() {
    local n=$1
    write_sidecar_config "$n" "http://[::1]:${GRPC_PORT[$n]}" \
        "$(peer_name "$(other "$n")")" "127.0.0.1:${TCPCL_PORT[$n]}"
    "$SIDECAR_BIN" -c "$TEST_DIR/sidecar_$n.yaml" >> "$TEST_DIR/sidecar_$n.log" 2>&1 &
    SIDECAR_PID[n]=$!
}

# stop_sidecar N
stop_sidecar() {
    kill_process "${SIDECAR_PID[$1]}" "tcpclv4-server $1"
}

# node_log NAME
# Prints the log of NAME (bpa_N or sidecar_N).
node_log() {
    cat "$TEST_DIR/$1.log" 2>/dev/null
}

# peer_name N
# Prints how the other sidecar names node N's sidecar in its peers list.
peer_name() {
    echo "127.0.0.1:${TCPCL_PORT[$1]}"
}

# listen_addr N
# Prints the address node N's sidecar listens on, as the other node's logs
# print it.
listen_addr() {
    echo "127.0.0.1:${TCPCL_PORT[$1]}"
}
