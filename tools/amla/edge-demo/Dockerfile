FROM rust:1.88-bookworm AS build
WORKDIR /build
COPY Cargo.toml ./
COPY edge-demo/Cargo.lock ./Cargo.lock
COPY src ./src
RUN cargo test --release --locked && cargo build --release --locked

FROM debian:bookworm-slim
COPY --from=build /build/target/release/amla /usr/local/bin/amla
COPY edge-demo/run-demo.sh /usr/local/bin/run-demo
RUN chmod 0555 /usr/local/bin/run-demo
WORKDIR /out
ENTRYPOINT ["/usr/local/bin/run-demo"]
