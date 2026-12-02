FROM rust:1.93 AS base
RUN cargo install --locked cargo-chef sccache
ENV RUSTC_WRAPPER=/usr/local/cargo/bin/sccache
WORKDIR /app

FROM base AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM base AS builder
COPY --from=planner /app/recipe.json recipe.json
ARG RUSTFLAGS
ENV RUSTFLAGS=${RUSTFLAGS}
RUN cargo chef cook --release --recipe-path recipe.json
COPY . .
RUN cargo build --release

FROM debian:trixie-slim AS runtime
LABEL org.opencontainers.image.source=https://github.com/k-words45/ch-smart-proxy

COPY --from=builder /app/target/release/ch-smart-proxy /usr/local/bin/
ENTRYPOINT ["/usr/local/bin/ch-smart-proxy"]
