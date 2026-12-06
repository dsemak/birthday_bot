#!/bin/sh
# Operator alert for a failed Birthday Bot v2 unit. Called by
# birthday-bot-alert@.service as
#
#   notify-operator.sh <failed-unit>
#
# Install as /usr/local/libexec/birthday_bot/notify-operator.sh (root, 0755).
# The channel is configured in /etc/birthday_bot/alert.env (root, 0600):
#
#   ALERT_WEBHOOK_URL=https://ntfy.example.org/bb-alerts   # HTTPS POST, text body
#   ALERT_EMAIL=ops@example.org                            # via sendmail -t
#   ALERT_REPEAT_SECONDS=3600   # at most one alert per unit per period
#   ALERT_JOURNAL_LINES=0       # journal lines of the unit in the message
#   ALERT_WEBHOOK_MAX_TIME=15   # seconds per webhook attempt (2 retries)
#   ALERT_ALLOW_HTTP=1          # allow a plain http:// webhook (default: https only)
#   ALERT_DRY_RUN=1             # print the message instead of sending it
#
# The alert counts as delivered if any channel succeeds. Never uses the bot
# token: it must work when the bot or Telegram is down. Keep
# ALERT_JOURNAL_LINES=0: log lines carry chat_id/user_id.
#
# Exit status: 0 delivered or throttled, 1 nothing delivered, 2 usage error.

set -u

PROG=birthday_bot-alert

log() {
    # $1: syslog priority, $2: message. `logger` is absent in tests/containers.
    if command -v logger >/dev/null 2>&1; then
        logger -p "daemon.$1" -t "$PROG" -- "$2" 2>/dev/null || true
    fi
    printf '%s: %s\n' "$PROG" "$2" >&2
}

if [ "$#" -ne 1 ]; then
    log err "usage: notify-operator.sh <failed-unit>"
    exit 2
fi
UNIT=$1
# Used in a file name and on command lines: unit-name characters only.
case $UNIT in
    '' | *[!A-Za-z0-9@._:-]*)
        log err "invalid unit name"
        exit 2
        ;;
esac

REPEAT=${ALERT_REPEAT_SECONDS:-3600}
LINES=${ALERT_JOURNAL_LINES:-0}
MAX_TIME=${ALERT_WEBHOOK_MAX_TIME:-15}
case $REPEAT in '' | *[!0-9]*) REPEAT=3600 ;; esac
case $LINES in '' | *[!0-9]*) LINES=0 ;; esac
case $MAX_TIME in '' | 0 | *[!0-9]*) MAX_TIME=15 ;; esac
if [ "${ALERT_ALLOW_HTTP:-0}" = 1 ]; then
    PROTO='=https,http'
else
    PROTO='=https'
fi

STATE=${STATE_DIRECTORY:-/var/lib/birthday_bot-alert}
STAMP="$STATE/$UNIT.last"
NOW=$(date -u +%s)
HOST=$(hostname 2>/dev/null || echo unknown-host)

# ------------------------------------------------------------ throttling
if [ -r "$STAMP" ]; then
    LAST=$(head -n 1 "$STAMP" 2>/dev/null)
    case $LAST in '' | *[!0-9]*) LAST=0 ;; esac
    if [ $((NOW - LAST)) -lt "$REPEAT" ]; then
        log crit "$UNIT failed on $HOST (alert throttled, last sent $((NOW - LAST)) s ago)"
        exit 0
    fi
fi

# --------------------------------------------------------------- message
SUBJECT="birthday_bot: $UNIT failed on $HOST"
build_body() {
    printf 'Unit:  %s\nHost:  %s\nTime:  %s\n\n' "$UNIT" "$HOST" "$(date -u '+%Y-%m-%dT%H:%M:%SZ')"
    if command -v systemctl >/dev/null 2>&1; then
        systemctl show "$UNIT" --no-pager \
            -p ActiveState -p SubState -p Result -p ExecMainStatus -p NRestarts 2>/dev/null
        printf '\n'
    fi
    if command -v journalctl >/dev/null 2>&1 && [ "$LINES" -gt 0 ]; then
        printf 'Last %s journal lines:\n' "$LINES"
        journalctl -u "$UNIT" -n "$LINES" -o short-iso --no-pager 2>/dev/null
        printf '\n'
    fi
}
BODY=$(build_body)

log crit "$SUBJECT"

# -------------------------------------------------------------- delivery
DELIVERED=0
CONFIGURED=0

if [ "${ALERT_DRY_RUN:-0}" = 1 ]; then
    printf 'Subject: %s\n\n%s\n' "$SUBJECT" "$BODY"
    CONFIGURED=1
    DELIVERED=1
else
    if [ -n "${ALERT_EMAIL:-}" ]; then
        CONFIGURED=1
        SENDMAIL=$(command -v sendmail 2>/dev/null || echo /usr/sbin/sendmail)
        if printf 'To: %s\nSubject: %s\nContent-Type: text/plain; charset=utf-8\n\n%s\n' \
            "$ALERT_EMAIL" "$SUBJECT" "$BODY" | "$SENDMAIL" -t; then
            DELIVERED=1
        else
            log err "e-mail delivery failed"
        fi
    fi
    if [ -n "${ALERT_WEBHOOK_URL:-}" ]; then
        CONFIGURED=1
        # --retry-max-time bounds the whole delivery below the unit's
        # TimeoutStartSec.
        if printf '%s\n' "$BODY" | curl --silent --show-error --fail \
            --connect-timeout 5 --max-time "$MAX_TIME" \
            --retry 2 --retry-max-time $((MAX_TIME * 2)) --proto "$PROTO" \
            -H "Title: $SUBJECT" -H 'Content-Type: text/plain; charset=utf-8' \
            --data-binary @- "$ALERT_WEBHOOK_URL" >/dev/null; then
            DELIVERED=1
        else
            log err "webhook delivery failed"
        fi
    fi
fi

if [ "$CONFIGURED" -eq 0 ]; then
    log crit "no alert channel configured (ALERT_WEBHOOK_URL / ALERT_EMAIL in /etc/birthday_bot/alert.env)"
    exit 1
fi
if [ "$DELIVERED" -eq 0 ]; then
    exit 1
fi

# A failure here only means the next alert is not throttled.
if mkdir -p "$STATE" 2>/dev/null; then
    printf '%s\n' "$NOW" >"$STAMP.tmp" 2>/dev/null && mv -f "$STAMP.tmp" "$STAMP" 2>/dev/null
fi
exit 0
