# DTNME Dockerfile for Interop Testing
# NASA DTN Marshal Enterprise Implementation
#
# Builds DTNME from GitHub for interoperability testing
#
# Build:
#   docker build -t dtnme-interop .
#
# Build with specific version:
#   docker build -t dtnme-interop --build-arg DTNME_REF=v1.0.0 .
#
# Run:
#   docker run -it --rm --network host -e NODE_ID=1 dtnme-interop

FROM debian:trixie-slim AS builder

# Optional: specify a git ref (tag, branch, or commit hash)
#
# DTNME has no release tags. Pinned to master as of 2026-10-14 (declared 1.3.3),
# which builds with Boost >= 1.69 (no separate boost_system library) and so runs on
# the common trixie base. Earlier refs link Boost 1.67 and OpenSSL 1.1 and need
# Debian buster.
ARG DTNME_REF=1cbc0817dbb0

ENV DEBIAN_FRONTEND=noninteractive

# Install build dependencies
# Trixie ships Boost 1.83 (Beast/Asio), OpenSSL 3 and Tcl/Tk 8.6
RUN apt-get update && apt-get install -y --no-install-recommends \
    apt-utils \
    git \
    ca-certificates \
    build-essential \
    g++ \
    automake \
    autoconf \
    autotools-dev \
    libtool \
    libdb-dev \
    libboost-all-dev \
    libssl-dev \
    libtirpc-dev \
    tcl \
    tcl-dev \
    tk \
    tk-dev \
    && rm -rf /var/lib/apt/lists/*

# DTNME's build scripts call 'gmake'; trixie's make package already provides it
RUN command -v gmake >/dev/null || ln -s /usr/bin/make /usr/bin/gmake

# Clone DTNME from GitHub
WORKDIR /build
RUN git clone https://github.com/nasa/DTNME.git . && \
    git checkout ${DTNME_REF} && \
    { d=$(git describe --tags --always --dirty 2>/dev/null || git rev-parse --short HEAD); \
      m=$(grep -hm1 -E '^[[:space:]]*version[[:space:]]*=[[:space:]]*"[0-9]' Cargo.toml 2>/dev/null | sed -E 's/.*"([^"]+)".*/\1/'); \
      [ -z "$m" ] && m=$(grep -rhim1 'project[[:space:]]*(' CMakeLists.txt 2>/dev/null | grep -oE 'VERSION[[:space:]]+[0-9][0-9.]*' | grep -oE '[0-9][0-9.]*' | head -1); \
      [ -z "$m" ] && m=$(sed -n 's/.*AC_INIT(\[[^]]*\],[[:space:]]*\[\([^]]*\)\].*/\1/p' configure.ac 2>/dev/null | head -1); \
      [ -z "$m" ] && [ -f dtn-version.dat ] && m=$(awk 'NF>=3{printf "%s.%s.%s%s", $1, $2, $3, ($4 ? "-"$4 : "")}' dtn-version.dat); \
      [ -z "$m" ] && [ -f VERSION ] && m=$(head -1 VERSION); \
      printf '%s%s\n' "$d" "${m:+ (declared: $m)}"; } > /interop-version

# Build DTNME using the provided build script
RUN sh step_1_make_gcc_dtnme.sh && \
    mkdir -p /dtn && \
    sh step_2_install_dtnme.sh /dtn 1

# Runtime stage
FROM debian:trixie-slim@sha256:28de0877c2189802884ccd20f15ee41c203573bd87bb6b883f5f46362d24c5c2

ENV DEBIAN_FRONTEND=noninteractive

# Install runtime dependencies
RUN apt-get update && apt-get install -y --no-install-recommends \
    libdb5.3t64 \
    libboost-system1.83.0 \
    libboost-thread1.83.0 \
    libboost-filesystem1.83.0 \
    libboost-program-options1.83.0 \
    libssl3t64 \
    libtcl8.6 \
    libtk8.6 \
    libstdc++6 \
    libtirpc3t64 \
    && rm -rf /var/lib/apt/lists/*

# Create dtn user and directories
RUN useradd -m -s /bin/bash dtn && \
    mkdir -p /dtn/bin /dtn/conf /dtn/data

# Copy installed files from builder (step_2_install_dtnme.sh puts them in /dtn)
COPY --from=builder /dtn/bin/ /dtn/bin/
COPY --from=builder /dtn/dtnme_daemon.cfg /dtn/conf/dtnme_daemon.cfg
COPY --from=builder /interop-version /interop-version

# Copy our start script
COPY start_dtnme /dtn/bin/start_dtnme

RUN chmod +x /dtn/bin/*

# Set ownership
RUN chown -R dtn:dtn /dtn

# Environment variables
ENV NODE_ID=1
ENV TCPCL_PORT=4556
ENV REMOTE_HOST=""
ENV REMOTE_NODE=2
ENV PATH="/dtn/bin:${PATH}"

# Expose standard DTN ports
# 4556 - TCP/UDP Convergence Layer (standard)
# 4556 - Secure TCP Convergence Layer
# 1113 - LTP/UDP
# 5010 - DTN API
# 5050 - Console
EXPOSE 4556/tcp 4556/udp 4556/tcp 1113/udp 5010/tcp 5050/tcp

WORKDIR /dtn
USER dtn

ENTRYPOINT ["/dtn/bin/start_dtnme"]
