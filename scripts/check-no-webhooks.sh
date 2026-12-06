#!/usr/bin/env bash
# Long polling only: fails if the resolved feature graph enables teloxide's
# `webhooks` feature (an HTTP server) or its storage features (a second
# database stack).
#
# Usage: scripts/check-no-webhooks.sh [FEATURE_TREE_FILE]
#   Without an argument runs `cargo tree -e features` itself; with a file
#   argument checks a saved tree (used by scripts/test-ci-checks.sh).
# Exit codes: 0 — clean, 1 — forbidden feature found, 2 — usage error.

set -euo pipefail

if [ "$#" -gt 1 ]; then
    echo "usage: $0 [FEATURE_TREE_FILE]" >&2
    exit 2
fi

if [ "$#" -eq 1 ]; then
    if [ ! -f "$1" ]; then
        echo "check-no-webhooks: no such file: $1" >&2
        exit 2
    fi
    tree="$(cat "$1")"
else
    tree="$(cargo tree --locked --all-features --target all --edges features --prefix none)"
fi

hits="$(printf '%s\n' "$tree" | grep -E 'feature "(webhooks|(sqlite|redis|postgres)-storage)[-"]' | sort -u || true)"
if [ -n "$hits" ]; then
    echo "check-no-webhooks: webhook or storage support is enabled in the dependency graph:" >&2
    printf '%s\n' "$hits" >&2
    exit 1
fi
echo "check-no-webhooks: ok"
