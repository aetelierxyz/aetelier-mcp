FROM rust:1.99-bookworm AS builder
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo build --release --locked -p aetelier-mcp && strip target/release/aetelier-mcp

FROM debian:bookworm-slim
ARG TARGETARCH
LABEL org.opencontainers.image.source="https://github.com/aetelierxyz/aetelier-mcp" \
      org.opencontainers.image.title="aetelier-mcp" \
      org.opencontainers.image.description="aetelier-mcp: Model Context Protocol server for Aetelier — A Quant Research Infrastructure for Agents — over Streamable HTTP" \
      org.opencontainers.image.licenses="Apache-2.0" \
      aetelier.component="aetelier-mcp" \
      aetelier.role="control-plane" \
      aetelier.domain="mcp" \
      aetelier.arch="${TARGETARCH}" \
      aetelier.lifecycle="canonical"
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --system --uid 10001 --no-create-home --shell /usr/sbin/nologin mcp
COPY --from=builder /build/target/release/aetelier-mcp /usr/local/bin/aetelier-mcp
USER mcp
ENV AETELIER_MCP_LISTEN=0.0.0.0:8330
EXPOSE 8330
CMD ["aetelier-mcp", "serve"]
