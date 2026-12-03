FROM rust:1.89-bookworm AS builder
WORKDIR /app
RUN apt-get update && apt-get install -y --no-install-recommends build-essential clang libclang-dev cmake pkg-config libsqlite3-dev && rm -rf /var/lib/apt/lists/*
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --locked --release

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates libsqlite3-0 && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY --from=builder /app/target/release/tg-filestreambot /usr/local/bin/tg-filestreambot
RUN mkdir -p /app/data && chown -R 10001:10001 /app
USER 10001:10001
ENV HOST=0.0.0.0 PORT=8080 SESSION_FILE=/app/data/bot.session INDEX_FILE=/app/data/files.json
EXPOSE 8080
ENTRYPOINT ["tg-filestreambot"]
