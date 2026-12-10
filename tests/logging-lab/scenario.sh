#!/bin/bash
# Runs one scenario against one build: scenario.sh BIN_DIR BP OUT_DIR
# BIN_DIR holds hardy-bpa-server and hardy-tcpclv4-server; BP is the bp
# client, the same for every run so only the servers' logs differ.
set -u
BIN=$(realpath "$1"); BP=$(realpath "$2"); D=$3; LAB=$(cd "$(dirname "$0")" && pwd)
rm -rf "$D"; mkdir -p "$D"; cd "$D" || exit 1
export NO_COLOR=1
cat > a.yaml <<'Y'
log-level: debug
admin-endpoints: ["ipn:1.0", "dtn://a/"]
status-reports: true
grpc: { address: "[::1]:50061", services: [application, cla, service] }
storage: { metadata: { type: memory }, bundle: { type: memory } }
static-routes: { routes-file: "a-routes", watch: none }
built-in-services: { echo: [7, echo] }
clas:
  - { name: tcp-a, type: tcpclv4, listeners: ["127.0.0.1:4556"] }
Y
printf 'ipn:3.* via ipn:3.0\nipn:4.* drop\n' > a-routes
cat > b.yaml <<'Y'
log-level: debug
admin-endpoints: ["ipn:2.0", "dtn://b/"]
status-reports: true
grpc: { address: "[::1]:50062", services: [application, cla, service] }
storage: { metadata: { type: memory }, bundle: { type: memory } }
static-routes: { routes-file: "b-routes", watch: none }
built-in-services: { echo: [7, echo] }
Y
printf 'ipn:*.* via ipn:1.0 priority 200\n' > b-routes
cat > cla.yaml <<'Y'
log-level: debug
bpa-address: "http://[::1]:50062"
cla-name: tcp-b
peers: ["127.0.0.1:4556"]
cla: { listeners: [] }
Y
cat > r.yaml <<'Y'
log-level: debug
admin-endpoints: ["ipn:1.0"]
status-reports: true
grpc: { address: "[::1]:50063", services: [application, cla, service] }
storage: { metadata: { type: sqlite, db-dir: "r-db" }, bundle: { type: localdisk, store-dir: "r-bundles" } }
static-routes: { routes-file: "a-routes", watch: none }
clas:
  - { name: tcp-r, type: tcpclv4, listeners: ["127.0.0.1:4557"] }
Y
cat > p.yaml <<'Y'
log-level: debug
admin-endpoints: ["ipn:9.0"]
grpc: { address: "[::1]:50065", services: [cla] }
storage: { metadata: { type: memory }, bundle: { type: memory } }
clas:
  - { name: tcp-p, type: tcpclv4, listeners: ["127.0.0.1:4599"] }
Y
cat > t.yaml <<'Y'
log-level: debug
admin-endpoints: ["ipn:8.0"]
grpc: { address: "[::1]:50064", services: [cla] }
storage: { metadata: { type: memory }, bundle: { type: memory } }
clas:
  - name: tcp-t
    type: tcpclv4
    listeners: ["127.0.0.1:4558"]
    tls: { required: true, ca-certs: t-ca, identity: { cert-file: t.crt, key-file: t.key } }
Y
cat > s.yaml <<'Y'
log-level: debug
admin-endpoints: ["ipn:6.0"]
grpc: { address: "[::1]:50066", services: [cla] }
storage: { metadata: { type: memory }, bundle: { type: localdisk, store-dir: "s-bundles" } }
static-routes: { routes-file: "a-routes", watch: none }
clas:
  - { name: tcp-s, type: tcpclv4, listeners: ["127.0.0.1:4561"] }
Y
printf 'log-level: debug\nbpa-address: "http://[::1]:50062"\ncla-name: tcp-dial\npeers: ["127.0.0.1:4599"]\ncla: { listeners: [] }\n' > cla-dial.yaml
printf 'log-level: debug\nbpa-address: "http://[::1]:50069"\ncla-name: tcp-nobpa\npeers: ["127.0.0.1:4556"]\ncla: { listeners: [] }\n' > cla-nobpa.yaml
printf 'log-level: debug\nbpa-address: "http://[::1]:50062"\ncla-name: tcp-tls\npeers: ["127.0.0.1:4558"]\ncla: { listeners: [], tls: { ca-certs: other-ca, server-name: localhost } }\n' > cla-tls.yaml
# The listener's certificate, and an unrelated CA the dialler trusts instead.
cert(){ openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 2 -subj "/CN=$3" -addext "subjectAltName=DNS:localhost,IP:127.0.0.1" -keyout "$1" -out "$2" 2>/dev/null; }
mkdir -p other-ca t-ca; cert t.key t.crt localhost; cp t.crt t-ca/; cert other-ca.key other-ca/ca.crt "Other CA"
TCPCL="python3 -I $LAB/tcpcl.py"

mark(){ echo "=== $(date -u +%H:%M:%S.%N | cut -c1-15) $*" | tee -a scen.log; }
waitport(){ for _ in $(seq 100); do (exec 3<>/dev/tcp/$1/$2) 2>/dev/null && return; sleep 0.1; done; echo "port $2 never opened"; }
stop(){ kill -INT "$1"; for _ in $(seq 50); do kill -0 "$1" 2>/dev/null || return; sleep 0.1; done; mark "$2 did not exit 5s after SIGINT, killed"; kill -9 "$1"; }
bpa(){ HARDY_BPA_SERVER_CONFIG_FILE=$1 exec "$BIN/hardy-bpa-server" "${@:2}"; }
cla(){ HARDY_TCPCLV4_CONFIG_FILE=${1:-cla.yaml} exec "$BIN/hardy-tcpclv4-server"; }
for p in 4556 4557 4558 4561 4599; do (exec 3<>/dev/tcp/127.0.0.1/$p) 2>/dev/null && { echo "port $p is in use, stop the server holding it first" >&2; exit 1; }; done

mark "start A (listens on TCPCLv4) and B (no CLA of its own)"
bpa a.yaml > A.log 2>&1 & A=$!; waitport 127.0.0.1 4556
bpa b.yaml > B.log 2>&1 & B=$!; sleep 1
mark "start the remote CLA of B, which dials A"
cla > CLA.log 2>&1 & C=$!; sleep 2
mark "ping ipn:2.7 through A and B (two bp clients)"
"$BP" ping ipn:2.7 127.0.0.1:4556 --via ipn:1.0 -c 2 -i 300ms -W 2s >> bp.log 2>&1
mark "send to ipn:3.7, no next hop, lifetime 3s (expires in A)"
"$BP" send ipn:3.7 127.0.0.1:4556 --via ipn:1.0 -l 3s -r all -W 6s -p hi >> bp.log 2>&1
mark "send to ipn:4.1, which A's routes drop"
"$BP" send ipn:4.1 127.0.0.1:4556 --via ipn:1.0 -r deleted -W 2s >> bp.log 2>&1
mark "send to ipn:9.7, no route at all"
"$BP" send ipn:9.7 127.0.0.1:4556 --via ipn:1.0 -r deleted -W 2s >> bp.log 2>&1
mark "failure: garbage, then a contact header alone, on A's TCPCLv4 port"
timeout 2 bash -c 'exec 3<>/dev/tcp/127.0.0.1/4556; printf garbage >&3; sleep 1' 2>/dev/null
$TCPCL 127.0.0.1 4556 ipn:77.0 contact; sleep 1
mark "failure: a peer sends A a transfer that is not a bundle"
$TCPCL 127.0.0.1 4556 ipn:77.0 garbled; sleep 1
mark "a peer reconnects to A in a loop (8 sessions, one node ID)"
for _ in $(seq 8); do $TCPCL 127.0.0.1 4556 ipn:88.0 hello; sleep 0.5; done; sleep 1
mark "kill the CLA (link A-B down)"
stop $C CLA; sleep 1
mark "ping ipn:2.7 while the link is down"
"$BP" ping ipn:2.7 127.0.0.1:4556 --via ipn:1.0 -c 1 -W 2s >> bp.log 2>&1
mark "restart the CLA"
cla >> CLA.log 2>&1 & C=$!; sleep 3
mark "failure: a second CLA of B dials 127.0.0.1:4599, which starts listening 12s later"
cla cla-dial.yaml > CLA-dial.log 2>&1 & CD=$!; sleep 12
bpa p.yaml > P.log 2>&1 & P=$!; sleep 6
stop $CD CLA-dial; stop $P P
mark "failure: a CLA starts while its BPA's gRPC endpoint is down"
timeout 5 bash -c "HARDY_TCPCLV4_CONFIG_FILE=cla-nobpa.yaml exec $BIN/hardy-tcpclv4-server" > CLA-nobpa.log 2>&1; sleep 1
mark "failure: a CLA of B dials T, whose certificate it does not trust"
bpa t.yaml > T.log 2>&1 & T=$!; waitport 127.0.0.1 4558
cla cla-tls.yaml > CLA-tls.log 2>&1 & CT=$!; sleep 7
stop $CT CLA-tls; stop $T T
mark "idle 10s"
sleep 10
mark "stop B (SIGINT)"
stop $B B; sleep 7
mark "stop A (SIGINT), then the CLA"
stop $A A; sleep 3; stop $C CLA
mark "failure: S's bundle directory turns read-only, then a bundle arrives"
bpa s.yaml > S.log 2>&1 & S=$!; waitport 127.0.0.1 4561
chmod -R a-w s-bundles
"$BP" send ipn:3.7 127.0.0.1:4561 --via ipn:6.0 -l 1h -W 2s -p unstorable >> bp.log 2>&1
chmod -R u+w s-bundles; stop $S S
mark "start R with persistent storage, store 3 bundles with no route (one with a 3s lifetime)"
bpa r.yaml > R.log 2>&1 & R=$!; waitport 127.0.0.1 4557
for l in 1h 1h 3s; do "$BP" send ipn:3.7 127.0.0.1:4557 --via ipn:1.0 -l $l -W 1s -p stored >> bp.log 2>&1; done
mark "stop R, wait 4s, delete one stored bundle's data, restart R with store recovery (-r)"
stop $R R; sleep 4; find r-bundles -type f | sort | head -1 | xargs -r rm
bpa r.yaml -r >> R.log 2>&1 & R=$!; waitport 127.0.0.1 4557; sleep 2
mark "stop R"
stop $R R
mark end
