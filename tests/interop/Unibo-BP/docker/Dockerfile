# Unibo-BP Dockerfile for Interop Testing
# University of Bologna BPv7 implementation (GPL-3.0-or-later)
#
# Builds Unibo-BP from GitLab for interoperability testing. The GPL code stays
# inside this test image; Hardy only talks to it over TCPCLv4.
#
# Build:
#   docker build -t unibo-bp-interop .
#
# Build with specific version:
#   docker build -t unibo-bp-interop --build-arg UNIBO_BP_REF=<commit> .
#
# Run:
#   docker run -it --rm --network host -e NODE_ID=2 unibo-bp-interop

FROM debian:trixie-slim AS builder

# Unibo-BP has no release tags. Pinned to the commit that adds TCPCLv4
# (RFC 9174), merged to main on 2026-12-06; earlier commits speak only
# TCPCLv3, QUIC and LTP, none of which Hardy implements.
ARG UNIBO_BP_REF=f1337d35

ENV DEBIAN_FRONTEND=noninteractive

# The CMake configure step downloads fmt and CLI11 from GitHub. TLS for
# TCPCLv4 (WITH_TCPCL_TLS=1) links OpenSSL: the mutual TLS tests (TESTS 6
# and 7) need it, and a TCPCL induct or outduct given no certificate still
# runs in cleartext.
RUN apt-get update && apt-get install -y --no-install-recommends \
    git \
    ca-certificates \
    build-essential \
    cmake \
    libssl-dev \
    && rm -rf /var/lib/apt/lists/*

# The submodule external/cgr/unibo-cgr has a relative URL (../unibo-cgr), so it
# resolves to gitlab.com/unibo-dtn/unibo-cgr at the commit the pin records.
WORKDIR /build
RUN git clone https://gitlab.com/unibo-dtn/unibo-bp.git . && \
    git checkout ${UNIBO_BP_REF} && \
    git submodule update --init --recursive && \
    { d=$(git describe --tags --always --dirty 2>/dev/null || git rev-parse --short HEAD); \
      m=$(sed -n '/^project(/,/)/s/^[[:space:]]*VERSION[[:space:]]\{1,\}\([0-9][0-9.]*\).*/\1/p' CMakeLists.txt | head -1); \
      printf '%s%s\n' "$d" "${m:+ (declared: $m)}"; } > /interop-version

RUN make init WITH_TCPCL_TLS=1 && make && make install

# Runtime stage
FROM debian:trixie-slim@sha256:28de0877c2189802884ccd20f15ee41c203573bd87bb6b883f5f46362d24c5c2

ENV DEBIAN_FRONTEND=noninteractive

RUN apt-get update && apt-get install -y --no-install-recommends \
    libstdc++6 \
    libssl3t64 \
    && rm -rf /var/lib/apt/lists/*

# make install puts the binaries in /usr/local/bin and the shared libraries
# in /usr/local/lib.
COPY --from=builder /usr/local/bin/ /usr/local/bin/
COPY --from=builder /usr/local/lib/ /usr/local/lib/
COPY --from=builder /interop-version /interop-version
RUN ldconfig

COPY start_unibo_bp /usr/local/bin/start_unibo_bp
RUN chmod +x /usr/local/bin/start_unibo_bp

# Every Unibo-BP client (unibo-bp-admin, unibo-bp-ping, unibo-bp-echo, the
# TCPCL daemon) finds the node through $UNIBO_BP, and the node keeps its
# sockets, mmap storage and unibo-bp.log there. /dev/shm keeps it on tmpfs.
ENV UNIBO_BP=/dev/shm/unibo-bp

ENV NODE_ID=2
ENV TCPCL_PORT=4556
ENV REMOTE_NODE=1
ENV REMOTE_HOST=""
ENV REMOTE_PORT=""

EXPOSE 4556/tcp

ENTRYPOINT ["/usr/local/bin/start_unibo_bp"]
