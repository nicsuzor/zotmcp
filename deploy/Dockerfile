# syntax=docker/dockerfile:1

FROM rust:1-bookworm AS builder

WORKDIR /usr/src/zotmcp

COPY Cargo.toml Cargo.lock ./
COPY src ./src

RUN cargo build --release --locked \
 && strip target/release/zotmcp

FROM gcr.io/distroless/cc-debian12:nonroot

USER 65532:65532

COPY --from=builder /usr/src/zotmcp/target/release/zotmcp /usr/local/bin/zotmcp

EXPOSE 8024

ENTRYPOINT ["/usr/local/bin/zotmcp"]
CMD ["serve", "--transport", "http"]
