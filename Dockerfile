FROM rust:1.88-bookworm AS builder

RUN apt-get update && apt-get install -y --no-install-recommends cmake && rm -rf /var/lib/apt/lists/*

WORKDIR /build

# --locked, as CI builds: a Cargo.lock that doesn't match Cargo.toml (a
# Cargo.toml edit deployed from the working tree, say) fails the build
# rather than build with dependency versions nothing has tested.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo "fn main() {}" > src/main.rs && cargo build --release --locked && rm -rf src

COPY src/ src/
RUN touch src/main.rs && cargo build --release --locked

FROM debian:bookworm-slim

# Runs as its own user, not root. It may still bind ports below 1024 (an
# httpListen on :80, say): the binary carries that one capability. The
# config directory and tlsDir must be its own (deploy.sh and
# docker-create.sh see to it, as the image's user says).
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates libcap2-bin \
    && groupadd --system --gid 10001 stouter \
    && useradd --system --uid 10001 --gid 10001 --home-dir /srv/stouter --no-create-home stouter \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /build/target/release/stouter /usr/local/bin/stouter
RUN setcap cap_net_bind_service=+ep /usr/local/bin/stouter

WORKDIR /srv/stouter

USER 10001:10001

ENTRYPOINT ["stouter"]
