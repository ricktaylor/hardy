#!/bin/bash
# Start Unibo-BP in Docker for interactive testing
#
# Usage:
#   ./tests/interop/Unibo-BP/start_unibo_bp.sh
#
# Then in another terminal:
#   bp ping ipn:2.7 127.0.0.1:4556 --source ipn:1.12345

set -e

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

UNIBO_IMAGE="unibo-bp-interop"
UNIBO_CONTAINER_NAME="unibo-bp-interop-test"
UNIBO_NODE_NUM=2
UNIBO_PORT=4556
HARDY_NODE_NUM=1

cleanup() {
    echo ""
    echo "Stopping Unibo-BP container..."
    docker stop -t 2 "$UNIBO_CONTAINER_NAME" 2>/dev/null || true
    docker rm -f "$UNIBO_CONTAINER_NAME" 2>/dev/null || true
    echo "Cleanup complete"
    exit 0
}
trap cleanup INT TERM

if ! docker image inspect "$UNIBO_IMAGE" &>/dev/null; then
    echo "Building $UNIBO_IMAGE image (this may take a while)..."
    docker build -t "$UNIBO_IMAGE" "$SCRIPT_DIR/docker"
fi

docker rm -f "$UNIBO_CONTAINER_NAME" 2>/dev/null || true

echo "Starting Unibo-BP (ipn:$UNIBO_NODE_NUM.0) with a TCPCL induct on port $UNIBO_PORT..."
docker run -d \
    --name "$UNIBO_CONTAINER_NAME" \
    --network host \
    -e NODE_ID="$UNIBO_NODE_NUM" \
    -e TCPCL_PORT="$UNIBO_PORT" \
    -e REMOTE_NODE="$HARDY_NODE_NUM" \
    "$UNIBO_IMAGE" >/dev/null

until docker logs "$UNIBO_CONTAINER_NAME" 2>&1 | grep -q '^Unibo-BP ready$'; do
    if [ "$(docker inspect -f '{{.State.Running}}' "$UNIBO_CONTAINER_NAME" 2>/dev/null)" != "true" ]; then
        echo "Unibo-BP exited during configuration:"
        docker logs "$UNIBO_CONTAINER_NAME" 2>&1 | tail -50
        cleanup
    fi
    sleep 0.5
done

echo ""
echo "============================================"
echo "Unibo-BP ready for testing"
echo ""
echo "  Node:     ipn:$UNIBO_NODE_NUM.0"
echo "  Echo:     ipn:$UNIBO_NODE_NUM.7"
echo "  TCPCL:    127.0.0.1:$UNIBO_PORT (v3 or v4)"
echo "  Route:    ipn:$HARDY_NODE_NUM.0 (static)"
echo ""
echo "Test with:"
echo "  bp ping ipn:$UNIBO_NODE_NUM.7 127.0.0.1:$UNIBO_PORT \\"
echo "    --source ipn:$HARDY_NODE_NUM.12345"
echo ""
echo "Unibo-BP tools run inside the container, e.g.:"
echo "  docker exec $UNIBO_CONTAINER_NAME unibo-bp-admin routing static get --destination-table"
echo ""
echo "Press Ctrl+C to stop..."
echo "============================================"

docker logs -f "$UNIBO_CONTAINER_NAME" &
docker wait "$UNIBO_CONTAINER_NAME" >/dev/null || true

cleanup
