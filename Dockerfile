# syntax=docker/dockerfile:1
FROM rust:1.100.0-bookworm AS build
WORKDIR /src
ENV CARGO_NET_RETRY=5
# Cache fetched crates in a normal image layer so registry cache exporters can
# restore them on a fresh hosted runner; the application is compiled once.
COPY Cargo.toml Cargo.lock ./
RUN mkdir -p src \
    && printf 'fn main() {}\n' > src/main.rs \
    && cargo fetch --locked \
    && rm -rf src
COPY . .
RUN cargo build --locked --release --bin package-hub \
    && install -Dm755 target/release/package-hub /out/package-hub

FROM debian:bookworm-slim AS runtime
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --system --gid 10001 package-hub \
    && useradd --system --uid 10001 --gid 10001 --no-create-home --shell /usr/sbin/nologin package-hub \
    && install -d -o 10001 -g 10001 -m 0750 /data \
    && install -d -m 0755 /etc/package-hub
COPY --from=build /out/package-hub /usr/local/bin/package-hub
USER 10001:10001
ENV PACKAGE_HUB_CONFIG=/etc/package-hub/config.json
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/package-hub"]
