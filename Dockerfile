# ---------------------------
# Build stage
# ---------------------------
FROM rust:1-bookworm AS build
WORKDIR /app
COPY Cargo.toml Cargo.lock main.rs ./
RUN cargo build --release --locked

# ---------------------------
# Runtime image
# ---------------------------
FROM debian:bookworm-slim

# curl: used by the container healthcheck
RUN apt-get update && apt-get install -y --no-install-recommends curl \
    && rm -rf /var/lib/apt/lists/*

COPY --from=build /app/target/release/bill /usr/local/bin/bill

RUN useradd --create-home appuser
USER appuser

# data.json is NOT baked into the image; compose mounts ./data at /data
ENV DATA_FILE=/data/data.json PORT=3000

EXPOSE 3000

CMD ["bill"]
