# ION Dockerfile for the TCPCLv4 mutual TLS interop tests
# NASA Interplanetary Overlay Network (ION) DTN Implementation
#
# Builds ION's TCPCLv4 CLA (tcp4cli, tcp4clo and the standalone
# tcpclv4_agent, OpenSSL TLS) for test_ion_mtls.sh. The STCP tests use the
# ion-interop image in ../docker, built from an ION release.
#
# Build:
#   docker build -t ion-tcpclv4-interop .

FROM debian:trixie-slim AS builder

# The TCPCLv4 CLA exists only on master, configured with
# --enable-tcpclv4-external, which ION labels a demo prototype; no ION
# release has it (4.2.1-a.2, of 2026-11-06, does not). Pinned to master as of
# 2026-12-22.
ARG ION_REF=c5796d4e261f4f60736ee1b77e35dd670b20a55a
ARG CORES=4

ENV DEBIAN_FRONTEND=noninteractive

RUN apt-get update && apt-get install -y --no-install-recommends \
    git \
    ca-certificates \
    build-essential \
    automake \
    autoconf \
    autoconf-archive \
    libtool \
    pkg-config \
    libssl-dev \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /build
RUN git clone https://github.com/nasa-jpl/ION-DTN.git . && \
    git checkout ${ION_REF} && \
    { d=$(git describe --tags --always --dirty 2>/dev/null || git rev-parse HEAD); \
      m=$(sed -n 's/.*AC_INIT(\[[^]]*\],[[:space:]]*\[\([^]]*\)\].*/\1/p' configure.ac 2>/dev/null | head -1); \
      printf '%s%s\n' "$d" "${m:+ (declared: $m)}"; } > /interop-version

RUN autoreconf -fi && \
    ./configure --prefix=/usr/local --enable-tcpclv4-external && \
    make -j${CORES} && \
    make DESTDIR=/install install && \
    test -x /install/usr/local/bin/tcpclv4_agent

# Runtime stage
FROM debian:trixie-slim@sha256:28de0877c2189802884ccd20f15ee41c203573bd87bb6b883f5f46362d24c5c2

ENV DEBIAN_FRONTEND=noninteractive

RUN apt-get update && apt-get install -y --no-install-recommends \
    libgcc-s1 \
    libssl3t64 \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /install/usr/local/ /usr/local/
COPY --from=builder /interop-version /interop-version
RUN ldconfig

COPY start_ion_tcpclv4 /usr/local/bin/start_ion_tcpclv4
RUN chmod +x /usr/local/bin/start_ion_tcpclv4

# The container runs as root: the private key the test mounts is readable
# only by its owner on the host.
RUN mkdir -p /ion
WORKDIR /ion

ENV ION_NODE_NUM=2
ENV REMOTE_NODE=1

ENTRYPOINT ["/usr/local/bin/start_ion_tcpclv4"]
