# syntax=docker/dockerfile:1

# 1) Dashboard static export (Next.js).
FROM node:22-slim AS client-build
WORKDIR /app
COPY package.json package-lock.json ./
COPY omniwatch-client/package.json ./omniwatch-client/
RUN npm ci --no-audit --no-fund
COPY omniwatch-client/ ./omniwatch-client/
ARG NEXT_PUBLIC_API_BASE=""
ENV NEXT_PUBLIC_API_BASE=$NEXT_PUBLIC_API_BASE
RUN npm run build --workspace omniwatch-client

# 2) Rust API server.
FROM rust:1.100-slim-bookworm AS server-build
WORKDIR /app/server
RUN apt-get update && apt-get install -y --no-install-recommends \
      build-essential pkg-config ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY omniwatch-server/Cargo.toml omniwatch-server/Cargo.lock ./
# Compile dependencies first with a stub crate so source edits don't rebuild them.
RUN mkdir -p src/bin \
    && printf 'pub fn create_app() {}\n' > src/lib.rs \
    && printf 'fn main() {}\n' > src/main.rs \
    && cargo build --release --locked \
    && rm -rf src
COPY omniwatch-server/src ./src
RUN touch src/lib.rs src/main.rs \
    && rm -f target/release/omniwatch-server target/release/deps/libomniwatch_server* target/release/deps/omniwatch_server* \
    && cargo build --release --locked --bin omniwatch-server

# 3) Minimal runtime.
FROM debian:bookworm-slim AS runtime
WORKDIR /app/server
RUN apt-get update && apt-get install -y --no-install-recommends \
      ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --create-home --uid 10001 omniwatch
ENV OMNIWATCH_ENV=production \
    PORT=7860 \
    HISTORY_DB_PATH=/app/server/data/omniwatch.db
COPY --from=server-build /app/server/target/release/omniwatch-server /usr/local/bin/omniwatch-server
COPY --from=client-build /app/omniwatch-client/out /app/client/out
RUN mkdir -p /app/server/data && chown -R omniwatch:omniwatch /app
USER omniwatch
EXPOSE 7860
HEALTHCHECK --interval=30s --timeout=10s --start-period=120s --retries=3 \
  CMD curl -fsS "http://127.0.0.1:${PORT}/api/health" >/dev/null || exit 1
CMD ["omniwatch-server"]
