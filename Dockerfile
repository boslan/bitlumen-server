# Multi-arch (`linux/amd64` + `linux/arm64`) slim NAS image for BitLumen:
# static Rust + engine_core + minimal audio-only FFmpeg built on Bullseye
# (`glibc <= 2.31`), packaged on `debian:trixie-slim` with `ca-certificates` + `zlib1g`.
#
# Build from repository root:
#   docker build -t bitlumen .

ARG JOBS=2

FROM debian:bullseye-slim@sha256:e5b6442dd2e9684cf5e87d8338b5968f3b348636fc0be6d7850a381e3731a2bd AS lt-base
ARG JOBS=2
ARG OPENSSL_VERSION=3.3.2
ARG OPENSSL_SHA256=2e8a40b01979afe8be0bbfb3de5dc1c6709fedb46d6c89c10da114ab5fc3d281
RUN sed -i 's|deb.debian.org/debian-security|archive.debian.org/debian-security|g; s|deb.debian.org/debian|archive.debian.org/debian|g' /etc/apt/sources.list \
 && echo 'deb http://archive.debian.org/debian bullseye-backports main' >> /etc/apt/sources.list \
 && apt-get -o Acquire::Check-Valid-Until=false update \
 && apt-get install -y --no-install-recommends \
      g++ make git ca-certificates pkg-config perl \
      libboost-dev curl xz-utils binutils \
 && apt-get install -y --no-install-recommends -t bullseye-backports cmake \
 && rm -rf /var/lib/apt/lists/*
RUN curl -fsSL "https://github.com/openssl/openssl/releases/download/openssl-${OPENSSL_VERSION}/openssl-${OPENSSL_VERSION}.tar.gz" -o /tmp/openssl.tar.gz \
 && echo "${OPENSSL_SHA256}  /tmp/openssl.tar.gz" | sha256sum -c - \
 && mkdir -p /tmp/openssl-src \
 && tar -xzf /tmp/openssl.tar.gz --strip-components=1 -C /tmp/openssl-src \
 && cd /tmp/openssl-src \
 && ./config --prefix=/opt/openssl --openssldir=/etc/ssl --libdir=lib no-shared no-tests no-apps no-docs -fPIC \
 && make -j"${JOBS}" \
 && make install_sw \
 && rm -rf /tmp/openssl.tar.gz /tmp/openssl-src
WORKDIR /lt
COPY vendor/engine/scripts/libtorrent.sh scripts/
COPY vendor/engine/patches patches
RUN PKG_CONFIG_PATH=/opt/openssl/lib/pkgconfig \
    LT_CMAKE_ARGS="-DOPENSSL_ROOT_DIR=/opt/openssl -DOPENSSL_USE_STATIC_LIBS=TRUE" \
    JOBS="${JOBS}" scripts/libtorrent.sh /tmp/libtorrent /opt/lt && rm -rf /tmp/libtorrent

FROM debian:bullseye-slim@sha256:e5b6442dd2e9684cf5e87d8338b5968f3b348636fc0be6d7850a381e3731a2bd AS ffmpeg-build
ARG JOBS=2
RUN sed -i 's|deb.debian.org/debian-security|archive.debian.org/debian-security|g; s|deb.debian.org/debian|archive.debian.org/debian|g' /etc/apt/sources.list \
 && apt-get -o Acquire::Check-Valid-Until=false update \
 && apt-get install -y --no-install-recommends \
      build-essential pkg-config curl ca-certificates xz-utils zlib1g-dev nasm binutils \
 && rm -rf /var/lib/apt/lists/*
COPY vendor/media/scripts/ffmpeg-minimal.sh /tmp/ffmpeg-minimal.sh
RUN chmod +x /tmp/ffmpeg-minimal.sh \
 && JOBS="${JOBS}" /tmp/ffmpeg-minimal.sh /tmp/ffmpeg-src /opt/bitlumen \
 && rm -rf /tmp/ffmpeg-src /tmp/ffmpeg-minimal.sh

FROM lt-base AS rust-build
ARG JOBS=2
ENV RUSTUP_HOME=/usr/local/rustup \
    CARGO_HOME=/usr/local/cargo \
    PATH=/usr/local/cargo/bin:$PATH \
    CARGO_BUILD_JOBS=${JOBS} \
    CARGO_TARGET_DIR=/tmp/target

RUN curl -fsSL https://sh.rustup.rs \
      | sh -s -- -y --default-toolchain 1.100.0 --profile minimal --no-modify-path \
 && rustc --version && cargo --version

RUN apt-get -o Acquire::Check-Valid-Until=false update \
 && apt-get install -y --no-install-recommends nlohmann-json3-dev \
 && rm -rf /var/lib/apt/lists/*

WORKDIR /repo
COPY vendor/engine/src vendor/engine/src
COPY vendor/media vendor/media
COPY vendor/source-protocol vendor/source-protocol
COPY Cargo.toml Cargo.lock build.rs ./
COPY certs certs
COPY src src

WORKDIR /repo
RUN ! cargo tree --locked -i aws-lc-rs 2>/dev/null | grep -q aws-lc-rs \
 && BITLUMEN_STATIC_DEPS=1 \
    BITLUMEN_LT_PREFIX=/opt/lt \
    BITLUMEN_OPENSSL_LIB_DIR=/opt/openssl/lib \
    CXXFLAGS="-I/opt/openssl/include" \
    cargo build --locked --release --bin bitlumen \
 && mkdir -p /opt/bitlumen/bin \
 && cp /tmp/target/release/bitlumen /opt/bitlumen/bin/bitlumen \
 && strip --strip-unneeded /opt/bitlumen/bin/bitlumen \
 && rm -rf /tmp/target

COPY --from=ffmpeg-build /opt/bitlumen/bin /opt/bitlumen/bin

FROM debian:trixie-slim@sha256:a29215f6a35e51e22adffa17f89e9d2ef06214e64a2bad10d765c46aea49f11f AS runtime
RUN apt-get update && apt-get install -y --no-install-recommends \
      ca-certificates zlib1g \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --uid 10001 --no-create-home --shell /usr/sbin/nologin bitlumen \
    && mkdir -p /data && chown bitlumen:bitlumen /data

COPY --from=rust-build /opt/bitlumen/bin /opt/bitlumen/bin

ENV BITLUMEN_DATA_DIR=/data \
    DATA_DIR=/data \
    PORT=8090 \
    HOST=0.0.0.0

USER bitlumen
VOLUME /data
EXPOSE 8090 6882 6882/udp
ENTRYPOINT ["/opt/bitlumen/bin/bitlumen"]
