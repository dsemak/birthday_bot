//! SQL of chats, their settings and notification offsets. Each setter
//! touches only its own column and `updated_at`, so a change never
//! overwrites other settings with stale values.

use chrono::{DateTime, NaiveDate, Utc};
use chrono_tz::Tz;
use sqlx::SqliteConnection;

use super::error::query_error;
use super::{format_date, parse_date};
use crate::domain::Feb29Policy;
use crate::i18n::Lang;
use crate::storage::chats::{
    Chat, ChatDefaults, ChatKind, ChatStatus, ChatStatusCounts, ForgetReport, MigrateOutcome,
    MigrateTarget, RemovedChat,
};
use crate::storage::{unix_ts, StorageError};

#[derive(sqlx::FromRow)]
struct ChatRow {
    chat_id: i64,
    kind: String,
    status: String,
    status_reason: Option<String>,
    status_changed_at: Option<i64>,
    migrated_to: Option<i64>,
    notifications_enabled: Option<i64>,
    timezone: String,
    notify_minute: i64,
    feb29_policy: String,
    language: String,
    template: Option<String>,
    last_processed_date: Option<String>,
    origin: String,
    hints_shown: i64,
    created_at: i64,
    updated_at: i64,
}

impl TryFrom<ChatRow> for Chat {
    type Error = StorageError;

    fn try_from(row: ChatRow) -> Result<Self, Self::Error> {
        let corrupt = |column| StorageError::CorruptValue { column };
        Ok(Self {
            chat_id: row.chat_id,
            kind: row.kind.parse().map_err(|_| corrupt("chats.kind"))?,
            status: row.status.parse().map_err(|_| corrupt("chats.status"))?,
            status_reason: row.status_reason,
            status_changed_at: row.status_changed_at,
            migrated_to: row.migrated_to,
            notifications_enabled: match row.notifications_enabled {
                None => None,
                Some(0) => Some(false),
                Some(1) => Some(true),
                Some(_) => return Err(corrupt("chats.notifications_enabled")),
            },
            timezone: row
                .timezone
                .parse()
                .map_err(|_| corrupt("chats.timezone"))?,
            notify_minute: u16::try_from(row.notify_minute)
                .map_err(|_| corrupt("chats.notify_minute"))?,
            feb29_policy: row
                .feb29_policy
                .parse()
                .map_err(|_| corrupt("chats.feb29_policy"))?,
            language: row
                .language
                .parse()
                .map_err(|_| corrupt("chats.language"))?,
            template: row.template,
            last_processed_date: row
                .last_processed_date
                .as_deref()
                .map(|value| parse_date(value, "chats.last_processed_date"))
                .transpose()?,
            origin: row.origin.parse().map_err(|_| corrupt("chats.origin"))?,
            hints_shown: row.hints_shown,
            created_at: row.created_at,
            updated_at: row.updated_at,
        })
    }
}

const CHAT_COLUMNS: &str = "chat_id, kind, status, status_reason, status_changed_at, migrated_to, \
     notifications_enabled, timezone, notify_minute, feb29_policy, language, template, \
     last_processed_date, origin, hints_shown, created_at, updated_at";

/// Creates the chat row with defaults and offset 0 if missing; returns `true`
/// if created. The offset is inserted only with a new row, so an offset the
/// chat switched off is not brought back.
pub async fn ensure_chat(
    conn: &mut SqliteConnection,
    chat_id: i64,
    kind: ChatKind,
    language_code: Option<&str>,
    defaults: &ChatDefaults,
    now: DateTime<Utc>,
) -> Result<bool, StorageError> {
    let language = language_code
        .and_then(Lang::from_language_code)
        .unwrap_or(defaults.language);
    let ts = unix_ts(now);
    let inserted = sqlx::query(
        "INSERT INTO chats (chat_id, kind, timezone, notify_minute, language, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?) ON CONFLICT (chat_id) DO NOTHING",
    )
    .bind(chat_id)
    .bind(kind.as_str())
    .bind(defaults.timezone.name())
    .bind(i64::from(defaults.notify_minute))
    .bind(language.code())
    .bind(ts)
    .bind(ts)
    .execute(&mut *conn)
    .await.map_err(query_error)?
    .rows_affected()
        == 1;
    if inserted {
        sqlx::query("INSERT INTO notify_offsets (chat_id, days_before) VALUES (?, 0)")
            .bind(chat_id)
            .execute(&mut *conn)
            .await
            .map_err(query_error)?;
    }
    Ok(inserted)
}

/// Reads a chat row.
pub async fn get_chat(
    conn: &mut SqliteConnection,
    chat_id: i64,
) -> Result<Option<Chat>, StorageError> {
    let row: Option<ChatRow> = sqlx::query_as(&format!(
        "SELECT {CHAT_COLUMNS} FROM chats WHERE chat_id = ?"
    ))
    .bind(chat_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(query_error)?;
    row.map(Chat::try_from).transpose()
}

/// Active chats with reminders on, by `chat_id` after `after_chat_id`
/// (keyset pagination).
pub async fn list_active_enabled(
    conn: &mut SqliteConnection,
    after_chat_id: Option<i64>,
    limit: u32,
) -> Result<Vec<Chat>, StorageError> {
    let rows: Vec<ChatRow> = sqlx::query_as(&format!(
        "SELECT {CHAT_COLUMNS} FROM chats \
         WHERE status = 'active' AND notifications_enabled = 1 AND chat_id > ? \
         ORDER BY chat_id LIMIT ?"
    ))
    .bind(after_chat_id.unwrap_or(i64::MIN))
    .bind(i64::from(limit))
    .fetch_all(&mut *conn)
    .await
    .map_err(query_error)?;
    rows.into_iter().map(Chat::try_from).collect()
}

/// `updated_at` for a settings change: `now`, but at least `created_at + 1`.
/// `updated_at = created_at` marks an untouched chat for [`migrate_chat`],
/// and a lazy `ensure_chat` may share the second with the first change.
const SETTINGS_TOUCH: &str = "MAX(?, created_at + 1)";

/// Updates one text setting; [`StorageError::NotFound`] if the chat has no row.
async fn update_text_column(
    conn: &mut SqliteConnection,
    chat_id: i64,
    assignment: &'static str,
    value: Option<String>,
    now: DateTime<Utc>,
) -> Result<(), StorageError> {
    let sql = format!(
        "UPDATE chats SET {assignment} = ?, updated_at = {SETTINGS_TOUCH} WHERE chat_id = ?"
    );
    let affected = sqlx::query(&sql)
        .bind(value)
        .bind(unix_ts(now))
        .bind(chat_id)
        .execute(&mut *conn)
        .await
        .map_err(query_error)?
        .rows_affected();
    if affected == 0 {
        return Err(StorageError::NotFound);
    }
    Ok(())
}

/// Same as [`update_text_column`] for an integer column.
async fn update_int_column(
    conn: &mut SqliteConnection,
    chat_id: i64,
    assignment: &'static str,
    value: Option<i64>,
    now: DateTime<Utc>,
) -> Result<(), StorageError> {
    let sql = format!(
        "UPDATE chats SET {assignment} = ?, updated_at = {SETTINGS_TOUCH} WHERE chat_id = ?"
    );
    let affected = sqlx::query(&sql)
        .bind(value)
        .bind(unix_ts(now))
        .bind(chat_id)
        .execute(&mut *conn)
        .await
        .map_err(query_error)?
        .rows_affected();
    if affected == 0 {
        return Err(StorageError::NotFound);
    }
    Ok(())
}

/// Switches reminders on or off. When switching on, the caller also sets
/// `last_processed_date` in the same transaction, so the off time gets no
/// reminders.
pub async fn set_notifications_enabled(
    conn: &mut SqliteConnection,
    chat_id: i64,
    enabled: bool,
    now: DateTime<Utc>,
) -> Result<(), StorageError> {
    update_int_column(
        conn,
        chat_id,
        "notifications_enabled",
        Some(i64::from(enabled)),
        now,
    )
    .await
}

/// Switches reminders on only if never chosen; returns `true` if switched.
/// Switching also sets `last_processed_date = resume_date`, so the off time
/// gets no reminders.
pub async fn enable_if_unset(
    conn: &mut SqliteConnection,
    chat_id: i64,
    resume_date: NaiveDate,
    now: DateTime<Utc>,
) -> Result<bool, StorageError> {
    let affected = sqlx::query(&format!(
        "UPDATE chats SET notifications_enabled = 1, last_processed_date = ?, \
             updated_at = {SETTINGS_TOUCH} WHERE chat_id = ? AND notifications_enabled IS NULL"
    ))
    .bind(format_date(resume_date))
    .bind(unix_ts(now))
    .bind(chat_id)
    .execute(&mut *conn)
    .await
    .map_err(query_error)?
    .rows_affected();
    Ok(affected == 1)
}

/// Sets the time zone.
pub async fn set_timezone(
    conn: &mut SqliteConnection,
    chat_id: i64,
    timezone: Tz,
    now: DateTime<Utc>,
) -> Result<(), StorageError> {
    update_text_column(
        conn,
        chat_id,
        "timezone",
        Some(timezone.name().to_owned()),
        now,
    )
    .await
}

/// Sets the local reminder time, minutes since midnight.
pub async fn set_notify_minute(
    conn: &mut SqliteConnection,
    chat_id: i64,
    minute: u16,
    now: DateTime<Utc>,
) -> Result<(), StorageError> {
    update_int_column(conn, chat_id, "notify_minute", Some(i64::from(minute)), now).await
}

/// Sets the 29 February rule.
pub async fn set_feb29_policy(
    conn: &mut SqliteConnection,
    chat_id: i64,
    policy: Feb29Policy,
    now: DateTime<Utc>,
) -> Result<(), StorageError> {
    update_text_column(
        conn,
        chat_id,
        "feb29_policy",
        Some(policy.as_str().to_owned()),
        now,
    )
    .await
}

/// Sets the interface language.
pub async fn set_language(
    conn: &mut SqliteConnection,
    chat_id: i64,
    language: Lang,
    now: DateTime<Utc>,
) -> Result<(), StorageError> {
    update_text_column(
        conn,
        chat_id,
        "language",
        Some(language.code().to_owned()),
        now,
    )
    .await
}

/// Sets or clears the greeting template.
pub async fn set_template(
    conn: &mut SqliteConnection,
    chat_id: i64,
    template: Option<&str>,
    now: DateTime<Utc>,
) -> Result<(), StorageError> {
    update_text_column(conn, chat_id, "template", template.map(str::to_owned), now).await
}

/// Changes the lifecycle status; `updated_at` is kept, as it tracks settings
/// only. Returning to `active` from another status also sets
/// `last_processed_date = resume_date`; otherwise the date is ignored.
pub async fn set_status(
    conn: &mut SqliteConnection,
    chat_id: i64,
    status: ChatStatus,
    reason: Option<&'static str>,
    resume_date: Option<NaiveDate>,
    now: DateTime<Utc>,
) -> Result<(), StorageError> {
    let resume = resume_date.map(format_date);
    let affected = sqlx::query(
        "UPDATE chats SET \
         last_processed_date = CASE WHEN ? = 'active' AND status <> 'active' AND ? IS NOT NULL \
             THEN ? ELSE last_processed_date END, \
         status = ?, status_reason = ?, status_changed_at = ? WHERE chat_id = ?",
    )
    .bind(status.as_str())
    .bind(resume.clone())
    .bind(resume)
    .bind(status.as_str())
    .bind(reason)
    .bind(unix_ts(now))
    .bind(chat_id)
    .execute(&mut *conn)
    .await
    .map_err(query_error)?
    .rows_affected();
    if affected == 0 {
        return Err(StorageError::NotFound);
    }
    Ok(())
}

/// Stores the last fully processed local date; `updated_at` is kept.
pub async fn set_last_processed_date(
    conn: &mut SqliteConnection,
    chat_id: i64,
    date: NaiveDate,
) -> Result<(), StorageError> {
    let affected = sqlx::query("UPDATE chats SET last_processed_date = ? WHERE chat_id = ?")
        .bind(format_date(date))
        .bind(chat_id)
        .execute(&mut *conn)
        .await
        .map_err(query_error)?
        .rows_affected();
    if affected == 0 {
        return Err(StorageError::NotFound);
    }
    Ok(())
}

/// Sets bits of the one-time hint mask; `updated_at` is kept.
pub async fn mark_hints_shown(
    conn: &mut SqliteConnection,
    chat_id: i64,
    bits: i64,
) -> Result<(), StorageError> {
    let affected = sqlx::query("UPDATE chats SET hints_shown = hints_shown | ? WHERE chat_id = ?")
        .bind(bits)
        .bind(chat_id)
        .execute(&mut *conn)
        .await
        .map_err(query_error)?
        .rows_affected();
    if affected == 0 {
        return Err(StorageError::NotFound);
    }
    Ok(())
}

/// Enabled offsets, ascending; `[0]` for a chat without a row.
pub async fn notify_offsets(
    conn: &mut SqliteConnection,
    chat_id: i64,
) -> Result<Vec<u8>, StorageError> {
    let exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM chats WHERE chat_id = ?")
        .bind(chat_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(query_error)?;
    if exists.is_none() {
        return Ok(vec![0]);
    }
    let rows: Vec<i64> = sqlx::query_scalar(
        "SELECT days_before FROM notify_offsets WHERE chat_id = ? ORDER BY days_before",
    )
    .bind(chat_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(query_error)?;
    rows.into_iter()
        .map(|days| {
            u8::try_from(days).map_err(|_| StorageError::CorruptValue {
                column: "notify_offsets.days_before",
            })
        })
        .collect()
}

/// Enables or disables one offset; touches the chat's `updated_at`.
pub async fn set_notify_offset(
    conn: &mut SqliteConnection,
    chat_id: i64,
    days_before: u8,
    enabled: bool,
    now: DateTime<Utc>,
) -> Result<(), StorageError> {
    let touched = sqlx::query(&format!(
        "UPDATE chats SET updated_at = {SETTINGS_TOUCH} WHERE chat_id = ?"
    ))
    .bind(unix_ts(now))
    .bind(chat_id)
    .execute(&mut *conn)
    .await
    .map_err(query_error)?
    .rows_affected();
    if touched == 0 {
        return Err(StorageError::NotFound);
    }
    let sql = if enabled {
        "INSERT INTO notify_offsets (chat_id, days_before) VALUES (?, ?) ON CONFLICT DO NOTHING"
    } else {
        "DELETE FROM notify_offsets WHERE chat_id = ? AND days_before = ?"
    };
    sqlx::query(sql)
        .bind(chat_id)
        .bind(i64::from(days_before))
        .execute(&mut *conn)
        .await
        .map_err(query_error)?;
    Ok(())
}

/// Deletes every row of the chat in every table, including `migrated`
/// tombstones pointing to it, and writes no journal row: `/forget` leaves no
/// trace. Each table is cleared explicitly rather than by cascade, since
/// `delivery_items.chat_id` has no foreign key. Call it in a write transaction.
pub async fn forget_chat(
    conn: &mut SqliteConnection,
    chat_id: i64,
) -> Result<ForgetReport, StorageError> {
    async fn delete_rows(
        conn: &mut SqliteConnection,
        sql: &str,
        chat_id: i64,
        binds: usize,
    ) -> Result<u64, StorageError> {
        let mut query = sqlx::query(sql);
        for _ in 0..binds {
            query = query.bind(chat_id);
        }
        Ok(query
            .execute(&mut *conn)
            .await
            .map_err(query_error)?
            .rows_affected())
    }

    let delivery_items = delete_rows(
        conn,
        "DELETE FROM delivery_items WHERE chat_id = ? \
         OR delivery_id IN (SELECT id FROM deliveries WHERE chat_id = ?) \
         OR birthday_id IN (SELECT id FROM birthdays WHERE chat_id = ?)",
        chat_id,
        3,
    )
    .await?;
    let deliveries =
        delete_rows(conn, "DELETE FROM deliveries WHERE chat_id = ?", chat_id, 1).await?;
    let dialogs = delete_rows(conn, "DELETE FROM dialogs WHERE chat_id = ?", chat_id, 1).await?;
    let notify_offsets = delete_rows(
        conn,
        "DELETE FROM notify_offsets WHERE chat_id = ?",
        chat_id,
        1,
    )
    .await?;
    let change_log =
        delete_rows(conn, "DELETE FROM change_log WHERE chat_id = ?", chat_id, 1).await?;
    let birthdays =
        delete_rows(conn, "DELETE FROM birthdays WHERE chat_id = ?", chat_id, 1).await?;
    let tombstones = delete_rows(
        conn,
        "DELETE FROM chats WHERE status = 'migrated' AND migrated_to = ? AND chat_id <> ?",
        chat_id,
        2,
    )
    .await?;
    let chat_existed =
        delete_rows(conn, "DELETE FROM chats WHERE chat_id = ?", chat_id, 1).await? == 1;
    Ok(ForgetReport {
        chat_existed,
        birthdays,
        notify_offsets,
        dialogs,
        deliveries,
        delivery_items,
        change_log,
        tombstones,
    })
}

/// Lifecycle columns of the old chat read by [`migrate_chat`].
#[derive(sqlx::FromRow)]
struct MigrateSource {
    status: String,
    migrated_to: Option<i64>,
}

/// Moves the group `old` to the supergroup `new`; call it in a write
/// transaction. Settings of a missing or untouched target are replaced by
/// those of `old`, otherwise kept. Records of both chats are merged without
/// deduplication; `old` becomes a `migrated` tombstone. Repeated calls are
/// no-ops.
pub async fn migrate_chat(
    conn: &mut SqliteConnection,
    old: i64,
    new: i64,
    now: DateTime<Utc>,
) -> Result<MigrateOutcome, StorageError> {
    if old == new {
        return Ok(MigrateOutcome::SameChat);
    }
    let source: Option<MigrateSource> =
        sqlx::query_as("SELECT status, migrated_to FROM chats WHERE chat_id = ?")
            .bind(old)
            .fetch_optional(&mut *conn)
            .await
            .map_err(query_error)?;
    let Some(source) = source else {
        return Ok(MigrateOutcome::SourceMissing);
    };
    if source.status == ChatStatus::Migrated.as_str() {
        return Ok(MigrateOutcome::AlreadyMigrated {
            migrated_to: source.migrated_to,
        });
    }

    let target = migrate_settings(conn, old, new).await?;
    if target == MigrateTarget::KeptExisting {
        tracing::warn!(
            event = "chat_migrate_conflict",
            old_chat_id = old,
            new_chat_id = new,
            "target chat already has data, its settings are kept"
        );
    }

    let birthdays = sqlx::query("UPDATE birthdays SET chat_id = ? WHERE chat_id = ?")
        .bind(new)
        .bind(old)
        .execute(&mut *conn)
        .await
        .map_err(query_error)?
        .rows_affected();
    for sql in [
        "UPDATE deliveries SET chat_id = ? WHERE chat_id = ?",
        "UPDATE delivery_items SET chat_id = ? WHERE chat_id = ?",
        "UPDATE change_log SET chat_id = ? WHERE chat_id = ?",
    ] {
        sqlx::query(sql)
            .bind(new)
            .bind(old)
            .execute(&mut *conn)
            .await
            .map_err(query_error)?;
    }

    sqlx::query("DELETE FROM dialogs WHERE chat_id = ?")
        .bind(old)
        .execute(&mut *conn)
        .await
        .map_err(query_error)?;

    sqlx::query("DELETE FROM notify_offsets WHERE chat_id = ?")
        .bind(old)
        .execute(&mut *conn)
        .await
        .map_err(query_error)?;
    sqlx::query(
        "UPDATE chats SET status = 'migrated', status_reason = NULL, migrated_to = ?, \
         status_changed_at = ? WHERE chat_id = ?",
    )
    .bind(new)
    .bind(unix_ts(now))
    .bind(old)
    .execute(&mut *conn)
    .await
    .map_err(query_error)?;

    Ok(MigrateOutcome::Migrated { target, birthdays })
}

/// Step 1 of [`migrate_chat`]: settings and offsets of the target.
async fn migrate_settings(
    conn: &mut SqliteConnection,
    old: i64,
    new: i64,
) -> Result<MigrateTarget, StorageError> {
    let exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM chats WHERE chat_id = ?")
        .bind(new)
        .fetch_optional(&mut *conn)
        .await
        .map_err(query_error)?;
    let target = if exists.is_none() {
        sqlx::query(
            "INSERT INTO chats (chat_id, kind, status, status_reason, status_changed_at, \
             migrated_to, notifications_enabled, timezone, notify_minute, feb29_policy, \
             language, template, last_processed_date, origin, hints_shown, created_at, \
             updated_at) \
             SELECT ?, 'supergroup', 'active', NULL, NULL, NULL, notifications_enabled, \
             timezone, notify_minute, feb29_policy, language, template, last_processed_date, \
             origin, hints_shown, created_at, updated_at FROM chats WHERE chat_id = ?",
        )
        .bind(new)
        .bind(old)
        .execute(&mut *conn)
        .await
        .map_err(query_error)?;
        MigrateTarget::Created
    } else if is_empty_target(conn, new).await? {
        sqlx::query(
            "UPDATE chats SET \
             notifications_enabled = o.notifications_enabled, timezone = o.timezone, \
             notify_minute = o.notify_minute, feb29_policy = o.feb29_policy, \
             language = o.language, template = o.template, \
             last_processed_date = o.last_processed_date, origin = o.origin, \
             hints_shown = chats.hints_shown | o.hints_shown, \
             created_at = o.created_at, updated_at = o.updated_at \
             FROM (SELECT * FROM chats WHERE chat_id = ?) AS o \
             WHERE chats.chat_id = ?",
        )
        .bind(old)
        .bind(new)
        .execute(&mut *conn)
        .await
        .map_err(query_error)?;
        sqlx::query("DELETE FROM notify_offsets WHERE chat_id = ?")
            .bind(new)
            .execute(&mut *conn)
            .await
            .map_err(query_error)?;
        MigrateTarget::ReplacedEmpty
    } else {
        return Ok(MigrateTarget::KeptExisting);
    };
    sqlx::query(
        "INSERT INTO notify_offsets (chat_id, days_before) \
         SELECT ?, days_before FROM notify_offsets WHERE chat_id = ?",
    )
    .bind(new)
    .bind(old)
    .execute(&mut *conn)
    .await
    .map_err(query_error)?;
    Ok(target)
}

/// Whether the target is as [`ensure_chat`] left it: no records, flag unset,
/// settings untouched, offsets exactly `{0}`.
async fn is_empty_target(conn: &mut SqliteConnection, chat_id: i64) -> Result<bool, StorageError> {
    let empty: i64 = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM chats c WHERE c.chat_id = ? \
           AND c.notifications_enabled IS NULL AND c.updated_at = c.created_at \
           AND NOT EXISTS (SELECT 1 FROM birthdays b WHERE b.chat_id = c.chat_id) \
           AND (SELECT group_concat(days_before) FROM \
                  (SELECT days_before FROM notify_offsets o WHERE o.chat_id = c.chat_id)) = '0')",
    )
    .bind(chat_id)
    .fetch_one(&mut *conn)
    .await
    .map_err(query_error)?;
    Ok(empty == 1)
}

/// Counts the chats by status.
pub async fn count_by_status(
    conn: &mut SqliteConnection,
) -> Result<ChatStatusCounts, StorageError> {
    let (active, disabled, bot_removed, migrated): (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT \
           COALESCE(SUM(status = 'active' AND notifications_enabled = 1), 0), \
           COALESCE(SUM(status = 'active' AND (notifications_enabled IS NULL \
                                               OR notifications_enabled = 0)), 0), \
           COALESCE(SUM(status = 'bot_removed'), 0), \
           COALESCE(SUM(status = 'migrated'), 0) \
         FROM chats",
    )
    .fetch_one(&mut *conn)
    .await
    .map_err(query_error)?;
    Ok(ChatStatusCounts {
        active,
        disabled,
        bot_removed,
        migrated,
    })
}

/// Deletes `bot_removed` and `migrated` chats whose status changed before
/// `cutoff` (falling back to `updated_at`). Condition and delete are one
/// statement, so a chat reactivated concurrently is never deleted.
pub async fn delete_removed_before(
    conn: &mut SqliteConnection,
    cutoff: DateTime<Utc>,
) -> Result<Vec<RemovedChat>, StorageError> {
    let removed: Vec<(i64, String)> = sqlx::query_as(
        "DELETE FROM chats \
         WHERE status IN ('bot_removed', 'migrated') \
           AND COALESCE(status_changed_at, updated_at) < ? \
         RETURNING chat_id, status",
    )
    .bind(unix_ts(cutoff))
    .fetch_all(&mut *conn)
    .await
    .map_err(query_error)?;
    Ok(removed
        .into_iter()
        .map(|(chat_id, status)| RemovedChat { chat_id, status })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::chats::ChatOrigin;
    use crate::storage::test_util::{db, now};
    use crate::storage::ConstraintKind;
    use chrono::Duration;

    fn day(d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 11, d).unwrap()
    }

    async fn count(conn: &mut SqliteConnection, sql: &str) -> i64 {
        sqlx::query_scalar(sql).fetch_one(conn).await.unwrap()
    }

    #[tokio::test]
    async fn ensure_chat_creates_row_with_defaults_and_offset_zero() {
        let db = db().await;
        let mut tx = db.write_tx().await.unwrap();
        let created = ensure_chat(
            &mut tx,
            -1001,
            ChatKind::Supergroup,
            None,
            &ChatDefaults::default(),
            now(),
        )
        .await
        .unwrap();
        assert!(created);
        tx.commit().await.unwrap();
        let mut conn = db.conn().await.unwrap();
        let chat = get_chat(&mut conn, -1001).await.unwrap().unwrap();
        assert_eq!(chat.kind, ChatKind::Supergroup);
        assert_eq!(chat.status, ChatStatus::Active);
        assert_eq!(chat.notifications_enabled, None, "NULL = never set");
        assert!(!chat.is_notifications_on());
        assert_eq!(chat.timezone, chrono_tz::Europe::Moscow);
        assert_eq!(chat.notify_minute, 600);
        assert_eq!(chat.feb29_policy, Feb29Policy::Feb28);
        assert_eq!(chat.language, Lang::Ru);
        assert_eq!(chat.origin, ChatOrigin::V2);
        assert_eq!(chat.last_processed_date, None);
        assert_eq!(chat.created_at, chat.updated_at);
        assert_eq!(notify_offsets(&mut conn, -1001).await.unwrap(), vec![0]);
        assert_eq!(count(&mut conn, "SELECT COUNT(*) FROM birthdays").await, 0);
    }

    #[tokio::test]
    async fn ensure_chat_is_idempotent_and_keeps_settings() {
        let db = db().await;
        let mut tx = db.write_tx().await.unwrap();
        let defaults = ChatDefaults::default();
        assert!(
            ensure_chat(&mut tx, 5, ChatKind::Private, Some("en"), &defaults, now())
                .await
                .unwrap()
        );
        set_timezone(&mut tx, 5, chrono_tz::Asia::Vladivostok, now())
            .await
            .unwrap();
        // Offset 0 switched off stays off.
        set_notify_offset(&mut tx, 5, 3, true, now()).await.unwrap();
        set_notify_offset(&mut tx, 5, 0, false, now())
            .await
            .unwrap();
        assert!(
            !ensure_chat(&mut tx, 5, ChatKind::Private, Some("ru"), &defaults, now())
                .await
                .unwrap()
        );
        let chat = get_chat(&mut tx, 5).await.unwrap().unwrap();
        assert_eq!(chat.timezone, chrono_tz::Asia::Vladivostok);
        assert_eq!(chat.language, Lang::En);
        assert_eq!(notify_offsets(&mut tx, 5).await.unwrap(), vec![3]);
    }

    #[tokio::test]
    async fn ensure_chat_language_from_code_or_defaults() {
        let db = db().await;
        let mut tx = db.write_tx().await.unwrap();
        let defaults = ChatDefaults {
            language: Lang::En,
            ..ChatDefaults::default()
        };
        ensure_chat(
            &mut tx,
            1,
            ChatKind::Private,
            Some("ru-RU"),
            &defaults,
            now(),
        )
        .await
        .unwrap();
        ensure_chat(&mut tx, 2, ChatKind::Private, None, &defaults, now())
            .await
            .unwrap();
        ensure_chat(
            &mut tx,
            3,
            ChatKind::Private,
            Some("de"),
            &ChatDefaults::default(),
            now(),
        )
        .await
        .unwrap();
        assert_eq!(
            get_chat(&mut tx, 1).await.unwrap().unwrap().language,
            Lang::Ru
        );
        assert_eq!(
            get_chat(&mut tx, 2).await.unwrap().unwrap().language,
            Lang::En
        );
        assert_eq!(
            get_chat(&mut tx, 3).await.unwrap().unwrap().language,
            Lang::En
        );
    }

    #[tokio::test]
    async fn reading_absent_chat_writes_nothing() {
        let db = db().await;
        let mut conn = db.conn().await.unwrap();
        assert!(get_chat(&mut conn, 77).await.unwrap().is_none());
        assert_eq!(notify_offsets(&mut conn, 77).await.unwrap(), vec![0]);
        assert_eq!(count(&mut conn, "SELECT COUNT(*) FROM chats").await, 0);
        assert_eq!(
            count(&mut conn, "SELECT COUNT(*) FROM notify_offsets").await,
            0
        );
    }

    #[tokio::test]
    async fn rolled_back_ensure_chat_leaves_no_rows() {
        let db = db().await;
        let mut tx = db.write_tx().await.unwrap();
        ensure_chat(
            &mut tx,
            9,
            ChatKind::Group,
            None,
            &ChatDefaults::default(),
            now(),
        )
        .await
        .unwrap();
        tx.rollback().await.unwrap();
        let mut conn = db.conn().await.unwrap();
        assert_eq!(count(&mut conn, "SELECT COUNT(*) FROM chats").await, 0);
        assert_eq!(
            count(&mut conn, "SELECT COUNT(*) FROM notify_offsets").await,
            0
        );
    }

    #[tokio::test]
    async fn auto_enable_only_from_null() {
        let db = db().await;
        let mut tx = db.write_tx().await.unwrap();
        let defaults = ChatDefaults::default();
        ensure_chat(&mut tx, 1, ChatKind::Group, None, &defaults, now())
            .await
            .unwrap();
        ensure_chat(&mut tx, 2, ChatKind::Group, None, &defaults, now())
            .await
            .unwrap();
        set_notifications_enabled(&mut tx, 2, false, now())
            .await
            .unwrap();

        set_last_processed_date(&mut tx, 1, day(1)).await.unwrap();
        set_last_processed_date(&mut tx, 2, day(1)).await.unwrap();
        assert!(enable_if_unset(&mut tx, 1, day(20), now()).await.unwrap());
        // The switch is a resume.
        assert_eq!(
            get_chat(&mut tx, 1)
                .await
                .unwrap()
                .unwrap()
                .last_processed_date,
            Some(day(20))
        );
        // A second call switches nothing and keeps the date.
        assert!(!enable_if_unset(&mut tx, 1, day(25), now()).await.unwrap());
        assert_eq!(
            get_chat(&mut tx, 1)
                .await
                .unwrap()
                .unwrap()
                .notifications_enabled,
            Some(true)
        );
        // An explicit 0 is never switched on automatically.
        assert!(!enable_if_unset(&mut tx, 2, day(20), now()).await.unwrap());
        assert_eq!(
            get_chat(&mut tx, 2)
                .await
                .unwrap()
                .unwrap()
                .notifications_enabled,
            Some(false)
        );
        // A chat without a row is not created.
        assert!(!enable_if_unset(&mut tx, 3, day(20), now()).await.unwrap());
        assert!(get_chat(&mut tx, 3).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn each_setter_changes_only_its_column() {
        let db = db().await;
        let mut tx = db.write_tx().await.unwrap();
        ensure_chat(
            &mut tx,
            1,
            ChatKind::Group,
            None,
            &ChatDefaults::default(),
            now(),
        )
        .await
        .unwrap();
        let before = get_chat(&mut tx, 1).await.unwrap().unwrap();
        let later = now() + Duration::minutes(5);

        set_notify_minute(&mut tx, 1, 9 * 60 + 30, later)
            .await
            .unwrap();
        set_feb29_policy(&mut tx, 1, Feb29Policy::Mar1, later)
            .await
            .unwrap();
        set_language(&mut tx, 1, Lang::En, later).await.unwrap();
        set_template(&mut tx, 1, Some("Поздравляем {names}!"), later)
            .await
            .unwrap();
        set_timezone(&mut tx, 1, chrono_tz::Europe::Berlin, later)
            .await
            .unwrap();
        let after = get_chat(&mut tx, 1).await.unwrap().unwrap();
        assert_eq!(after.notify_minute, 570);
        assert_eq!(after.feb29_policy, Feb29Policy::Mar1);
        assert_eq!(after.language, Lang::En);
        assert_eq!(after.template.as_deref(), Some("Поздравляем {names}!"));
        assert_eq!(after.timezone, chrono_tz::Europe::Berlin);
        assert_eq!(after.notifications_enabled, before.notifications_enabled);
        assert_eq!(after.created_at, before.created_at);
        assert_eq!(after.updated_at, unix_ts(later));

        set_template(&mut tx, 1, None, later).await.unwrap();
        let reset = get_chat(&mut tx, 1).await.unwrap().unwrap();
        assert_eq!(reset.template, None);
        assert_eq!(reset.language, Lang::En, "other settings are kept");
    }

    #[tokio::test]
    async fn setters_on_absent_chat_are_not_found() {
        let db = db().await;
        let mut tx = db.write_tx().await.unwrap();
        let error = set_language(&mut tx, 404, Lang::En, now())
            .await
            .unwrap_err();
        assert!(matches!(error, StorageError::NotFound));
        let error = set_notifications_enabled(&mut tx, 404, true, now())
            .await
            .unwrap_err();
        assert!(matches!(error, StorageError::NotFound));
        let error = set_notify_offset(&mut tx, 404, 1, true, now())
            .await
            .unwrap_err();
        assert!(matches!(error, StorageError::NotFound));
        assert_eq!(count(&mut tx, "SELECT COUNT(*) FROM chats").await, 0);
    }

    #[tokio::test]
    async fn settings_out_of_range_violate_check() {
        let db = db().await;
        let mut tx = db.write_tx().await.unwrap();
        ensure_chat(
            &mut tx,
            1,
            ChatKind::Group,
            None,
            &ChatDefaults::default(),
            now(),
        )
        .await
        .unwrap();
        let error = set_notify_minute(&mut tx, 1, 1440, now())
            .await
            .unwrap_err();
        assert_eq!(
            crate::storage::test_util::constraint_kind(&error),
            Some(ConstraintKind::Check)
        );
        let error = set_notify_offset(&mut tx, 1, 2, true, now())
            .await
            .unwrap_err();
        assert_eq!(
            crate::storage::test_util::constraint_kind(&error),
            Some(ConstraintKind::Check)
        );
        let long = "x".repeat(1001);
        let error = set_template(&mut tx, 1, Some(&long), now())
            .await
            .unwrap_err();
        assert_eq!(
            crate::storage::test_util::constraint_kind(&error),
            Some(ConstraintKind::Check)
        );
    }

    #[tokio::test]
    async fn notify_offsets_add_remove_and_sorted() {
        let db = db().await;
        let mut tx = db.write_tx().await.unwrap();
        ensure_chat(
            &mut tx,
            1,
            ChatKind::Group,
            None,
            &ChatDefaults::default(),
            now(),
        )
        .await
        .unwrap();
        for days in [7, 1, 3] {
            set_notify_offset(&mut tx, 1, days, true, now())
                .await
                .unwrap();
        }
        set_notify_offset(&mut tx, 1, 3, true, now()).await.unwrap();
        assert_eq!(notify_offsets(&mut tx, 1).await.unwrap(), vec![0, 1, 3, 7]);
        set_notify_offset(&mut tx, 1, 1, false, now())
            .await
            .unwrap();
        assert_eq!(notify_offsets(&mut tx, 1).await.unwrap(), vec![0, 3, 7]);
    }

    #[tokio::test]
    async fn status_change_keeps_settings_timestamp() {
        let db = db().await;
        let mut tx = db.write_tx().await.unwrap();
        ensure_chat(
            &mut tx,
            1,
            ChatKind::Group,
            None,
            &ChatDefaults::default(),
            now(),
        )
        .await
        .unwrap();
        set_last_processed_date(&mut tx, 1, day(1)).await.unwrap();
        let later = now() + Duration::hours(1);
        set_status(
            &mut tx,
            1,
            ChatStatus::BotRemoved,
            Some("kicked"),
            Some(day(9)),
            later,
        )
        .await
        .unwrap();
        let chat = get_chat(&mut tx, 1).await.unwrap().unwrap();
        assert_eq!(chat.status, ChatStatus::BotRemoved);
        assert_eq!(chat.status_reason.as_deref(), Some("kicked"));
        assert_eq!(chat.status_changed_at, Some(unix_ts(later)));
        assert_eq!(chat.updated_at, chat.created_at);
        // A removal does not touch the processed date.
        assert_eq!(chat.last_processed_date, Some(day(1)));
        set_status(&mut tx, 1, ChatStatus::Active, None, Some(day(20)), later)
            .await
            .unwrap();
        let chat = get_chat(&mut tx, 1).await.unwrap().unwrap();
        assert_eq!(chat.status, ChatStatus::Active);
        assert_eq!(chat.status_reason, None);
        // The return is a resume.
        assert_eq!(chat.last_processed_date, Some(day(20)));
        // active → active is not a resume: the date is kept.
        set_status(&mut tx, 1, ChatStatus::Active, None, Some(day(25)), later)
            .await
            .unwrap();
        let chat = get_chat(&mut tx, 1).await.unwrap().unwrap();
        assert_eq!(chat.last_processed_date, Some(day(20)));
    }

    #[tokio::test]
    async fn list_active_enabled_narrows_and_paginates() {
        let db = db().await;
        let mut tx = db.write_tx().await.unwrap();
        let defaults = ChatDefaults::default();
        for chat_id in [-30, -20, -10, 10, 20] {
            ensure_chat(&mut tx, chat_id, ChatKind::Group, None, &defaults, now())
                .await
                .unwrap();
        }
        for chat_id in [-30, -20, 10, 20] {
            set_notifications_enabled(&mut tx, chat_id, true, now())
                .await
                .unwrap();
        }
        // -10: NULL (off); 20: removed.
        set_status(
            &mut tx,
            20,
            ChatStatus::BotRemoved,
            Some("kicked"),
            None,
            now(),
        )
        .await
        .unwrap();
        ensure_chat(&mut tx, 30, ChatKind::Group, None, &defaults, now())
            .await
            .unwrap();
        set_notifications_enabled(&mut tx, 30, false, now())
            .await
            .unwrap();

        let all = list_active_enabled(&mut tx, None, 100).await.unwrap();
        let ids: Vec<i64> = all.iter().map(|c| c.chat_id).collect();
        assert_eq!(ids, vec![-30, -20, 10]);
        let first = list_active_enabled(&mut tx, None, 2).await.unwrap();
        assert_eq!(first.len(), 2);
        let rest = list_active_enabled(&mut tx, first.last().map(|c| c.chat_id), 2)
            .await
            .unwrap();
        let ids: Vec<i64> = rest.iter().map(|c| c.chat_id).collect();
        assert_eq!(ids, vec![10]);
    }

    #[tokio::test]
    async fn last_processed_date_and_hints_do_not_touch_updated_at() {
        let db = db().await;
        let mut tx = db.write_tx().await.unwrap();
        ensure_chat(
            &mut tx,
            1,
            ChatKind::Group,
            None,
            &ChatDefaults::default(),
            now(),
        )
        .await
        .unwrap();
        let date = NaiveDate::from_ymd_opt(2026, 3, 13).unwrap();
        set_last_processed_date(&mut tx, 1, date).await.unwrap();
        mark_hints_shown(&mut tx, 1, 0b01).await.unwrap();
        mark_hints_shown(&mut tx, 1, 0b10).await.unwrap();
        let chat = get_chat(&mut tx, 1).await.unwrap().unwrap();
        assert_eq!(chat.last_processed_date, Some(date));
        assert_eq!(chat.hints_shown, 0b11);
        assert_eq!(chat.updated_at, chat.created_at);
        assert!(matches!(
            set_last_processed_date(&mut tx, 2, date).await,
            Err(StorageError::NotFound)
        ));
    }

    #[tokio::test]
    async fn chat_row_deletion_cascades() {
        let db = db().await;
        let mut tx = db.write_tx().await.unwrap();
        ensure_chat(
            &mut tx,
            1,
            ChatKind::Group,
            None,
            &ChatDefaults::default(),
            now(),
        )
        .await
        .unwrap();
        crate::storage::sqlite::change_log::record(
            &mut tx,
            1,
            Some(10),
            crate::storage::change_log::ChangeAction::Settings,
            None,
            now(),
        )
        .await
        .unwrap();
        let deleted = sqlx::query("DELETE FROM chats WHERE chat_id = 1")
            .execute(&mut *tx)
            .await
            .unwrap();
        assert_eq!(deleted.rows_affected(), 1);
        assert_eq!(
            count(&mut tx, "SELECT COUNT(*) FROM notify_offsets").await,
            0
        );
        assert_eq!(count(&mut tx, "SELECT COUNT(*) FROM change_log").await, 0);
    }

    #[tokio::test]
    async fn corrupt_stored_value_is_reported_by_column() {
        let db = db().await;
        let mut tx = db.write_tx().await.unwrap();
        ensure_chat(
            &mut tx,
            1,
            ChatKind::Group,
            None,
            &ChatDefaults::default(),
            now(),
        )
        .await
        .unwrap();
        sqlx::query("UPDATE chats SET timezone = 'Mars/Olympus' WHERE chat_id = 1")
            .execute(&mut *tx)
            .await
            .unwrap();
        let error = get_chat(&mut tx, 1).await.unwrap_err();
        assert!(matches!(
            error,
            StorageError::CorruptValue {
                column: "chats.timezone"
            }
        ));
    }

    // ----- migrate_chat -----

    const OLD: i64 = -100;
    const NEW: i64 = -1_001_000_000_100;

    async fn ensure(conn: &mut SqliteConnection, chat_id: i64, kind: ChatKind) {
        ensure_chat(conn, chat_id, kind, None, &ChatDefaults::default(), now())
            .await
            .unwrap();
    }

    async fn add_birthday(conn: &mut SqliteConnection, chat_id: i64) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO birthdays (chat_id, name, name_key, day, month, source, date_set_at, \
             created_at, updated_at) VALUES (?, 'Qwzxv', 'qwzxv', 1, 2, 'input', 0, 0, 0) \
             RETURNING id",
        )
        .bind(chat_id)
        .fetch_one(conn)
        .await
        .unwrap()
    }

    async fn count_where(conn: &mut SqliteConnection, table: &str, chat_id: i64) -> i64 {
        sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table} WHERE chat_id = ?"))
            .bind(chat_id)
            .fetch_one(conn)
            .await
            .unwrap()
    }

    /// Old group with settings, offsets {0, 3}, a record, delivery, journal row and dialog.
    async fn configured_old(conn: &mut SqliteConnection) -> i64 {
        ensure(conn, OLD, ChatKind::Group).await;
        let later = now() + Duration::minutes(5);
        set_notifications_enabled(conn, OLD, true, later)
            .await
            .unwrap();
        set_timezone(conn, OLD, chrono_tz::Asia::Vladivostok, later)
            .await
            .unwrap();
        set_notify_minute(conn, OLD, 480, later).await.unwrap();
        set_language(conn, OLD, Lang::En, later).await.unwrap();
        set_notify_offset(conn, OLD, 3, true, later).await.unwrap();
        set_last_processed_date(conn, OLD, day(3)).await.unwrap();
        let birthday = add_birthday(conn, OLD).await;
        let delivery: i64 = sqlx::query_scalar(
            "INSERT INTO deliveries (chat_id, slot_date, due_at, status, created_at, updated_at) \
             VALUES (?, '2026-11-03', 0, 'sent', 0, 0) RETURNING id",
        )
        .bind(OLD)
        .fetch_one(&mut *conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO delivery_items (delivery_id, chat_id, birthday_id, occurrence_date, \
             days_before) VALUES (?, ?, ?, '2026-02-01', 0)",
        )
        .bind(delivery)
        .bind(OLD)
        .bind(birthday)
        .execute(&mut *conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO change_log (ts, chat_id, actor_user_id, action, entity_id) \
             VALUES (0, ?, 7, 'add', ?)",
        )
        .bind(OLD)
        .bind(birthday)
        .execute(&mut *conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO dialogs (chat_id, user_id, kind, step, nonce, expires_at) \
             VALUES (?, 7, 'add', 'name', 'AAAAAAAA', 0)",
        )
        .bind(OLD)
        .execute(&mut *conn)
        .await
        .unwrap();
        birthday
    }

    async fn assert_old_migrated(conn: &mut SqliteConnection) {
        let old = get_chat(conn, OLD).await.unwrap().unwrap();
        assert_eq!(old.status, ChatStatus::Migrated);
        assert_eq!(old.migrated_to, Some(NEW));
        assert!(old.status_changed_at.is_some());
        for table in [
            "birthdays",
            "deliveries",
            "delivery_items",
            "change_log",
            "dialogs",
            "notify_offsets",
        ] {
            assert_eq!(count_where(conn, table, OLD).await, 0, "{table} of old");
        }
    }

    #[tokio::test]
    async fn migrate_into_absent_target_copies_settings_and_moves_data() {
        let db = db().await;
        let mut tx = db.write_tx().await.unwrap();
        let birthday = configured_old(&mut tx).await;
        let before = get_chat(&mut tx, OLD).await.unwrap().unwrap();

        let outcome = migrate_chat(&mut tx, OLD, NEW, now() + Duration::hours(1))
            .await
            .unwrap();
        assert_eq!(
            outcome,
            MigrateOutcome::Migrated {
                target: MigrateTarget::Created,
                birthdays: 1
            }
        );
        let new = get_chat(&mut tx, NEW).await.unwrap().unwrap();
        assert_eq!(new.kind, ChatKind::Supergroup);
        assert_eq!(new.status, ChatStatus::Active);
        assert_eq!(new.migrated_to, None);
        assert_eq!(new.notifications_enabled, Some(true));
        assert_eq!(new.timezone, chrono_tz::Asia::Vladivostok);
        assert_eq!(new.notify_minute, 480);
        assert_eq!(new.language, Lang::En);
        assert_eq!(new.last_processed_date, Some(day(3)));
        assert_eq!(new.created_at, before.created_at);
        assert_eq!(new.updated_at, before.updated_at);
        assert_eq!(notify_offsets(&mut tx, NEW).await.unwrap(), vec![0, 3]);
        for table in ["birthdays", "deliveries", "delivery_items", "change_log"] {
            assert_eq!(count_where(&mut tx, table, NEW).await, 1, "{table} of new");
        }
        let moved: i64 = sqlx::query_scalar("SELECT chat_id FROM birthdays WHERE id = ?")
            .bind(birthday)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        assert_eq!(moved, NEW);
        assert_old_migrated(&mut tx).await;
    }

    #[tokio::test]
    async fn migrate_into_empty_target_takes_old_settings() {
        let db = db().await;
        let mut tx = db.write_tx().await.unwrap();
        configured_old(&mut tx).await;
        // The first update came from the new supergroup: an ensure_chat row.
        ensure(&mut tx, NEW, ChatKind::Supergroup).await;
        mark_hints_shown(&mut tx, NEW, 0b100).await.unwrap();
        mark_hints_shown(&mut tx, OLD, 0b001).await.unwrap();

        let outcome = migrate_chat(&mut tx, OLD, NEW, now()).await.unwrap();
        assert_eq!(
            outcome,
            MigrateOutcome::Migrated {
                target: MigrateTarget::ReplacedEmpty,
                birthdays: 1
            }
        );
        let new = get_chat(&mut tx, NEW).await.unwrap().unwrap();
        assert_eq!(new.kind, ChatKind::Supergroup);
        assert_eq!(new.notifications_enabled, Some(true));
        assert_eq!(new.timezone, chrono_tz::Asia::Vladivostok);
        assert_eq!(new.notify_minute, 480);
        assert_eq!(new.language, Lang::En);
        assert_eq!(new.last_processed_date, Some(day(3)));
        assert_eq!(new.hints_shown, 0b101);
        assert_eq!(notify_offsets(&mut tx, NEW).await.unwrap(), vec![0, 3]);
        assert_eq!(count_where(&mut tx, "birthdays", NEW).await, 1);
        assert_old_migrated(&mut tx).await;
    }

    #[tokio::test]
    async fn migrate_into_nonempty_target_keeps_its_settings() {
        use crate::logging::{LogCapture, LogFormat};

        let capture = LogCapture::new();
        let _guard = capture.set_default(LogFormat::Json, tracing::Level::TRACE);
        let db = db().await;
        let mut tx = db.write_tx().await.unwrap();
        configured_old(&mut tx).await;
        ensure(&mut tx, NEW, ChatKind::Supergroup).await;
        let later = now() + Duration::minutes(30);
        set_timezone(&mut tx, NEW, chrono_tz::Europe::Berlin, later)
            .await
            .unwrap();
        set_notifications_enabled(&mut tx, NEW, false, later)
            .await
            .unwrap();
        add_birthday(&mut tx, NEW).await;
        add_birthday(&mut tx, NEW).await;
        let new_before = get_chat(&mut tx, NEW).await.unwrap().unwrap();

        let outcome = migrate_chat(&mut tx, OLD, NEW, now()).await.unwrap();
        assert_eq!(
            outcome,
            MigrateOutcome::Migrated {
                target: MigrateTarget::KeptExisting,
                birthdays: 1
            }
        );
        let new = get_chat(&mut tx, NEW).await.unwrap().unwrap();
        assert_eq!(new.timezone, chrono_tz::Europe::Berlin);
        assert_eq!(new.notifications_enabled, Some(false));
        assert_eq!(new.notify_minute, new_before.notify_minute);
        assert_eq!(new.language, new_before.language);
        assert_eq!(new.updated_at, new_before.updated_at);
        assert_eq!(notify_offsets(&mut tx, NEW).await.unwrap(), vec![0]);
        // Records of both chats are there, nothing is lost.
        assert_eq!(count_where(&mut tx, "birthdays", NEW).await, 3);
        assert_eq!(count_where(&mut tx, "change_log", NEW).await, 1);
        assert_old_migrated(&mut tx).await;
        let logs = capture.contents();
        assert!(logs.contains("chat_migrate_conflict"), "{logs}");
        assert!(logs.contains(&OLD.to_string()) && logs.contains(&NEW.to_string()));
    }

    #[tokio::test]
    async fn target_is_not_empty_if_anything_was_set() {
        // Each case changes one property of the "empty" definition.
        for case in 0..4 {
            let db = db().await;
            let mut tx = db.write_tx().await.unwrap();
            configured_old(&mut tx).await;
            ensure(&mut tx, NEW, ChatKind::Supergroup).await;
            match case {
                0 => {
                    add_birthday(&mut tx, NEW).await;
                }
                1 => {
                    // notifications set, updated_at kept equal to created_at
                    sqlx::query("UPDATE chats SET notifications_enabled = 0 WHERE chat_id = ?")
                        .bind(NEW)
                        .execute(&mut *tx)
                        .await
                        .unwrap();
                }
                2 => set_notify_minute(&mut tx, NEW, 600, now() + Duration::seconds(1))
                    .await
                    .unwrap(),
                _ => {
                    sqlx::query("DELETE FROM notify_offsets WHERE chat_id = ?")
                        .bind(NEW)
                        .execute(&mut *tx)
                        .await
                        .unwrap();
                }
            }
            let outcome = migrate_chat(&mut tx, OLD, NEW, now()).await.unwrap();
            assert!(
                matches!(
                    outcome,
                    MigrateOutcome::Migrated {
                        target: MigrateTarget::KeptExisting,
                        ..
                    }
                ),
                "case {case}: {outcome:?}"
            );
            let new = get_chat(&mut tx, NEW).await.unwrap().unwrap();
            assert_ne!(new.timezone, chrono_tz::Asia::Vladivostok, "case {case}");
        }
    }

    #[tokio::test]
    async fn target_changed_in_same_second_is_not_empty() {
        // ensure_chat is lazy and shares the transaction (and so the second)
        // with the first settings change; that change must still count.
        let db = db().await;
        let mut tx = db.write_tx().await.unwrap();
        configured_old(&mut tx).await;
        ensure(&mut tx, NEW, ChatKind::Supergroup).await;
        set_timezone(&mut tx, NEW, chrono_tz::Europe::Berlin, now())
            .await
            .unwrap();
        let new_before = get_chat(&mut tx, NEW).await.unwrap().unwrap();
        assert!(new_before.updated_at > new_before.created_at);

        let outcome = migrate_chat(&mut tx, OLD, NEW, now()).await.unwrap();
        assert!(
            matches!(
                outcome,
                MigrateOutcome::Migrated {
                    target: MigrateTarget::KeptExisting,
                    ..
                }
            ),
            "{outcome:?}"
        );
        let new = get_chat(&mut tx, NEW).await.unwrap().unwrap();
        assert_eq!(new.timezone, chrono_tz::Europe::Berlin);
    }

    #[tokio::test]
    async fn repeated_migration_is_noop() {
        let db = db().await;
        let mut tx = db.write_tx().await.unwrap();
        configured_old(&mut tx).await;
        migrate_chat(&mut tx, OLD, NEW, now()).await.unwrap();
        let new_before = get_chat(&mut tx, NEW).await.unwrap().unwrap();
        // A record added to the new chat after the migration stays alone.
        add_birthday(&mut tx, NEW).await;

        let again = migrate_chat(&mut tx, OLD, NEW, now() + Duration::hours(2))
            .await
            .unwrap();
        assert_eq!(
            again,
            MigrateOutcome::AlreadyMigrated {
                migrated_to: Some(NEW)
            }
        );
        assert_eq!(count_where(&mut tx, "birthdays", NEW).await, 2);
        assert_eq!(count_where(&mut tx, "change_log", NEW).await, 1);
        assert_eq!(
            get_chat(&mut tx, NEW).await.unwrap().unwrap().updated_at,
            new_before.updated_at
        );
        assert_eq!(notify_offsets(&mut tx, NEW).await.unwrap(), vec![0, 3]);
    }

    #[tokio::test]
    async fn migrate_without_source_row_writes_nothing() {
        let db = db().await;
        let mut tx = db.write_tx().await.unwrap();
        assert_eq!(
            migrate_chat(&mut tx, OLD, NEW, now()).await.unwrap(),
            MigrateOutcome::SourceMissing
        );
        assert_eq!(count(&mut tx, "SELECT COUNT(*) FROM chats").await, 0);
        assert_eq!(
            migrate_chat(&mut tx, NEW, NEW, now()).await.unwrap(),
            MigrateOutcome::SameChat
        );
    }

    #[tokio::test]
    async fn rolled_back_migration_changes_nothing() {
        let db = db().await;
        {
            let mut tx = db.write_tx().await.unwrap();
            configured_old(&mut tx).await;
            tx.commit().await.unwrap();
        }
        {
            let mut tx = db.write_tx().await.unwrap();
            migrate_chat(&mut tx, OLD, NEW, now()).await.unwrap();
            // Dropped without commit: rolled back.
        }
        let mut conn = db.conn().await.unwrap();
        let old = get_chat(&mut conn, OLD).await.unwrap().unwrap();
        assert_eq!(old.status, ChatStatus::Active);
        assert_eq!(get_chat(&mut conn, NEW).await.unwrap(), None);
        assert_eq!(count_where(&mut conn, "birthdays", OLD).await, 1);
        assert_eq!(count_where(&mut conn, "dialogs", OLD).await, 1);
    }

    // ----- forget_chat -----

    /// Every chat-id column in the schema, so new tables are covered automatically.
    async fn chat_id_columns(conn: &mut SqliteConnection) -> Vec<(String, String)> {
        sqlx::query_as(
            "SELECT m.name, p.name FROM sqlite_master m, pragma_table_info(m.name) p \
             WHERE m.type = 'table' AND p.name IN ('chat_id', 'migrated_to') \
             ORDER BY m.name, p.name",
        )
        .fetch_all(conn)
        .await
        .unwrap()
    }

    /// Number of rows that mention `chat_id` in any chat-id column.
    async fn rows_mentioning(conn: &mut SqliteConnection, chat_id: i64) -> Vec<(String, i64)> {
        let mut found = Vec::new();
        for (table, column) in chat_id_columns(conn).await {
            let n: i64 =
                sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table} WHERE {column} = ?"))
                    .bind(chat_id)
                    .fetch_one(&mut *conn)
                    .await
                    .unwrap();
            if n > 0 {
                found.push((format!("{table}.{column}"), n));
            }
        }
        found
    }

    /// Fully populated `OLD` and `OTHER` chats; `OTHER` must survive.
    const OTHER: i64 = -777;

    async fn populated_pair(conn: &mut SqliteConnection) {
        configured_old(conn).await;
        add_birthday(conn, OLD).await;
        ensure(conn, OTHER, ChatKind::Group).await;
        add_birthday(conn, OTHER).await;
        add_birthday(conn, OTHER).await;
        sqlx::query(
            "INSERT INTO change_log (ts, chat_id, actor_user_id, action, entity_id) \
             VALUES (0, ?, 7, 'add', NULL)",
        )
        .bind(OTHER)
        .execute(&mut *conn)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn forget_chat_leaves_no_row_in_any_table() {
        let db = db().await;
        let mut tx = db.write_tx().await.unwrap();
        populated_pair(&mut tx).await;
        let other_before = rows_mentioning(&mut tx, OTHER).await;
        assert!(!rows_mentioning(&mut tx, OLD).await.is_empty());

        let report = forget_chat(&mut tx, OLD).await.unwrap();
        tx.commit().await.unwrap();

        assert_eq!(
            report,
            ForgetReport {
                chat_existed: true,
                birthdays: 2,
                notify_offsets: 2,
                dialogs: 1,
                deliveries: 1,
                delivery_items: 1,
                change_log: 1,
                tombstones: 0,
            }
        );
        let mut conn = db.conn().await.unwrap();
        // Schema-driven: every table with a chat-id column is checked.
        let columns = chat_id_columns(&mut conn).await;
        for table in [
            "chats",
            "notify_offsets",
            "birthdays",
            "dialogs",
            "deliveries",
            "delivery_items",
            "change_log",
        ] {
            assert!(
                columns.iter().any(|(t, _)| t == table),
                "{table} not covered"
            );
        }
        assert_eq!(rows_mentioning(&mut conn, OLD).await, Vec::new());
        assert_eq!(get_chat(&mut conn, OLD).await.unwrap(), None);
        // The other chat is untouched.
        assert_eq!(rows_mentioning(&mut conn, OTHER).await, other_before);
    }

    #[tokio::test]
    async fn forget_chat_does_not_rely_on_cascade() {
        let db = db().await;
        {
            let mut tx = db.write_tx().await.unwrap();
            populated_pair(&mut tx).await;
            tx.commit().await.unwrap();
        }
        let mut conn = db.conn().await.unwrap();
        sqlx::query("PRAGMA foreign_keys = OFF")
            .execute(&mut *conn)
            .await
            .unwrap();
        let report = forget_chat(&mut conn, OLD).await.unwrap();
        assert!(report.chat_existed);
        assert_eq!(rows_mentioning(&mut conn, OLD).await, Vec::new());
        assert!(!rows_mentioning(&mut conn, OTHER).await.is_empty());
        sqlx::query("PRAGMA foreign_keys = ON")
            .execute(&mut *conn)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn forget_migrated_target_removes_tombstone() {
        let db = db().await;
        let mut tx = db.write_tx().await.unwrap();
        configured_old(&mut tx).await;
        migrate_chat(&mut tx, OLD, NEW, now()).await.unwrap();
        ensure(&mut tx, OTHER, ChatKind::Group).await;

        let report = forget_chat(&mut tx, NEW).await.unwrap();
        assert!(report.chat_existed);
        assert_eq!(report.tombstones, 1);
        assert_eq!(report.birthdays, 1);
        assert_eq!(rows_mentioning(&mut tx, NEW).await, Vec::new());
        assert_eq!(rows_mentioning(&mut tx, OLD).await, Vec::new());
        assert!(get_chat(&mut tx, OTHER).await.unwrap().is_some());
        // A late repeated migration event is then a no-op.
        assert_eq!(
            migrate_chat(&mut tx, OLD, NEW, now()).await.unwrap(),
            MigrateOutcome::SourceMissing
        );
    }

    #[tokio::test]
    async fn forget_absent_chat_is_noop() {
        let db = db().await;
        let mut tx = db.write_tx().await.unwrap();
        ensure(&mut tx, OTHER, ChatKind::Group).await;
        let report = forget_chat(&mut tx, OLD).await.unwrap();
        assert_eq!(
            report,
            ForgetReport {
                chat_existed: false,
                birthdays: 0,
                notify_offsets: 0,
                dialogs: 0,
                deliveries: 0,
                delivery_items: 0,
                change_log: 0,
                tombstones: 0,
            }
        );
        assert!(get_chat(&mut tx, OTHER).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn rolled_back_forget_changes_nothing() {
        let db = db().await;
        {
            let mut tx = db.write_tx().await.unwrap();
            populated_pair(&mut tx).await;
            tx.commit().await.unwrap();
        }
        let before = {
            let mut conn = db.conn().await.unwrap();
            rows_mentioning(&mut conn, OLD).await
        };
        {
            let mut tx = db.write_tx().await.unwrap();
            forget_chat(&mut tx, OLD).await.unwrap();
            // Dropped without commit: rolled back.
        }
        let mut conn = db.conn().await.unwrap();
        assert_eq!(rows_mentioning(&mut conn, OLD).await, before);
    }
}
