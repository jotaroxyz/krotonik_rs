FROM rust:1.100.1-trixie AS build

RUN apt-get update \
    && apt-get install -y --no-install-recommends cmake \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY src/ src/
RUN cargo build --release --locked --bin krotonik

FROM debian:trixie-slim

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates ffmpeg python3-venv \
    && rm -rf /var/lib/apt/lists/* \
    && python3 -m venv /opt/yt-dlp \
    && /opt/yt-dlp/bin/pip install --no-cache-dir 'yt-dlp[pin,pin-deno]==2026.11.23' \
    && useradd --create-home --uid 10001 --user-group krotonik

COPY --from=build /build/target/release/krotonik /usr/local/bin/krotonik
ENV HOME=/home/krotonik
ENV PATH="/opt/yt-dlp/bin:${PATH}"
WORKDIR /home/krotonik
USER krotonik

RUN ffmpeg -version \
    && yt-dlp --version \
    && deno --version \
    && python -c 'import yt_dlp_ejs'
RUN output="$(krotonik 2>&1)"; status=$?; \
    printf '%s\n' "$output" \
    && [ "$status" -eq 1 ] \
    && printf '%s\n' "$output" | grep -qF 'Missing required environment variable: DISCORD_TOKEN'

STOPSIGNAL SIGINT
ENTRYPOINT ["/usr/local/bin/krotonik"]
