//! Service events of chats: `my_chat_member`, `chat_member` and the group →
//! supergroup migration.
//!
//! These updates skip every quota: dropping one would leave the chat in a
//! stale state. The functions take [`Deps`] rather than a context so the
//! scheduler can reuse [`migrate_chat_ids`]. Logs carry only ids and codes.

use chrono::{DateTime, NaiveDate, Utc};
use chrono_tz::Tz;
use teloxide::types::{ChatId, ChatMemberKind, ChatMemberUpdated, Message};

use super::flows::onboarding;
use super::Deps;
use crate::auth::actor::chat_kind;
use crate::auth::ChatKind;
use crate::error::AppError;
use crate::storage::chats::{ChatStatus, MigrateOutcome};
use crate::storage::{ChatRepository, Storage, Transaction};
use crate::telegram::ChatGoneReason;

/// Handles `my_chat_member`: the bot's own status changed in a chat.
///
/// A departed bot stops an `active` chat; a returning bot resumes it
/// without catch-up for the time away. A group gets a row and the
/// onboarding when the bot is added. The chat's role cache is always reset.
///
/// # Errors
///
/// A storage error; nothing is written in that case.
pub async fn bot_status_changed<S: Storage>(
    deps: &Deps<S>,
    update: &ChatMemberUpdated,
) -> Result<(), AppError> {
    let chat_id = update.chat.id;
    let kind = chat_kind(&update.chat);
    if kind == ChatKind::Channel {
        tracing::debug!(event = "channel_ignored", update_kind = "my_chat_member");
        return Ok(());
    }
    deps.roles.invalidate_chat(chat_id);
    let now = deps.clock.now_utc();
    let new_status = &update.new_chat_member.kind;
    if new_status.is_present() {
        handle_bot_present(deps, update, kind, now).await
    } else {
        let reason = removal_reason(kind, new_status);
        handle_bot_gone(deps, chat_id, reason, now).await
    }
}

/// Reason stored in `chats.status_reason` when the bot is gone.
fn removal_reason(kind: ChatKind, status: &ChatMemberKind) -> ChatGoneReason {
    match (kind, status) {
        (ChatKind::Private, _) => ChatGoneReason::Blocked,
        (_, ChatMemberKind::Banned(_)) => ChatGoneReason::Kicked,
        _ => ChatGoneReason::Left,
    }
}

async fn handle_bot_gone<S: Storage>(
    deps: &Deps<S>,
    chat_id: ChatId,
    reason: ChatGoneReason,
    now: DateTime<Utc>,
) -> Result<(), AppError> {
    let mut tx = deps.db.begin().await.map_err(AppError::from_storage)?;
    let Some(chat) = tx
        .get_chat(chat_id.0)
        .await
        .map_err(AppError::from_storage)?
    else {
        // No row: nothing to stop, and no row is created.
        tracing::debug!(event = "bot_removed_without_row", chat_id = chat_id.0);
        return Ok(());
    };
    if chat.status != ChatStatus::Active {
        tracing::debug!(
            event = "bot_removed_ignored",
            chat_id = chat_id.0,
            status = chat.status.as_str()
        );
        return Ok(());
    }
    tx.set_chat_status(
        chat_id.0,
        ChatStatus::BotRemoved,
        Some(reason.as_str()),
        None,
        now,
    )
    .await
    .map_err(AppError::from_storage)?;
    Transaction::commit(tx)
        .await
        .map_err(AppError::from_storage)?;
    tracing::info!(
        event = "chat_bot_removed",
        chat_id = chat_id.0,
        reason = reason.as_str(),
        "bot removed from chat, reminders stopped"
    );
    Ok(())
}

async fn handle_bot_present<S: Storage>(
    deps: &Deps<S>,
    update: &ChatMemberUpdated,
    kind: ChatKind,
    now: DateTime<Utc>,
) -> Result<(), AppError> {
    let chat_id = update.chat.id;
    let mut tx = deps.db.begin().await.map_err(AppError::from_storage)?;
    match tx
        .get_chat(chat_id.0)
        .await
        .map_err(AppError::from_storage)?
    {
        None => {
            if !matches!(kind, ChatKind::Group | ChatKind::Supergroup) {
                return Ok(());
            }
            // The row first, so the greeting uses the stored chat language.
            tx.ensure_chat(
                chat_id.0,
                kind.into(),
                update.from.language_code.as_deref(),
                &deps.chat_defaults,
                now,
            )
            .await
            .map_err(AppError::from_storage)?;
            let lang = tx
                .get_chat(chat_id.0)
                .await
                .map_err(AppError::from_storage)?
                .map_or(deps.chat_defaults.language, |row| row.language);
            Transaction::commit(tx)
                .await
                .map_err(AppError::from_storage)?;
            tracing::info!(
                event = "chat_bot_added",
                chat_id = chat_id.0,
                "bot added to chat"
            );
            // Only a real addition is greeted; a rights change of a bot that
            // was already in the group (e.g. after `/forget`) is not.
            if !update.old_chat_member.kind.is_present() {
                onboarding::send_onboarding(deps, chat_id, lang).await;
            }
        }
        Some(chat) if chat.status == ChatStatus::BotRemoved => {
            let resume = compute_resume_date(chat.timezone, chat.notify_minute, now);
            tx.set_chat_status(chat_id.0, ChatStatus::Active, None, Some(resume), now)
                .await
                .map_err(AppError::from_storage)?;
            Transaction::commit(tx)
                .await
                .map_err(AppError::from_storage)?;
            tracing::info!(
                event = "chat_bot_restored",
                chat_id = chat_id.0,
                "bot is back in chat, reminders resumed"
            );
            if matches!(kind, ChatKind::Group | ChatKind::Supergroup) {
                onboarding::send_onboarding(deps, chat_id, chat.language).await;
            }
        }
        Some(chat) => {
            // Active: a rights change (the cache is already reset).
            // Migrated: the old id of a supergroup, nothing to do.
            tracing::debug!(
                event = "bot_status_unchanged",
                chat_id = chat_id.0,
                status = chat.status.as_str()
            );
        }
    }
    Ok(())
}

/// Handles `chat_member` (sent only while the bot is an administrator):
/// forgets the cached role of that user.
pub fn user_status_changed<S: Storage>(deps: &Deps<S>, update: &ChatMemberUpdated) {
    let chat_id = update.chat.id;
    if chat_kind(&update.chat) == ChatKind::Channel {
        tracing::debug!(event = "channel_ignored", update_kind = "chat_member");
        return;
    }
    deps.roles
        .invalidate(chat_id, update.new_chat_member.user.id);
    tracing::debug!(event = "role_invalidated", chat_id = chat_id.0);
}

/// Handles a migration service message; `None` for any other message.
///
/// # Errors
///
/// See [`migrate_chat_ids`].
pub async fn migrate<S: Storage>(
    deps: &Deps<S>,
    message: &Message,
) -> Result<Option<MigrateOutcome>, AppError> {
    let ids = match (message.migrate_to_chat_id(), message.migrate_from_chat_id()) {
        (Some(new), _) => Some((message.chat.id, *new)),
        (None, Some(old)) => Some((*old, message.chat.id)),
        (None, None) => None,
    };
    match ids {
        Some((old, new)) => migrate_chat_ids(deps, old, new).await.map(Some),
        None => Ok(None),
    }
}

/// Moves chat `old` to `new` and resets the role cache of both ids. Both
/// service messages arrive, so a repeated call is a no-op.
///
/// # Errors
///
/// A storage error; the transaction is rolled back and nothing moves.
pub async fn migrate_chat_ids<S: Storage>(
    deps: &Deps<S>,
    old: ChatId,
    new: ChatId,
) -> Result<MigrateOutcome, AppError> {
    let now = deps.clock.now_utc();
    let mut tx = deps.db.begin().await.map_err(AppError::from_storage)?;
    let outcome = tx
        .migrate_chat(old.0, new.0, now)
        .await
        .map_err(AppError::from_storage)?;
    Transaction::commit(tx)
        .await
        .map_err(AppError::from_storage)?;
    deps.roles.invalidate_chat(old);
    deps.roles.invalidate_chat(new);
    match outcome {
        MigrateOutcome::Migrated { target, birthdays } => tracing::info!(
            event = "chat_migrated",
            old_chat_id = old.0,
            new_chat_id = new.0,
            target = target.as_str(),
            birthdays,
            "chat moved to supergroup"
        ),
        MigrateOutcome::AlreadyMigrated { .. } => tracing::debug!(
            event = "chat_migrate_repeated",
            old_chat_id = old.0,
            new_chat_id = new.0
        ),
        MigrateOutcome::SourceMissing | MigrateOutcome::SameChat => tracing::debug!(
            event = "chat_migrate_noop",
            old_chat_id = old.0,
            new_chat_id = new.0
        ),
    }
    Ok(outcome)
}

/// `last_processed_date` of a chat that resumes at `now`: `today − 1` if
/// today's slot is still ahead, otherwise `today`, so the days away are
/// never sent. Uses the scheduler's slot rule.
fn compute_resume_date(tz: Tz, notify_minute: u16, now: DateTime<Utc>) -> NaiveDate {
    crate::schedule::resume_last_processed(now, tz, notify_minute)
}

#[cfg(test)]
mod tests {
    use chrono::{Duration, TimeZone};
    use teloxide::types::{ChatId, Update, UserId};

    use super::*;
    use crate::auth::Role;
    use crate::handlers::testkit::{self, Harness};
    use crate::storage::chats::{Chat, ChatDefaults, ChatKind as StoredKind, MigrateTarget};
    use crate::telegram::fake::Method;
    use crate::telegram::MemberStatus;

    const GROUP: i64 = -100;
    const SUPERGROUP: i64 = -1_001_000_000_100;
    const ADMIN: u64 = 42;

    fn basic_group(id: i64) -> serde_json::Value {
        let mut chat = testkit::fixture(testdata!("handlers/group_chat.json"));
        chat["id"] = id.into();
        chat
    }

    fn member(user: serde_json::Value, status: &str) -> serde_json::Value {
        let mut member = match status {
            "kicked" => testkit::fixture(testdata!("handlers/chat_member_kicked.json")),
            "administrator" => {
                testkit::fixture(testdata!("handlers/chat_member_administrator.json"))
            }
            _ => testkit::fixture(testdata!("handlers/chat_member.json")),
        };
        member["user"] = user;
        member["status"] = status.into();
        member
    }

    /// Body of a `my_chat_member` / `chat_member` update sent by [`ADMIN`].
    fn member_updated_json(
        chat: serde_json::Value,
        subject: serde_json::Value,
        old: &str,
        new: &str,
    ) -> serde_json::Value {
        let mut updated = testkit::fixture(testdata!("handlers/chat_member_updated.json"));
        updated["chat"] = chat;
        updated["from"] = testkit::user_lang(ADMIN, "en");
        updated["old_chat_member"] = member(subject.clone(), old);
        updated["new_chat_member"] = member(subject, new);
        updated
    }

    fn member_update(
        chat: serde_json::Value,
        subject: serde_json::Value,
        old: &str,
        new: &str,
    ) -> ChatMemberUpdated {
        serde_json::from_value(member_updated_json(chat, subject, old, new)).unwrap()
    }

    fn bot_update(chat: serde_json::Value, old: &str, new: &str) -> ChatMemberUpdated {
        member_update(chat, testkit::bot_user(), old, new)
    }

    fn migration_message(chat: serde_json::Value, field: &str, other: i64) -> Message {
        let mut json = testkit::message_json(1, chat, testkit::user(ADMIN));
        json[field] = other.into();
        serde_json::from_str(&json.to_string()).unwrap()
    }

    async fn chat(h: &Harness, id: i64) -> Option<Chat> {
        let mut conn = h.deps.db.session().await.unwrap();
        conn.get_chat(id).await.unwrap()
    }

    async fn ensure(h: &Harness, id: i64, kind: StoredKind) {
        let mut tx = h.deps.db.begin().await.unwrap();
        tx.ensure_chat(id, kind, None, &ChatDefaults::default(), testkit::now())
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }

    async fn configure(h: &Harness, id: i64, enabled: bool, tz: Tz, minute: u16) {
        let mut tx = h.deps.db.begin().await.unwrap();
        let at = testkit::now() + Duration::minutes(1);
        tx.set_chat_notifications_enabled(id, enabled, at)
            .await
            .unwrap();
        tx.set_chat_timezone(id, tz, at).await.unwrap();
        tx.set_chat_notify_minute(id, minute, at).await.unwrap();
        tx.commit().await.unwrap();
    }

    async fn add_birthday(h: &Harness, id: i64) {
        let mut tx = h.deps.db.pool().begin().await.unwrap();
        sqlx::query(
            "INSERT INTO birthdays (chat_id, name, name_key, day, month, source, date_set_at, \
             created_at, updated_at) VALUES (?, 'Qwzxv', 'qwzxv', 1, 2, 'input', 0, 0, 0)",
        )
        .bind(id)
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    async fn birthdays_of(h: &Harness, id: i64) -> i64 {
        let mut conn = h.deps.db.pool().acquire().await.unwrap();
        sqlx::query_scalar("SELECT COUNT(*) FROM birthdays WHERE chat_id = ?")
            .bind(id)
            .fetch_one(&mut *conn)
            .await
            .unwrap()
    }

    async fn active_enabled(h: &Harness) -> Vec<i64> {
        let mut conn = h.deps.db.session().await.unwrap();
        conn.list_active_enabled_chats(None, 100)
            .await
            .unwrap()
            .into_iter()
            .map(|chat| chat.chat_id)
            .collect()
    }

    fn day(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    // ----- my_chat_member -----

    #[tokio::test]
    async fn kicked_marks_chat_bot_removed_and_stops_reminders() {
        let h = Harness::new().await;
        ensure(&h, SUPERGROUP, StoredKind::Supergroup).await;
        configure(&h, SUPERGROUP, true, chrono_tz::Europe::Moscow, 600).await;
        assert_eq!(active_enabled(&h).await, vec![SUPERGROUP]);

        bot_status_changed(
            &h.deps,
            &bot_update(testkit::group(SUPERGROUP), "member", "kicked"),
        )
        .await
        .unwrap();

        let row = chat(&h, SUPERGROUP).await.unwrap();
        assert_eq!(row.status, ChatStatus::BotRemoved);
        assert_eq!(row.status_reason.as_deref(), Some("kicked"));
        assert_eq!(row.status_changed_at, Some(testkit::now().timestamp()));
        // The flag is kept for a later return; the scheduler skips the chat.
        assert_eq!(row.notifications_enabled, Some(true));
        assert!(active_enabled(&h).await.is_empty());
        assert!(h.fake.calls().is_empty());
    }

    #[tokio::test]
    async fn left_and_private_block_reasons() {
        let h = Harness::new().await;
        ensure(&h, GROUP, StoredKind::Group).await;
        ensure(&h, 7, StoredKind::Private).await;
        bot_status_changed(&h.deps, &bot_update(basic_group(GROUP), "member", "left"))
            .await
            .unwrap();
        bot_status_changed(
            &h.deps,
            &bot_update(testkit::private(7), "member", "kicked"),
        )
        .await
        .unwrap();
        assert_eq!(
            chat(&h, GROUP).await.unwrap().status_reason.as_deref(),
            Some("left")
        );
        let private = chat(&h, 7).await.unwrap();
        assert_eq!(private.status, ChatStatus::BotRemoved);
        assert_eq!(private.status_reason.as_deref(), Some("blocked"));
    }

    #[tokio::test]
    async fn removal_of_chat_without_row_creates_nothing() {
        let h = Harness::new().await;
        bot_status_changed(
            &h.deps,
            &bot_update(testkit::group(SUPERGROUP), "member", "kicked"),
        )
        .await
        .unwrap();
        assert!(chat(&h, SUPERGROUP).await.is_none());
    }

    #[tokio::test]
    async fn channel_update_creates_no_row_and_no_requests() {
        let h = Harness::new().await;
        for (old, new) in [("left", "administrator"), ("administrator", "left")] {
            bot_status_changed(&h.deps, &bot_update(testkit::channel(-1001), old, new))
                .await
                .unwrap();
        }
        user_status_changed(
            &h.deps,
            &member_update(testkit::channel(-1001), testkit::user(5), "left", "member"),
        );
        assert!(chat(&h, -1001).await.is_none());
        assert!(h.fake.calls().is_empty());
    }

    #[tokio::test]
    async fn bot_added_to_group_creates_row_and_sends_onboarding() {
        let h = Harness::new().await;
        bot_status_changed(
            &h.deps,
            &bot_update(testkit::group(SUPERGROUP), "left", "member"),
        )
        .await
        .unwrap();
        let row = chat(&h, SUPERGROUP).await.unwrap();
        assert_eq!(row.kind, StoredKind::Supergroup);
        assert_eq!(row.status, ChatStatus::Active);
        assert_eq!(row.notifications_enabled, None);
        assert_eq!(row.language, crate::i18n::Lang::En);
        bot_status_changed(
            &h.deps,
            &bot_update(testkit::group(SUPERGROUP), "member", "administrator"),
        )
        .await
        .unwrap();
        assert_eq!(chat(&h, SUPERGROUP).await.unwrap(), row);
        let sent = h.fake.sent();
        assert_eq!(sent.len(), 1, "{:?}", h.fake.calls());
        assert_eq!(
            sent[0].text,
            onboarding::onboarding_text(crate::i18n::Lang::En).plain_text()
        );
        assert_eq!(sent[0].options.reply_to, None);
        assert_eq!(
            sent[0].options.markup,
            crate::telegram::api::Markup::Inline(onboarding::onboarding_keyboard(
                crate::i18n::Lang::En
            ))
        );
        assert_eq!(h.fake.calls().len(), 1);
    }

    #[tokio::test]
    async fn rights_change_after_forget_gets_no_onboarding() {
        let h = Harness::new().await;
        // No row (e.g. removed by `/forget`); the bot stays and is promoted.
        bot_status_changed(
            &h.deps,
            &bot_update(testkit::group(SUPERGROUP), "member", "administrator"),
        )
        .await
        .unwrap();
        let row = chat(&h, SUPERGROUP).await.unwrap();
        assert_eq!(row.status, ChatStatus::Active);
        assert!(h.fake.sent().is_empty(), "{:?}", h.fake.calls());
    }

    #[tokio::test]
    async fn bot_unblocked_in_private_chat_without_row_creates_nothing() {
        let h = Harness::new().await;
        bot_status_changed(
            &h.deps,
            &bot_update(testkit::private(7), "kicked", "member"),
        )
        .await
        .unwrap();
        assert!(chat(&h, 7).await.is_none());
    }

    #[tokio::test]
    async fn return_restores_active_with_previous_flag_before_slot() {
        let h = Harness::new().await;
        ensure(&h, SUPERGROUP, StoredKind::Supergroup).await;
        // 12:00 UTC = 15:00 Moscow; slot at 18:00 local has not come yet.
        configure(&h, SUPERGROUP, true, chrono_tz::Europe::Moscow, 18 * 60).await;
        let kicked = bot_update(testkit::group(SUPERGROUP), "member", "kicked");
        bot_status_changed(&h.deps, &kicked).await.unwrap();
        h.clock.advance(std::time::Duration::from_secs(7 * 86_400));

        bot_status_changed(
            &h.deps,
            &bot_update(testkit::group(SUPERGROUP), "kicked", "member"),
        )
        .await
        .unwrap();

        let row = chat(&h, SUPERGROUP).await.unwrap();
        assert_eq!(row.status, ChatStatus::Active);
        assert_eq!(row.status_reason, None);
        assert_eq!(row.notifications_enabled, Some(true));
        assert_eq!(row.last_processed_date, Some(day(2026, 1, 7)));
        assert_eq!(active_enabled(&h).await, vec![SUPERGROUP]);
        let sent = h.fake.sent_to(ChatId(SUPERGROUP));
        assert_eq!(sent.len(), 1);
        assert_eq!(
            sent[0].text,
            onboarding::onboarding_text(row.language).plain_text()
        );
    }

    #[tokio::test]
    async fn failed_onboarding_keeps_the_row_and_logs_code_only() {
        let h = Harness::new().await;
        h.fake.fail_next(
            crate::telegram::fake::Method::SendText,
            None,
            crate::telegram::errors::ApiError::transient("network"),
            1,
        );
        let (capture, _guard) = testkit::capture_logs(crate::logging::LogFormat::Text);
        bot_status_changed(
            &h.deps,
            &bot_update(testkit::group(SUPERGROUP), "left", "member"),
        )
        .await
        .unwrap();
        assert!(chat(&h, SUPERGROUP).await.is_some());
        let logs = capture.contents();
        assert!(logs.contains("onboarding_failed"), "{logs}");
        assert!(!logs.contains("/add"), "{logs}");
    }

    #[tokio::test]
    async fn private_chat_and_rights_change_get_no_onboarding() {
        let h = Harness::new().await;
        ensure(&h, SUPERGROUP, StoredKind::Supergroup).await;
        bot_status_changed(
            &h.deps,
            &bot_update(testkit::group(SUPERGROUP), "member", "administrator"),
        )
        .await
        .unwrap();
        ensure(&h, 7, StoredKind::Private).await;
        bot_status_changed(
            &h.deps,
            &bot_update(testkit::private(7), "member", "kicked"),
        )
        .await
        .unwrap();
        bot_status_changed(
            &h.deps,
            &bot_update(testkit::private(7), "kicked", "member"),
        )
        .await
        .unwrap();
        assert!(h.fake.sent().is_empty(), "{:?}", h.fake.calls());
    }

    #[tokio::test]
    async fn return_after_slot_skips_today_and_days_away() {
        let h = Harness::new().await;
        ensure(&h, GROUP, StoredKind::Group).await;
        // Slot 10:00 Moscow = 07:00 UTC, already passed at 12:00 UTC.
        configure(&h, GROUP, false, chrono_tz::Europe::Moscow, 600).await;
        bot_status_changed(&h.deps, &bot_update(basic_group(GROUP), "member", "left"))
            .await
            .unwrap();
        h.clock.advance(std::time::Duration::from_secs(3 * 86_400));
        bot_status_changed(
            &h.deps,
            &bot_update(basic_group(GROUP), "left", "administrator"),
        )
        .await
        .unwrap();
        let row = chat(&h, GROUP).await.unwrap();
        assert_eq!(row.status, ChatStatus::Active);
        assert_eq!(row.notifications_enabled, Some(false));
        assert_eq!(row.last_processed_date, Some(day(2026, 1, 4)));
    }

    #[tokio::test]
    async fn my_chat_member_resets_chat_role_cache() {
        let h = Harness::new().await;
        let chat_id = ChatId(SUPERGROUP);
        h.cache_role(chat_id, UserId(1), MemberStatus::Administrator)
            .await;
        h.cache_role(chat_id, UserId(2), MemberStatus::Member).await;
        h.cache_role(ChatId(-5), UserId(1), MemberStatus::Administrator)
            .await;
        bot_status_changed(
            &h.deps,
            &bot_update(testkit::group(SUPERGROUP), "member", "administrator"),
        )
        .await
        .unwrap();
        assert_eq!(h.deps.roles.get(chat_id, UserId(1)), None);
        assert_eq!(h.deps.roles.get(chat_id, UserId(2)), None);
        assert_eq!(h.deps.roles.get(ChatId(-5), UserId(1)), Some(Role::Admin));
    }

    #[tokio::test]
    async fn removal_does_not_touch_migrated_chat() {
        let h = Harness::new().await;
        ensure(&h, GROUP, StoredKind::Group).await;
        migrate_chat_ids(&h.deps, ChatId(GROUP), ChatId(SUPERGROUP))
            .await
            .unwrap();
        // Telegram reports the old group as left after the upgrade.
        bot_status_changed(&h.deps, &bot_update(basic_group(GROUP), "member", "left"))
            .await
            .unwrap();
        bot_status_changed(&h.deps, &bot_update(basic_group(GROUP), "left", "member"))
            .await
            .unwrap();
        let old = chat(&h, GROUP).await.unwrap();
        assert_eq!(old.status, ChatStatus::Migrated);
        assert_eq!(old.migrated_to, Some(SUPERGROUP));
    }

    // ----- chat_member -----

    #[tokio::test]
    async fn chat_member_resets_role_of_that_user_only() {
        let h = Harness::new().await;
        let chat_id = ChatId(SUPERGROUP);
        h.cache_role(chat_id, UserId(5), MemberStatus::Administrator)
            .await;
        h.cache_role(chat_id, UserId(6), MemberStatus::Administrator)
            .await;
        h.fake.clear_records();
        user_status_changed(
            &h.deps,
            &member_update(
                testkit::group(SUPERGROUP),
                testkit::user(5),
                "administrator",
                "member",
            ),
        );
        assert_eq!(h.deps.roles.get(chat_id, UserId(5)), None);
        assert_eq!(h.deps.roles.get(chat_id, UserId(6)), Some(Role::Admin));
        assert!(chat(&h, SUPERGROUP).await.is_none());
        assert!(h.fake.calls().is_empty());
    }

    // ----- migration -----

    #[tokio::test]
    async fn migrate_to_message_moves_chat_and_repeat_is_noop() {
        let h = Harness::new().await;
        ensure(&h, GROUP, StoredKind::Group).await;
        configure(&h, GROUP, true, chrono_tz::Asia::Vladivostok, 540).await;
        add_birthday(&h, GROUP).await;
        add_birthday(&h, GROUP).await;
        h.cache_role(ChatId(GROUP), UserId(5), MemberStatus::Administrator)
            .await;
        h.cache_role(ChatId(SUPERGROUP), UserId(5), MemberStatus::Member)
            .await;

        h.fake.clear_records();
        let to = migration_message(basic_group(GROUP), "migrate_to_chat_id", SUPERGROUP);
        let outcome = migrate(&h.deps, &to).await.unwrap();
        assert_eq!(
            outcome,
            Some(MigrateOutcome::Migrated {
                target: MigrateTarget::Created,
                birthdays: 2
            })
        );
        let from = migration_message(testkit::group(SUPERGROUP), "migrate_from_chat_id", GROUP);
        assert_eq!(
            migrate(&h.deps, &from).await.unwrap(),
            Some(MigrateOutcome::AlreadyMigrated {
                migrated_to: Some(SUPERGROUP)
            })
        );
        assert_eq!(birthdays_of(&h, SUPERGROUP).await, 2);
        assert_eq!(birthdays_of(&h, GROUP).await, 0);
        let new = chat(&h, SUPERGROUP).await.unwrap();
        assert_eq!(new.notifications_enabled, Some(true));
        assert_eq!(new.timezone, chrono_tz::Asia::Vladivostok);
        assert_eq!(new.notify_minute, 540);
        assert_eq!(chat(&h, GROUP).await.unwrap().status, ChatStatus::Migrated);
        assert_eq!(h.deps.roles.get(ChatId(GROUP), UserId(5)), None);
        assert_eq!(h.deps.roles.get(ChatId(SUPERGROUP), UserId(5)), None);
        assert!(h.fake.calls().is_empty());
    }

    #[tokio::test]
    async fn supergroup_update_first_then_migrate_from() {
        let h = Harness::new().await;
        ensure(&h, GROUP, StoredKind::Group).await;
        configure(&h, GROUP, true, chrono_tz::Asia::Vladivostok, 540).await;
        add_birthday(&h, GROUP).await;
        bot_status_changed(
            &h.deps,
            &bot_update(testkit::group(SUPERGROUP), "left", "member"),
        )
        .await
        .unwrap();
        let from = migration_message(testkit::group(SUPERGROUP), "migrate_from_chat_id", GROUP);
        assert_eq!(
            migrate(&h.deps, &from).await.unwrap(),
            Some(MigrateOutcome::Migrated {
                target: MigrateTarget::ReplacedEmpty,
                birthdays: 1
            })
        );
        let new = chat(&h, SUPERGROUP).await.unwrap();
        assert_eq!(new.notifications_enabled, Some(true));
        assert_eq!(new.timezone, chrono_tz::Asia::Vladivostok);
        assert_eq!(new.notify_minute, 540);
        assert_eq!(birthdays_of(&h, SUPERGROUP).await, 1);
        assert_eq!(active_enabled(&h).await, vec![SUPERGROUP]);
    }

    #[tokio::test]
    async fn migrate_into_chat_with_own_data_keeps_its_settings() {
        let h = Harness::new().await;
        ensure(&h, GROUP, StoredKind::Group).await;
        configure(&h, GROUP, true, chrono_tz::Asia::Vladivostok, 540).await;
        add_birthday(&h, GROUP).await;
        ensure(&h, SUPERGROUP, StoredKind::Supergroup).await;
        configure(&h, SUPERGROUP, false, chrono_tz::Europe::Berlin, 480).await;
        add_birthday(&h, SUPERGROUP).await;

        let (capture, _guard) = testkit::capture_logs(crate::logging::LogFormat::Json);
        let to = migration_message(basic_group(GROUP), "migrate_to_chat_id", SUPERGROUP);
        assert_eq!(
            migrate(&h.deps, &to).await.unwrap(),
            Some(MigrateOutcome::Migrated {
                target: MigrateTarget::KeptExisting,
                birthdays: 1
            })
        );
        let new = chat(&h, SUPERGROUP).await.unwrap();
        assert_eq!(new.notifications_enabled, Some(false));
        assert_eq!(new.timezone, chrono_tz::Europe::Berlin);
        assert_eq!(new.notify_minute, 480);
        assert_eq!(birthdays_of(&h, SUPERGROUP).await, 2);
        let logs = capture.contents();
        assert!(logs.contains("chat_migrate_conflict"), "{logs}");
        assert!(logs.contains("chat_migrated"), "{logs}");
        assert!(!logs.contains(testkit::USER_NAME), "{logs}");
    }

    #[tokio::test]
    async fn migration_of_unknown_group_writes_nothing() {
        let h = Harness::new().await;
        let to = migration_message(basic_group(GROUP), "migrate_to_chat_id", SUPERGROUP);
        assert_eq!(
            migrate(&h.deps, &to).await.unwrap(),
            Some(MigrateOutcome::SourceMissing)
        );
        assert!(chat(&h, GROUP).await.is_none());
        assert!(chat(&h, SUPERGROUP).await.is_none());
        let plain = testkit::message_json(2, basic_group(GROUP), testkit::user(ADMIN));
        let plain: Message = serde_json::from_str(&plain.to_string()).unwrap();
        assert_eq!(migrate(&h.deps, &plain).await.unwrap(), None);
    }

    // ----- through the handler tree (super::schema) -----

    /// `my_chat_member` / `chat_member` update sent by [`ADMIN`].
    fn member_update_json(
        update_id: u32,
        field: &str,
        chat: serde_json::Value,
        subject: serde_json::Value,
        old: &str,
        new: &str,
    ) -> Update {
        let mut update = testkit::fixture(testdata!("handlers/chat_member_update.json"));
        update["update_id"] = update_id.into();
        if let Some(envelope) = update.as_object_mut() {
            envelope.remove("chat_member");
        }
        update[field] = member_updated_json(chat, subject, old, new);
        testkit::parse_update(update)
    }

    /// Migration service message from [`ADMIN`] as an update.
    fn migration_update(
        update_id: u32,
        chat: serde_json::Value,
        field: &str,
        other: i64,
    ) -> Update {
        let mut json = testkit::message_json(update_id, chat, testkit::user(ADMIN));
        json[field] = other.into();
        testkit::wrap(update_id, json)
    }

    /// Spends the whole per-user quota of [`ADMIN`] in `chat`.
    async fn exhaust_admin_quota(h: &Harness, chat: serde_json::Value) {
        let chat_id = ChatId(chat["id"].as_i64().unwrap());
        for id in 0..30 {
            h.run(testkit::message(
                1_000 + id,
                chat.clone(),
                testkit::user(ADMIN),
                "hello",
            ))
            .await;
        }
        assert!(!matches!(
            h.deps.rate_limit.check_user(chat_id, Some(UserId(ADMIN))),
            crate::rate_limit::Decision::Allowed
        ));
    }

    #[tokio::test]
    async fn tree_routes_member_and_migration_updates() {
        let h = Harness::new().await;
        // (1) my_chat_member: the bot is added to a new group.
        h.run(member_update_json(
            1,
            "my_chat_member",
            basic_group(GROUP),
            testkit::bot_user(),
            "left",
            "member",
        ))
        .await;
        let old = chat(&h, GROUP).await.expect("row created");
        assert_eq!(old.status, ChatStatus::Active);
        // (2) chat_member: the cached role of that user is dropped.
        h.cache_role(ChatId(GROUP), UserId(5), MemberStatus::Administrator)
            .await;
        h.run(member_update_json(
            2,
            "chat_member",
            basic_group(GROUP),
            testkit::user(5),
            "administrator",
            "member",
        ))
        .await;
        assert_eq!(h.deps.roles.get(ChatId(GROUP), UserId(5)), None);
        // (3) migrate_to_chat_id in the old group moves the chat.
        add_birthday(&h, GROUP).await;
        h.run(migration_update(
            3,
            basic_group(GROUP),
            "migrate_to_chat_id",
            SUPERGROUP,
        ))
        .await;
        let old = chat(&h, GROUP).await.unwrap();
        assert_eq!(old.status, ChatStatus::Migrated);
        assert_eq!(old.migrated_to, Some(SUPERGROUP));
        assert_eq!(birthdays_of(&h, SUPERGROUP).await, 1);
        let new_before = chat(&h, SUPERGROUP).await.unwrap();
        // The companion migrate_from_chat_id changes nothing.
        h.run(migration_update(
            4,
            testkit::group(SUPERGROUP),
            "migrate_from_chat_id",
            GROUP,
        ))
        .await;
        assert_eq!(chat(&h, SUPERGROUP).await.unwrap(), new_before);
        assert_eq!(birthdays_of(&h, SUPERGROUP).await, 1);
        // Only the onboarding was sent besides the role lookup.
        let calls: Vec<_> = h
            .fake
            .calls()
            .into_iter()
            .filter(|call| call.method != Method::GetChatMember)
            .collect();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(h.fake.sent_to(ChatId(GROUP)).len(), 1);
    }

    #[tokio::test]
    async fn bot_readded_restores_active_when_user_quota_exhausted() {
        let h = Harness::new().await;
        ensure(&h, GROUP, StoredKind::Group).await;
        bot_status_changed(&h.deps, &bot_update(basic_group(GROUP), "member", "left"))
            .await
            .unwrap();
        assert_eq!(
            chat(&h, GROUP).await.unwrap().status,
            ChatStatus::BotRemoved
        );
        exhaust_admin_quota(&h, basic_group(GROUP)).await;
        h.run(member_update_json(
            1,
            "my_chat_member",
            basic_group(GROUP),
            testkit::bot_user(),
            "left",
            "member",
        ))
        .await;
        assert_eq!(chat(&h, GROUP).await.unwrap().status, ChatStatus::Active);
    }

    #[tokio::test]
    async fn migration_not_dropped_by_user_rate_limit() {
        let h = Harness::new().await;
        ensure(&h, GROUP, StoredKind::Group).await;
        exhaust_admin_quota(&h, basic_group(GROUP)).await;
        h.run(migration_update(
            1,
            basic_group(GROUP),
            "migrate_to_chat_id",
            SUPERGROUP,
        ))
        .await;
        let old = chat(&h, GROUP).await.unwrap();
        assert_eq!(old.status, ChatStatus::Migrated);
        assert_eq!(old.migrated_to, Some(SUPERGROUP));
    }

    #[tokio::test]
    async fn chat_member_not_dropped_by_user_rate_limit() {
        let h = Harness::new().await;
        exhaust_admin_quota(&h, basic_group(GROUP)).await;
        h.cache_role(ChatId(GROUP), UserId(5), MemberStatus::Administrator)
            .await;
        h.run(member_update_json(
            1,
            "chat_member",
            basic_group(GROUP),
            testkit::user(5),
            "administrator",
            "member",
        ))
        .await;
        assert_eq!(h.deps.roles.get(ChatId(GROUP), UserId(5)), None);
    }

    // ----- resume rule -----

    #[test]
    fn resume_date_before_and_after_slot() {
        let tz = chrono_tz::Asia::Vladivostok; // UTC+10
        let slot = 10 * 60;
        // 23:30 UTC on Jan 1 = 09:30 local on Jan 2: slot ahead.
        let before = Utc.with_ymd_and_hms(2026, 1, 1, 23, 30, 0).unwrap();
        assert_eq!(compute_resume_date(tz, slot, before), day(2026, 1, 1));
        // 00:00 UTC on Jan 2 = 10:00 local: the slot instant itself.
        let at = Utc.with_ymd_and_hms(2026, 1, 2, 0, 0, 0).unwrap();
        assert_eq!(compute_resume_date(tz, slot, at), day(2026, 1, 2));
    }

    #[test]
    fn resume_date_handles_dst_gap_and_fold() {
        let tz = chrono_tz::Europe::Berlin;
        // Gap: 2026-03-29 02:30 local does not exist; the slot is 03:00
        // CEST = 01:00 UTC.
        let slot = 2 * 60 + 30;
        let just_before = Utc.with_ymd_and_hms(2026, 3, 29, 0, 59, 0).unwrap();
        assert_eq!(compute_resume_date(tz, slot, just_before), day(2026, 3, 28));
        let at = Utc.with_ymd_and_hms(2026, 3, 29, 1, 0, 0).unwrap();
        assert_eq!(compute_resume_date(tz, slot, at), day(2026, 3, 29));
        // Fold: 2026-10-25 02:30 local happens twice; the earlier one is
        // 00:30 UTC.
        let fold_first = Utc.with_ymd_and_hms(2026, 10, 25, 0, 30, 0).unwrap();
        assert_eq!(compute_resume_date(tz, slot, fold_first), day(2026, 10, 25));
        let before_fold = Utc.with_ymd_and_hms(2026, 10, 25, 0, 29, 0).unwrap();
        assert_eq!(
            compute_resume_date(tz, slot, before_fold),
            day(2026, 10, 24)
        );
    }
}
