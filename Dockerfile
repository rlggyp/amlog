FROM rust:slim AS builder
WORKDIR /app

RUN apt-get update && apt-get install -y pkg-config libssl-dev && rm -rf /var/lib/apt/lists/*

COPY Cargo.toml Cargo.lock ./
COPY src/ ./src/
COPY web/ ./web/

RUN cargo build --release

FROM gcr.io/distroless/cc-debian13
WORKDIR /app

COPY --from=builder /app/target/release/amlog /usr/local/bin/amlog

EXPOSE 12000
ENTRYPOINT ["/usr/local/bin/amlog"]
