# syntax=docker/dockerfile:1
FROM rust:1-slim-bookworm@sha256:2775a09d208ff0d7c1f50490c45b62db929e87ba1dcbc3f2132ac71a704bcdd3 AS builder
WORKDIR /build
RUN apt-get update && apt-get install -y pkg-config libssl-dev perl make && rm -rf /var/lib/apt/lists/*
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY xtask ./xtask
COPY agents ./agents
COPY packages ./packages
# Optional build args for dev environments to speed up compilation
# Example: docker build --build-arg LTO=false --build-arg CODEGEN_UNITS=16 .
ARG LTO=true
ARG CODEGEN_UNITS=1
# Build identity for /api/version and the system_info tool. The build context
# has no .git, so these are passed in instead of being discovered; build.rs
# falls back to "unknown" when they are not set.
# Example: docker build --build-arg FREECO_GIT_SHA=$(git rev-parse HEAD) .
ARG FREECO_GIT_SHA=""
ARG FREECO_GIT_BRANCH=""
ARG FREECO_BUILD_DATE=""
ENV CARGO_PROFILE_RELEASE_LTO=${LTO} \
    CARGO_PROFILE_RELEASE_CODEGEN_UNITS=${CODEGEN_UNITS} \
    FREECO_GIT_SHA=${FREECO_GIT_SHA} \
    FREECO_GIT_BRANCH=${FREECO_GIT_BRANCH} \
    FREECO_BUILD_DATE=${FREECO_BUILD_DATE}
RUN cargo build --release --bin freeco-ai

# The runtime image is plain Debian, not the Rust image: the daemon needs no
# compiler at run time, and the Rust image brought the kernel headers and the
# C toolchain along (about 400 of the 478 HIGH/CRITICAL findings that stopped
# the v1.0.0 release scan). apt-get upgrade pulls Debian security fixes for
# the packages the base image ships with.
FROM debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e
RUN apt-get update && apt-get upgrade -y && apt-get install -y --no-install-recommends \
    ca-certificates \
    python3 \
    python3-pip \
    python3-venv \
    nodejs \
    npm \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /build/target/release/freeco-ai /usr/local/bin/
COPY --from=builder /build/agents /opt/freeco-ai/agents
# Licence and notices travel with every copy of the software (LICENSE.md 5.1,
# and the MIT/Apache notices for the OpenFang-derived portions).
COPY LICENSE.md LICENSE-MIT LICENSE-APACHE THIRD_PARTY_NOTICES.md /usr/share/doc/freeco-ai/
EXPOSE 4200
VOLUME /data
ENV FREECO_AI_HOME=/data
ENTRYPOINT ["freeco-ai"]
CMD ["start"]
