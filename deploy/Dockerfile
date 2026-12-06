# Birthday Bot v2 container image. Build from the repository root:
#
#   docker build -f deploy/Dockerfile -t birthday_bot:2.0.0 .
#
# Before a release, pin both base images by digest. The Rust version is the
# MSRV from Cargo.toml.

# ----------------------------------------------------------------- build
FROM rust:1.92-bookworm AS build

WORKDIR /src

# Only what the release binary needs; migrations are embedded at build time.
COPY Cargo.toml Cargo.lock README.md ./
COPY src ./src
COPY migrations ./migrations

# The binary is copied out of the cache mounts, which only speed up rebuilds.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked --bin birthday_bot \
    && install -D -m 0755 target/release/birthday_bot /out/usr/local/bin/birthday_bot

# Volume directory owned by the runtime user (65532) with mode 0700; an empty
# named volume inherits owner and mode on first use.
RUN install -d -m 0700 -o 65532 -g 65532 /out/var/lib/birthday_bot \
    && install -d -m 0700 -o 65532 -g 65532 /out/var/lib/birthday_bot/backups \
    && install -d -m 0755 /out/etc/birthday_bot

# --------------------------------------------------------------- runtime
# No shell or package manager; TLS roots and time zones are compiled into
# the binary.
FROM gcr.io/distroless/cc-debian12:nonroot AS runtime

LABEL org.opencontainers.image.title="birthday_bot" \
      org.opencontainers.image.description="Telegram bot that reminds chats about birthdays (v2)" \
      org.opencontainers.image.version="2.0.0" \
      org.opencontainers.image.licenses="MIT"

COPY --from=build --chown=0:0 /out/usr/local/bin/birthday_bot /usr/local/bin/birthday_bot
COPY --from=build /out/var/lib/birthday_bot /var/lib/birthday_bot
COPY --from=build /out/etc/birthday_bot /etc/birthday_bot

USER 65532:65532

# Database and snapshots; never bake data into the image.
VOLUME ["/var/lib/birthday_bot"]

# The bot shuts down gracefully on SIGTERM within 8 s, under the 15 s
# `stop_grace_period` of compose.
STOPSIGNAL SIGTERM

# Healthy when the last tick is at most 3 min and the last backup 26 h old.
# Docker only marks the container unhealthy; alerts come from the external
# loop (deploy/systemd/birthday-bot-healthcheck.*).
HEALTHCHECK --interval=60s --timeout=10s --start-period=3m --retries=3 \
    CMD ["/usr/local/bin/birthday_bot", "--config", "/etc/birthday_bot/config.toml", "healthcheck"]

# Exec form, so the binary receives SIGTERM. `--config` is global, so
# `docker compose run --rm bot migrate` works as is.
ENTRYPOINT ["/usr/local/bin/birthday_bot", "--config", "/etc/birthday_bot/config.toml"]
CMD ["run"]
