# Deployment of Birthday Bot v2

| File | Purpose |
|---|---|
| `Dockerfile`, `Dockerfile.dockerignore` | distroless image, uid 65532, volume `/var/lib/birthday_bot`, `HEALTHCHECK` |
| `docker-compose.yml` | service with a named volume, token as a secret file, read-only root, logs to the host journal |
| `systemd/birthday-bot.service` | native service with a sandbox; token via `LoadCredential=` |
| `systemd/birthday-bot-healthcheck.{service,timer}` | external health check every 5 min; a failure alerts the operator |
| `systemd/birthday-bot-healthcheck.service.d/docker.conf.example` | the same check for the Docker variant |
| `systemd/birthday-bot-alert@.service`, `scripts/notify-operator.sh`, `alert.env.example` | operator alert by webhook or e-mail, never through Telegram |
| `systemd/journald-birthday-bot.conf` | 30-day journal retention (logs carry chat and user ids) |
| `systemd/birthday-bot.sysusers.conf` | the `birthday_bot` system user |

## Native (systemd)

From the repository root, after `cargo build --release`:

```sh
install -m 0644 deploy/systemd/birthday-bot.sysusers.conf /usr/lib/sysusers.d/birthday-bot.conf
systemd-sysusers
install -m 0755 target/release/birthday_bot /usr/local/bin/birthday_bot
install -d -m 0750 -g birthday_bot /etc/birthday_bot
install -m 0640 -g birthday_bot config.example.toml /etc/birthday_bot/config.toml  # edit maintainers
install -m 0600 /dev/null /etc/birthday_bot/bot_token                          # token, first line
install -m 0600 deploy/alert.env.example /etc/birthday_bot/alert.env             # set a channel
install -D -m 0755 deploy/scripts/notify-operator.sh /usr/local/libexec/birthday_bot/notify-operator.sh
install -m 0644 deploy/systemd/birthday-bot.service deploy/systemd/birthday-bot-healthcheck.service \
    deploy/systemd/birthday-bot-healthcheck.timer deploy/systemd/birthday-bot-alert@.service \
    /etc/systemd/system/
install -D -m 0644 deploy/systemd/journald-birthday-bot.conf /etc/systemd/journald.conf.d/birthday-bot.conf
systemctl restart systemd-journald && systemctl daemon-reload
# create or migrate the database (a non-empty one is snapshotted first)
systemd-run --uid=birthday_bot --gid=birthday_bot -p UMask=0077 \
    -p StateDirectory=birthday_bot -p StateDirectoryMode=0700 \
    --wait --pipe /usr/local/bin/birthday_bot --config /etc/birthday_bot/config.toml migrate
systemctl enable --now birthday-bot.service birthday-bot-healthcheck.timer
```

Exit codes 2 (usage) and 5 (database missing or not migrated) are not
restarted: run `migrate` or fix the command line.

## Docker

```sh
docker compose -f deploy/docker-compose.yml build
docker compose -f deploy/docker-compose.yml run --rm bot migrate
docker compose -f deploy/docker-compose.yml up -d
```

Host preparation is in the header of `docker-compose.yml`. Docker's
`HEALTHCHECK` only marks the container unhealthy, so also install the systemd
timer with the docker drop-in. Pin both base images by digest before a
release.

## Testing alerts

`ALERT_DRY_RUN=1 /usr/local/libexec/birthday_bot/notify-operator.sh test.service`
prints the message instead of sending it. Keep `ALERT_JOURNAL_LINES=0`: log
lines carry chat and user ids, which must not leave the host.
