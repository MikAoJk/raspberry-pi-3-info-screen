FROM rust:1.100-bookworm AS build

WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY static ./static
COPY test-data ./test-data
RUN cargo build --release --locked

FROM debian:bookworm-slim

RUN apt-get update \
    && apt-get install --yes --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists \
    && useradd --uid 10001 --user-group --no-create-home dashboard

WORKDIR /app
COPY --from=build /app/target/release/infoscreeen /usr/local/bin/infoscreeen
COPY static ./static
COPY test-data ./test-data
RUN mkdir -p data static/slideshow \
    && chown dashboard:dashboard data static/slideshow \
    && chmod 700 data

ENV DEV_MODE=true
USER dashboard
EXPOSE 8080
CMD ["infoscreeen"]
