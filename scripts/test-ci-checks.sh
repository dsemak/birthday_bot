#!/usr/bin/env bash
# Self-test of the CI guard scripts: each must reject a known violation and
# accept the allowed form.
#
# Usage: scripts/test-ci-checks.sh
# Exit codes: 0 — all cases passed, 1 — at least one case failed.

set -uo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

passed=0
failed=0

# expect <name> <expected exit code> <command...>
expect() {
    local name="$1" want="$2"
    shift 2
    local got=0
    "$@" >"$work/out.txt" 2>&1 || got=$?
    if [ "$got" -eq "$want" ]; then
        passed=$((passed + 1))
        echo "ok   $name"
    else
        failed=$((failed + 1))
        echo "FAIL $name: exit $got, expected $want" >&2
        sed 's/^/     | /' "$work/out.txt" >&2
    fi
}

# new_crate <name>: creates an empty crate root with src/ and prints its path.
new_crate() {
    local dir="$work/$1"
    mkdir -p "$dir/src/telegram"
    printf '%s\n' "$dir"
}

pii() { "$here/check-pii-logging.sh" "$@"; }
forbidden() { "$here/check-forbidden-patterns.sh" "$@"; }
webhooks() { "$here/check-no-webhooks.sh" "$@"; }

# --- check-pii-logging.sh ---------------------------------------------------

write_pii_case() {
    local name="$1" body="$2" dir
    dir="$(new_crate "$name")"
    printf '%s\n' "fn f() {" "$body" "}" >"$dir/src/lib.rs"
    printf '%s\n' "$dir/src"
}

expect "pii_debug_placeholder_rejected" 1 \
    pii "$(write_pii_case p1 '    tracing::info!("added {:?}", birthday);')"
expect "pii_named_debug_placeholder_rejected" 1 \
    pii "$(write_pii_case p2 '    warn!("bad input {msg:?}");')"
expect "pii_pretty_debug_placeholder_rejected" 1 \
    pii "$(write_pii_case p3 '    error!("state {:#?}", update);')"
expect "pii_debug_sigil_field_rejected" 1 \
    pii "$(write_pii_case p4 '    debug!(?msg, "incoming");')"
expect "pii_debug_sigil_assignment_rejected" 1 \
    pii "$(write_pii_case p5 '    info!(chat_id = id, person = ?birthday, "added");')"
expect "pii_multiline_call_rejected" 1 \
    pii "$(write_pii_case p6 '    tracing::info!(
        chat_id = id,
        ?update,
        "event"
    );')"
expect "pii_span_debug_field_rejected" 1 \
    pii "$(write_pii_case p7 '    let _s = tracing::info_span!("handle", ?update);')"
expect "pii_explicit_fields_accepted" 0 \
    pii "$(write_pii_case p8 '    info!(event = "delivery_sent", chat_id = id, count = n, "sent");
    let r = parse(x)?;
    let q = if a { b } else { c };')"
expect "pii_display_and_question_mark_in_text_accepted" 0 \
    pii "$(write_pii_case p9 '    warn!(error_code = %code, "why? retry {} later", n);
    info!("literal {{:?}} is escaped");')"
expect "pii_ok_marker_with_reason_accepted" 0 \
    pii "$(write_pii_case p10 '    // pii-ok: ApiErrorKind is a fieldless enum
    warn!(kind = ?kind, "telegram error");')"
expect "pii_ok_marker_without_reason_rejected" 1 \
    pii "$(write_pii_case p11 '    warn!(kind = ?kind, "telegram error"); // pii-ok:')"
expect "pii_debug_in_comment_ignored" 0 \
    pii "$(write_pii_case p12 '    // info!("{:?}", update);
    /* debug!(?msg); */')"
expect "pii_ok_marker_of_previous_call_does_not_cover_next" 1 \
    pii "$(write_pii_case p13 '    warn!(kind = ?kind, "x"); // pii-ok: fieldless enum
    info!(?update, "event");')"
expect "pii_ok_marker_inside_multiline_call_accepted" 0 \
    pii "$(write_pii_case p14 '    warn!(
        kind = ?kind, // pii-ok: fieldless enum
        "telegram error"
    );')"
expect "pii_eprintln_debug_rejected" 1 \
    pii "$(write_pii_case p15 '    eprintln!("{:?}", update);')"
expect "pii_println_debug_rejected" 1 \
    pii "$(write_pii_case p16 '    println!("report {report:#?}");')"
expect "pii_eprintln_display_accepted" 0 \
    pii "$(write_pii_case p17 '    eprintln!("birthday_bot: {err}");')"
expect "pii_debug_wrapper_rejected" 1 \
    pii "$(write_pii_case p18 '    info!(b = debug(x), "event");')"
expect "pii_tracing_field_debug_wrapper_rejected" 1 \
    pii "$(write_pii_case p19 '    info!(b = tracing::field::debug(&x), "event");')"
expect "pii_instrument_without_skip_rejected" 1 \
    pii "$(write_pii_case p20 '}
#[tracing::instrument]
fn h(update: Update) {')"
expect "pii_instrument_with_args_without_skip_rejected" 1 \
    pii "$(write_pii_case p21 '}
#[instrument(level = "debug", fields(chat_id = id))]
fn h(update: Update) {')"
expect "pii_instrument_with_skip_all_accepted" 0 \
    pii "$(write_pii_case p22 '}
#[tracing::instrument(skip_all, fields(chat_id = id))]
fn h(update: Update) {}
#[instrument(skip(update))]
fn g(update: Update) {')"
expect "pii_instrument_with_ok_marker_accepted" 0 \
    pii "$(write_pii_case p23 '}
// pii-ok: arguments are ids only
#[instrument]
fn h(chat_id: i64) {')"
expect "pii_missing_target_is_usage_error" 2 \
    pii "$work/does-not-exist"

# --- check-forbidden-patterns.sh --------------------------------------------

dir="$(new_crate f1)"
printf '%s\n' 'fn ok(chat: &Chat) -> bool { chat.is_chat() }' >"$dir/src/auth.rs"
expect "is_chat_helper_rejected" 1 forbidden "$dir"

dir="$(new_crate f2)"
printf '%s\n' 'fn is_chatty() {}' 'fn kind(k: ChatKind) { match k { ChatKind::Private => {} } }' >"$dir/src/auth.rs"
expect "similar_identifiers_accepted" 0 forbidden "$dir"

dir="$(new_crate f3)"
printf '%s\n' 'async fn reply(bot: Bot) { bot.send_message(chat, text).await; }' >"$dir/src/handlers.rs"
expect "send_message_outside_builder_rejected" 1 forbidden "$dir"

dir="$(new_crate f4)"
printf '%s\n' 'async fn edit(bot: Bot) { bot.edit_message_text(c, m, t).await; }' >"$dir/src/handlers.rs"
expect "edit_message_text_outside_builder_rejected" 1 forbidden "$dir"

dir="$(new_crate f5)"
printf '%s\n' 'async fn send_text(&self) { self.bot.send_message(chat, html).await; }' >"$dir/src/telegram/api.rs"
printf '%s\n' 'async fn reply(api: &dyn TelegramApi) { api.send_text(chat, html).await; }' >"$dir/src/handlers.rs"
expect "send_message_in_builder_accepted" 0 forbidden "$dir"

dir="$(new_crate f6)"
printf '%s\n' '#![allow(dead_code)]' >"$dir/src/lib.rs"
expect "global_allow_dead_code_rejected" 1 forbidden "$dir"

dir="$(new_crate f7)"
printf '%s\n' '#![allow(clippy::unwrap_used, clippy::panic)]' >"$dir/src/lib.rs"
expect "module_allow_unwrap_rejected" 1 forbidden "$dir"

dir="$(new_crate f8)"
printf '%s\n' '#[cfg(test)]' '#[allow(clippy::unwrap_used)]' 'mod tests {}' >"$dir/src/lib.rs"
expect "item_level_allow_in_tests_accepted" 0 forbidden "$dir"

# forbidden_case <name> <file under src/> <line...>: one-file crate, prints its root.
forbidden_case() {
    local name="$1" file="$2" dir
    shift 2
    dir="$(new_crate "$name")"
    mkdir -p "$(dirname "$dir/src/$file")"
    printf '%s\n' "$@" >"$dir/src/$file"
    printf '%s\n' "$dir"
}

expect "allow_unused_group_rejected" 1 \
    forbidden "$(forbidden_case a1 lib.rs '#![allow(unused)]')"
expect "allow_warnings_rejected" 1 \
    forbidden "$(forbidden_case a2 lib.rs '#![allow(warnings)]')"
expect "expect_dead_code_rejected" 1 \
    forbidden "$(forbidden_case a3 lib.rs '#![expect(dead_code)]')"
expect "allow_clippy_restriction_rejected" 1 \
    forbidden "$(forbidden_case a4 lib.rs '#![allow(clippy::restriction)]')"
expect "cfg_attr_allow_panic_rejected" 1 \
    forbidden "$(forbidden_case a5 lib.rs '#![cfg_attr(not(test), allow(clippy::panic))]')"
expect "multiline_allow_dead_code_rejected" 1 \
    forbidden "$(forbidden_case a6 lib.rs '#![allow(' '    dead_code,' ')]')"
expect "item_allow_dead_code_on_module_rejected" 1 \
    forbidden "$(forbidden_case a7 lib.rs '#[allow(dead_code)]' 'mod m {}')"
expect "item_allow_unwrap_in_production_rejected" 1 \
    forbidden "$(forbidden_case a8 lib.rs '#[allow(clippy::unwrap_used)]' 'pub fn f() {}')"
expect "item_expect_with_reason_rejected" 1 \
    forbidden "$(forbidden_case a9 lib.rs '#[expect(clippy::expect_used, reason = "x")]' 'pub fn f() {}')"
expect "allow_inside_cfg_test_module_accepted" 0 \
    forbidden "$(forbidden_case a10 lib.rs '#[allow(clippy::unwrap_used)]' '#[cfg(test)]' 'mod tests {' '    #[allow(dead_code)]' '    fn helper() {}' '}')"
expect "unrelated_allow_accepted" 0 \
    forbidden "$(forbidden_case a11 lib.rs '#[allow(clippy::too_many_arguments)]' 'pub fn f() {}' '// #![allow(dead_code)]')"
expect "allow_after_cfg_test_module_rejected" 1 \
    forbidden "$(forbidden_case a12 lib.rs '#[cfg(test)]' 'mod tests {}' '#[allow(dead_code)]' 'fn f() {}')"

expect "send_document_via_requester_import_rejected" 1 \
    forbidden "$(forbidden_case r1 handlers.rs 'use teloxide::prelude::*;' 'async fn f(bot: Bot) { bot.send_document(c, d).await; }')"
expect "grouped_requester_import_rejected" 1 \
    forbidden "$(forbidden_case r2 handlers.rs 'use teloxide::{requests::Requester, types::ChatId};')"
expect "payloads_import_rejected" 1 \
    forbidden "$(forbidden_case r3 handlers.rs 'use teloxide::payloads::SendDocumentSetters;')"
expect "edit_message_caption_rejected" 1 \
    forbidden "$(forbidden_case r4 handlers.rs 'async fn f(bot: Bot) { bot.edit_message_caption(c, m).await; }')"
expect "send_photo_with_caption_rejected" 1 \
    forbidden "$(forbidden_case r5 services/files.rs 'async fn f(bot: Bot) { bot.send_photo(c, p).caption(user_text).await; }')"
expect "parse_mode_outside_telegram_rejected" 1 \
    forbidden "$(forbidden_case r6 handlers.rs 'fn f(r: R) { r.parse_mode(ParseMode::Html); }')"
expect "answer_callback_query_rejected" 1 \
    forbidden "$(forbidden_case r7 handlers.rs 'async fn f(bot: Bot) { bot.answer_callback_query(id).await; }')"
expect "raw_methods_in_comments_and_strings_accepted" 0 \
    forbidden "$(forbidden_case r8 handlers.rs '/// call send_message only via builder' '// bot.edit_message_caption(c, m)' 'const S: &str = "send_photo is_chat";')"
expect "trait_methods_outside_telegram_accepted" 0 \
    forbidden "$(forbidden_case r9 handlers.rs 'use teloxide::types::ChatId;' 'async fn f(api: &dyn TelegramApi) { api.send_text(c, h).await; api.send_document(c, d).await; }')"
expect "raw_requester_inside_telegram_accepted" 0 \
    forbidden "$(forbidden_case r10 telegram/api.rs 'use teloxide::prelude::*;' 'async fn send_document(&self) { self.bot.send_document(c, d).caption(t).parse_mode(ParseMode::Html).await; }')"

expect "forbidden_patterns_missing_src_is_usage_error" 2 forbidden "$work/does-not-exist"

# --- check-no-webhooks.sh ---------------------------------------------------

printf '%s\n' 'teloxide v0.17.0' 'teloxide feature "webhooks-axum"' 'teloxide feature "webhooks"' >"$work/tree-bad.txt"
expect "webhooks_feature_rejected" 1 webhooks "$work/tree-bad.txt"

printf '%s\n' 'teloxide v0.17.0' 'teloxide feature "sqlite-storage-rustls"' >"$work/tree-storage.txt"
expect "teloxide_sqlite_storage_feature_rejected" 1 webhooks "$work/tree-storage.txt"

printf '%s\n' 'teloxide v0.17.0' 'teloxide feature "redis-storage"' >"$work/tree-redis.txt"
expect "teloxide_redis_storage_feature_rejected" 1 webhooks "$work/tree-redis.txt"

printf '%s\n' 'teloxide v0.17.0' 'teloxide feature "macros"' 'teloxide feature "throttle"' >"$work/tree-good.txt"
expect "long_polling_only_accepted" 0 webhooks "$work/tree-good.txt"

expect "missing_tree_file_is_usage_error" 2 webhooks "$work/does-not-exist"

echo "test-ci-checks: $passed passed, $failed failed"
[ "$failed" -eq 0 ]
