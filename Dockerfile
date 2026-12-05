# syntax=docker/dockerfile:1

FROM rust:1.99.1-slim-bookworm AS builder

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        build-essential pkg-config ca-certificates git \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src
COPY . .
RUN cargo build --release --locked -p localwayback-cli

FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates curl ffmpeg git gosu passwd poppler-utils tzdata \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 localwayback \
    && useradd --uid 10001 --gid localwayback --home-dir /app \
        --shell /usr/sbin/nologin localwayback \
    && mkdir -p /app/data \
    && chown localwayback:localwayback /app/data

COPY --from=builder /src/target/release/localwayback /usr/local/bin/localwayback
COPY docker/entrypoint.sh /usr/local/bin/docker-entrypoint.sh
RUN chmod 0755 /usr/local/bin/docker-entrypoint.sh

WORKDIR /app
VOLUME ["/app/data"]
EXPOSE 8420

ENTRYPOINT ["/usr/local/bin/docker-entrypoint.sh"]
CMD ["localwayback", "serve"]
