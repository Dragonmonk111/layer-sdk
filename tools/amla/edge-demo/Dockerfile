FROM rust:1.88-bookworm AS build
WORKDIR /build
COPY Cargo.toml ./
COPY edge-demo/Cargo.lock ./Cargo.lock
COPY src ./src
RUN cargo test --release --locked && cargo build --release --locked

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends age && rm -rf /var/lib/apt/lists/*
COPY --from=build /build/target/release/amla /usr/local/bin/amla
COPY edge-demo/run-demo.sh /usr/local/bin/run-demo
COPY edge-demo/backup-evidence.sh /usr/local/bin/backup-evidence
COPY edge-demo/verify-restore.sh /usr/local/bin/verify-restore
RUN chmod 0555 /usr/local/bin/run-demo /usr/local/bin/backup-evidence /usr/local/bin/verify-restore
WORKDIR /out
ENTRYPOINT ["/usr/local/bin/run-demo"]
