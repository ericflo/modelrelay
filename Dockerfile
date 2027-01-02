# syntax=docker/dockerfile:1@sha256:87999aa3d42bdc6bea60565083ee17e86d1f3339802f543c0d03998580f9cb89

# Formal TLA+ protocol and agent wake models with negative controls. Bounded: see scripts/check-model.sh.
FROM eclipse-temurin:21-jre-alpine@sha256:5d7689f47d670aca766b9503a70bccc2d73b4eb9221ae8f714ae958313c4ce70 AS model
RUN apk upgrade --no-cache
WORKDIR /src
ADD --checksum=sha256:936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88 \
    https://github.com/tlaplus/tlaplus/releases/download/v1.7.4/tla2tools.jar \
    /src/.tools/tla2tools-1.7.4.jar
COPY spec/ spec/
COPY scripts/check-model.sh scripts/check-model.sh
RUN scripts/check-model.sh && mkdir -p /checks && touch /checks/model.passed

FROM rust:1.99.1-slim-bookworm@sha256:f2c004e3d2d8b547e8cf7ffbc29205385f4e71d23e53e4e383065db5e9f822cd AS build
WORKDIR /build

# The bootstrap tests use curl to download checkpoints and Python to verify
# their shard indexes against a local test server.
RUN apt-get update && apt-get upgrade -y \
    && apt-get install -y --no-install-recommends ca-certificates curl git libssl-dev pkg-config python3 \
    && rm -rf /var/lib/apt/lists/*

ADD --checksum=sha256:9f12ed4c49936e09b48bf862b595cde2fe64fcbd9d74dfacac6131ca824c8d5f \
    https://github.com/EmbarkStudios/cargo-deny/releases/download/0.20.2/cargo-deny-0.20.2-x86_64-unknown-linux-musl.tar.gz \
    /tmp/cargo-deny.tgz
RUN mkdir -p /opt/modelrelay-ci \
    && tar -xzf /tmp/cargo-deny.tgz -C /opt/modelrelay-ci --strip-components=1 \
      cargo-deny-0.20.2-x86_64-unknown-linux-musl/cargo-deny \
    && rm /tmp/cargo-deny.tgz

COPY Cargo.toml Cargo.lock rust-toolchain.toml deny.toml ./
COPY .cargo/ .cargo/
COPY crates/ crates/
COPY docs/ docs/

# Quality checks and release compilation share one exact source snapshot and
# one node-local compiler cache. A failed check prevents /out from existing,
# so neither production target can be published without the complete gate.
# Audit the resolved workspace graph with every feature. Cargo.lock also retains
# disabled SQLx drivers (rust-lang/cargo#10801). Vulnerabilities still fail the
# build; unmaintained notices remain warnings, matching the prior audit policy.
RUN --mount=type=cache,id=modelrelay-cargo-registry,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=modelrelay-cargo-target,target=/build/target,sharing=locked \
    CARGO_INCREMENTAL=0 CARGO_PROFILE_TEST_DEBUG=0 cargo fmt --check \
    && CARGO_INCREMENTAL=0 CARGO_PROFILE_TEST_DEBUG=0 \
      cargo clippy --locked --workspace --exclude modelrelay-desktop --all-targets --all-features -- -D warnings \
    && CARGO_INCREMENTAL=0 CARGO_PROFILE_TEST_DEBUG=0 \
      cargo test --locked --workspace --exclude modelrelay-desktop \
    && /opt/modelrelay-ci/cargo-deny --all-features --locked check advisories --warn unmaintained \
    && /opt/modelrelay-ci/cargo-deny --all-features --locked check licenses bans sources \
    && cargo build --locked --release \
      -p modelrelay-server -p modelrelay-worker -p modelrelay-cloud \
    && install -d /out \
    && install -m 0755 target/release/modelrelay-server /out/modelrelay-server \
    && install -m 0755 target/release/modelrelay-worker /out/modelrelay-worker \
    && install -m 0755 target/release/modelrelay-cloud /out/modelrelay-cloud \
    && install -m 0755 target/release/reprovision-server-keys /out/reprovision-server-keys

FROM build AS verified
COPY --from=model /checks/model.passed /checks/model.passed
RUN test -f /checks/model.passed \
    && test -x /out/modelrelay-server \
    && test -x /out/modelrelay-worker \
    && test -x /out/modelrelay-cloud \
    && test -x /out/reprovision-server-keys

FROM debian:bookworm-slim@sha256:734a72b3d6142a71993b4bc580ca01d8ca687f77a2c422d96a961d3376b179bc AS cloud
WORKDIR /app
RUN apt-get update && apt-get upgrade -y \
    && apt-get install -y --no-install-recommends ca-certificates libssl3 \
    && rm -rf /var/lib/apt/lists/*
COPY --from=verified /out/modelrelay-cloud /usr/local/bin/modelrelay-cloud
COPY --from=verified /out/reprovision-server-keys /usr/local/bin/reprovision-server-keys
COPY --from=verified /build/crates/modelrelay-cloud/templates/ /app/templates/
EXPOSE 8000
CMD ["modelrelay-cloud"]

FROM debian:bookworm-slim@sha256:734a72b3d6142a71993b4bc580ca01d8ca687f77a2c422d96a961d3376b179bc AS server
RUN apt-get update && apt-get upgrade -y \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY --from=verified /out/modelrelay-server /usr/local/bin/modelrelay-server
COPY --from=verified /out/modelrelay-worker /usr/local/bin/modelrelay-worker
EXPOSE 8080
CMD ["modelrelay-server"]
