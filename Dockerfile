FROM rust:1.100-slim-bookworm AS builder

WORKDIR /src

# Compila primeiro as dependências para aproveitar o cache de camadas.
COPY Cargo.toml Cargo.lock ./
RUN mkdir -p src \
    && echo 'fn main() {}' > src/main.rs \
    && cargo build --release \
    && rm -rf src

COPY src ./src
# Garante que o Cargo recompile o binário real (o COPY pode preservar
# mtime antigo em relação ao build dummy das dependências).
RUN touch src/main.rs && cargo build --release

FROM gcr.io/distroless/cc-debian12

WORKDIR /app

COPY --from=builder /src/target/release/local-opds-server /app/local-opds-server
COPY web ./web

ENV PORT=8081
ENV LIBRARY_PATH=/books
ENV SCAN_INTERVAL_SECONDS=5

EXPOSE 8081
USER 1000:1000

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
  CMD ["/app/local-opds-server", "--healthcheck"]

ENTRYPOINT ["/app/local-opds-server"]
