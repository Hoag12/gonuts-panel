# syntax=docker/dockerfile:1
FROM rust:1.100.1-alpine AS build
RUN apk add --no-cache musl-dev gcc
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY app/Cargo.toml app/Cargo.toml
RUN mkdir -p app/src \
    && printf 'fn main() {}\n' > app/src/main.rs \
    && cargo build --release --bin gonuts-panel \
    && rm -rf app/src
COPY app ./app
RUN cargo build --release --bin gonuts-panel

FROM alpine:3.22
RUN adduser -D -u 1000 gonuts \
    && apk add --no-cache ca-certificates tzdata \
    && mkdir -p /data && chown gonuts:gonuts /data
COPY --from=build /src/target/release/gonuts-panel /usr/local/bin/gonuts-panel
USER gonuts
VOLUME ["/data"]
EXPOSE 10000
ENTRYPOINT ["gonuts-panel"]
