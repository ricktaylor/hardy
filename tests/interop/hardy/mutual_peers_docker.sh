# Docker backend for test_hardy_mutual_peers.sh: each BPA and sidecar runs in
# its own container from the Hardy production images, on a Docker network of
# its own. Each sidecar's TCPCLv4 port is published on the host loopback for
# bp; the gRPC ports stay inside the network.
#
# Every backend defines the same functions; the test script sources one.

# shellcheck source=../../lib/docker_pins.sh
source "$SCRIPT_DIR/../../lib/docker_pins.sh"

# The BPA image is the one run_all.sh builds for its Hardy baseline.
BPA_IMAGE="hardy-bpa-server-interop"
SIDECAR_IMAGE="hardy-tcpclv4-server-interop"
NETWORK="hardy-mutual-peers"
CONTAINER_PREFIX="hardy-mutual-peers"
CONTAINER_GRPC_PORT=50051
CONTAINER_TCPCL_PORT=4556

# container NAME
# Prints the container that runs NAME (bpa_N or sidecar_N).
container() {
    echo "$CONTAINER_PREFIX-${1/_/-}"
}

# backend_build
# Builds the bp binary, which runs on the host, and both Hardy images.
backend_build() {
    log_step "Building Hardy tools..."
    (cd "$WORKSPACE_DIR" && cargo build --release -p hardy-tools) || return 1
    local nocache=()
    [ "$REFRESH" = true ] && nocache=(--no-cache)
    log_step "Building $BPA_IMAGE..."
    build_pinned_image "$BPA_IMAGE" "$WORKSPACE_DIR/bpa-server/Dockerfile" "$WORKSPACE_DIR" "${nocache[@]}" || return 1
    log_step "Building $SIDECAR_IMAGE..."
    build_pinned_image "$SIDECAR_IMAGE" "$WORKSPACE_DIR/tcpclv4-server/Dockerfile" "$WORKSPACE_DIR" "${nocache[@]}"
}

# backend_prepare
# Checks that bp and both images exist, then creates the Docker network.
backend_prepare() {
    local image
    if [ ! -x "$BP_BIN" ]; then
        log_error "Binary not found at $BP_BIN"
        return 1
    fi
    for image in "$BPA_IMAGE" "$SIDECAR_IMAGE"; do
        if ! docker image inspect "$image" &>/dev/null; then
            log_error "Docker image $image not found; run without --skip-build"
            return 1
        fi
    done
    backend_cleanup
    docker network create "$NETWORK" >/dev/null
}

# backend_cleanup
# Removes the containers and the network, including any a killed run left.
backend_cleanup() {
    local name
    for name in sidecar_1 sidecar_2 bpa_1 bpa_2; do
        docker rm -f "$(container "$name")" &>/dev/null || true
    done
    docker network rm "$NETWORK" &>/dev/null || true
}

# start_bpa N
# Starts node N's BPA and waits until its gRPC listener is bound.
start_bpa() {
    local n=$1
    write_bpa_config "$n" "0.0.0.0:$CONTAINER_GRPC_PORT" /test
    docker run -d --name "$(container "bpa_$n")" --network "$NETWORK" \
        -v "$TEST_DIR:/test:ro" \
        "$BPA_IMAGE" -c "/test/bpa_$n.toml" >/dev/null || return 1
    wait_for_log "bpa_$n" "$LOG_GRPC_LISTENING" 1
}

# start_sidecar N
# Starts node N's sidecar. A restart starts the same container again, so its
# log keeps the earlier lines.
start_sidecar() {
    local n=$1 name
    name=$(container "sidecar_$n")
    if docker container inspect "$name" &>/dev/null; then
        docker start "$name" >/dev/null
        return
    fi
    write_sidecar_config "$n" "http://$(container "bpa_$n"):$CONTAINER_GRPC_PORT" \
        "$(peer_name "$(other "$n")")" "0.0.0.0:$CONTAINER_TCPCL_PORT"
    docker run -d --name "$name" --network "$NETWORK" \
        -p "127.0.0.1:${TCPCL_PORT[$n]}:$CONTAINER_TCPCL_PORT" \
        -v "$TEST_DIR:/test:ro" \
        "$SIDECAR_IMAGE" -c "/test/sidecar_$n.yaml" >/dev/null
}

# stop_sidecar N
stop_sidecar() {
    log_info "Stopping $(container "sidecar_$1")..."
    docker stop -t 3 "$(container "sidecar_$1")" >/dev/null
}

# node_log NAME
# Prints the log of NAME (bpa_N or sidecar_N).
node_log() {
    docker logs "$(container "$1")" 2>&1
}

# peer_name N
# Prints how the other sidecar names node N's sidecar in its peers list. The
# sidecar resolves the name at each dial, so a restarted container is found
# even at a new address.
peer_name() {
    echo "$(container "sidecar_$1"):$CONTAINER_TCPCL_PORT"
}

# listen_addr N
# Prints the address node N's sidecar listens on, as the other node's logs
# print it.
listen_addr() {
    local ip
    ip=$(docker inspect -f "{{(index .NetworkSettings.Networks \"$NETWORK\").IPAddress}}" \
        "$(container "sidecar_$1")")
    echo "$ip:$CONTAINER_TCPCL_PORT"
}
