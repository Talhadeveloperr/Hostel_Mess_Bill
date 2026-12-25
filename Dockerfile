# ---------------------------
# Build stage
# ---------------------------
FROM rust:1-bookworm AS build
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY main.rs messbill.rs pdf.rs r2.rs ./
COPY assets ./assets
RUN cargo build --release --locked

# ---------------------------
# Runtime image
# ---------------------------
FROM debian:bookworm-slim

# curl: used by the container healthcheck
RUN apt-get update && apt-get install -y --no-install-recommends curl \
    && rm -rf /var/lib/apt/lists/*

COPY --from=build /app/target/release/bill /usr/local/bin/bill

RUN useradd --create-home appuser \
    && mkdir /state && chown appuser /state
USER appuser

# data.json is NOT baked into the image; compose mounts ./data at /data
# (the API_TOKEN secret comes from .env via docker-compose)
# /state holds the SQLite database (requests + bill versions): a writable volume, see docker-compose.yml
ENV DATA_FILE=/data/data.json DATABASE_FILE=/state/bill.db PORT=3000

EXPOSE 3000

CMD ["bill"]
