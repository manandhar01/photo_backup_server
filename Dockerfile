# How to use it: "Docker" in docs/running.md.

# This image is for rustup and the C compiler; its own Rust isn't used. The same Debian as below, so
# that the program finds the libraries it was linked to.
FROM rust:slim-trixie AS build
RUN apt-get update \
    && apt-get install -y --no-install-recommends git libssl-dev pkg-config \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /build
# The Rust version this file names.
COPY rust-toolchain.toml .
RUN rustup toolchain install
COPY . .
ENV SQLX_OFFLINE=true
# The cache keeps compiled crates between builds, so the program is copied out in the same step.
# `touch`: Cargo compares dates, and an older version of a file would look already built.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/build/target \
    touch build.rs src/main.rs \
    && cargo build --release --locked \
    && cp target/release/photo_backup_server /usr/local/bin/

# ffmpeg and ffprobe in one file each. Debian 13 has 7.1, which can't put iPhone photos (tiled HEIC)
# together; that needs 8.1. Pinned, so to get a newer one change the version and the digest.
FROM mwader/static-ffmpeg:9.1-1@sha256:52d9dd0ea1d6521e6205634f27bb187860b1c5a4bb8f7f1279aded27184ae138 AS ffmpeg

FROM debian:trixie-slim
# Debian 13 has pg_dump 17, which refuses a PostgreSQL 18 server, so it comes from PostgreSQL's own
# packages. For a newer server, change PG_MAJOR.
ARG PG_MAJOR=18
ADD --chmod=644 --checksum=sha256:0144068502a1eddd2a0280ede10ef607d1ec592ce819940991203941564e8e76 \
    https://www.postgresql.org/media/keys/ACCC4CF8.asc /etc/apt/keyrings/postgresql.asc
# curl is for the health check.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && echo "deb [signed-by=/etc/apt/keyrings/postgresql.asc] https://apt.postgresql.org/pub/repos/apt trixie-pgdg main" \
        > /etc/apt/sources.list.d/postgresql.list \
    && apt-get update \
    && apt-get install -y --no-install-recommends \
        curl libssl3t64 "postgresql-client-${PG_MAJOR}" \
    && rm -rf /var/lib/apt/lists/*
# The programs themselves, before Debian's wrapper scripts in /usr/bin.
ENV PATH=/usr/lib/postgresql/${PG_MAJOR}/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
COPY --from=ffmpeg /ffmpeg /ffprobe /usr/local/bin/
COPY --from=build /usr/local/bin/photo_backup_server /usr/local/bin/
WORKDIR /app
# Any other user works too: `user` in compose.yml, or `docker run --user`.
USER 1000:1000
EXPOSE 3000
# Not through a shell, so that the server itself gets the signal to stop.
ENTRYPOINT ["photo_backup_server"]
