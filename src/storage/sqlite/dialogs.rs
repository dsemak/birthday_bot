//! SQL of the input dialogs, one per `(chat_id, user_id)`. Functions acting on
//! a live dialog treat `expires_at <= now` as absent, so an expired dialog can
//! be neither advanced nor confirmed.

use chrono::{DateTime, Utc};
use sqlx::SqliteConnection;

use super::error::query_error;
use crate::storage::dialogs::{DialogRow, StepUpdate};
use crate::storage::{unix_ts, StorageError};

/// Columns of a `dialogs` row as read by SQLx.
#[derive(sqlx::FromRow)]
struct Row {
    chat_id: i64,
    user_id: i64,
    kind: String,
    step: String,
    payload: String,
    nonce: String,
    prompt_message_id: Option<i64>,
    expires_at: i64,
}

impl Row {
    fn into_dialog(self) -> DialogRow {
        DialogRow {
            chat_id: self.chat_id,
            user_id: self.user_id,
            kind: self.kind,
            step: self.step,
            payload: self.payload,
            nonce: self.nonce,
            prompt_message_id: self.prompt_message_id,
            expires_at: self.expires_at,
        }
    }
}

const COLUMNS: &str = "chat_id, user_id, kind, step, payload, nonce, prompt_message_id, expires_at";

/// Inserts the dialog, replacing any of the same `(chat_id, user_id)`.
/// The chat row must exist, or the foreign key fails.
pub async fn upsert(conn: &mut SqliteConnection, row: &DialogRow) -> Result<(), StorageError> {
    sqlx::query(
        "INSERT INTO dialogs (chat_id, user_id, kind, step, payload, nonce, prompt_message_id, expires_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT (chat_id, user_id) DO UPDATE SET \
         kind = excluded.kind, step = excluded.step, payload = excluded.payload, \
         nonce = excluded.nonce, prompt_message_id = excluded.prompt_message_id, \
         expires_at = excluded.expires_at",
    )
    .bind(row.chat_id)
    .bind(row.user_id)
    .bind(&row.kind)
    .bind(&row.step)
    .bind(&row.payload)
    .bind(&row.nonce)
    .bind(row.prompt_message_id)
    .bind(row.expires_at)
    .execute(&mut *conn)
    .await.map_err(query_error)?;
    Ok(())
}

/// Reads the dialog, expired or not: an expired one still answers "input
/// time expired".
pub async fn get(
    conn: &mut SqliteConnection,
    chat_id: i64,
    user_id: i64,
) -> Result<Option<DialogRow>, StorageError> {
    let row = sqlx::query_as::<_, Row>(&format!(
        "SELECT {COLUMNS} FROM dialogs WHERE chat_id = ? AND user_id = ?"
    ))
    .bind(chat_id)
    .bind(user_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(query_error)?;
    Ok(row.map(Row::into_dialog))
}

/// Moves the live dialog with `nonce` to the next step, keeping the nonce.
/// Returns `false` if it was replaced, cancelled or expired meanwhile.
pub async fn update_step(
    conn: &mut SqliteConnection,
    chat_id: i64,
    user_id: i64,
    nonce: &str,
    update: &StepUpdate<'_>,
    now: DateTime<Utc>,
) -> Result<bool, StorageError> {
    let affected = sqlx::query(
        "UPDATE dialogs SET kind = ?, step = ?, payload = ?, prompt_message_id = ?, expires_at = ? \
         WHERE chat_id = ? AND user_id = ? AND nonce = ? AND expires_at > ?",
    )
    .bind(update.kind)
    .bind(update.step)
    .bind(update.payload)
    .bind(update.prompt_message_id)
    .bind(unix_ts(update.expires_at))
    .bind(chat_id)
    .bind(user_id)
    .bind(nonce)
    .bind(unix_ts(now))
    .execute(&mut *conn)
    .await.map_err(query_error)?
    .rows_affected();
    Ok(affected == 1)
}

/// Stores the prompt message id; `false` if the dialog is gone or expired.
pub async fn set_prompt(
    conn: &mut SqliteConnection,
    chat_id: i64,
    user_id: i64,
    nonce: &str,
    prompt_message_id: i64,
    now: DateTime<Utc>,
) -> Result<bool, StorageError> {
    let affected = sqlx::query(
        "UPDATE dialogs SET prompt_message_id = ? \
         WHERE chat_id = ? AND user_id = ? AND nonce = ? AND expires_at > ?",
    )
    .bind(prompt_message_id)
    .bind(chat_id)
    .bind(user_id)
    .bind(nonce)
    .bind(unix_ts(now))
    .execute(&mut *conn)
    .await
    .map_err(query_error)?
    .rows_affected();
    Ok(affected == 1)
}

/// Removes and returns the dialog, live or expired.
pub async fn delete(
    conn: &mut SqliteConnection,
    chat_id: i64,
    user_id: i64,
) -> Result<Option<DialogRow>, StorageError> {
    let row = sqlx::query_as::<_, Row>(&format!(
        "DELETE FROM dialogs WHERE chat_id = ? AND user_id = ? RETURNING {COLUMNS}"
    ))
    .bind(chat_id)
    .bind(user_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(query_error)?;
    Ok(row.map(Row::into_dialog))
}

/// Atomically removes and returns the live dialog with this nonce, so of two
/// concurrent presses of a confirmation only one gets the row.
pub async fn take(
    conn: &mut SqliteConnection,
    chat_id: i64,
    user_id: i64,
    nonce: &str,
    now: DateTime<Utc>,
) -> Result<Option<DialogRow>, StorageError> {
    let row = sqlx::query_as::<_, Row>(&format!(
        "DELETE FROM dialogs WHERE chat_id = ? AND user_id = ? AND nonce = ? AND expires_at > ? \
         RETURNING {COLUMNS}"
    ))
    .bind(chat_id)
    .bind(user_id)
    .bind(nonce)
    .bind(unix_ts(now))
    .fetch_optional(&mut *conn)
    .await
    .map_err(query_error)?;
    Ok(row.map(Row::into_dialog))
}

/// Removes every dialog with `expires_at <= now`; returns how many.
pub async fn delete_expired(
    conn: &mut SqliteConnection,
    now: DateTime<Utc>,
) -> Result<u64, StorageError> {
    let affected = sqlx::query("DELETE FROM dialogs WHERE expires_at <= ?")
        .bind(unix_ts(now))
        .execute(&mut *conn)
        .await
        .map_err(query_error)?
        .rows_affected();
    Ok(affected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::chats::{ChatDefaults, ChatKind};
    use crate::storage::dialogs::MAX_PAYLOAD_BYTES;
    use crate::storage::sqlite::chats::ensure_chat;
    use crate::storage::test_util::{db, now};
    use crate::storage::ConstraintKind;
    use chrono::Duration;

    const CHAT: i64 = -100_200;
    const USER: i64 = 42;

    fn row(user_id: i64, nonce: &str, expires_at: DateTime<Utc>) -> DialogRow {
        DialogRow {
            chat_id: CHAT,
            user_id,
            kind: "add".into(),
            step: "name".into(),
            payload: "{}".into(),
            nonce: nonce.into(),
            prompt_message_id: None,
            expires_at: unix_ts(expires_at),
        }
    }

    async fn with_chat(conn: &mut SqliteConnection) {
        ensure_chat(
            conn,
            CHAT,
            ChatKind::Supergroup,
            None,
            &ChatDefaults::default(),
            now(),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn upsert_replaces_dialog_of_same_pair() {
        let db = db().await;
        let mut conn = db.conn().await.unwrap();
        with_chat(&mut conn).await;
        let ttl = now() + Duration::minutes(10);
        upsert(&mut conn, &row(USER, "AAAAAAAA", ttl))
            .await
            .unwrap();
        let mut second = row(USER, "BBBBBBBB", ttl);
        second.kind = "delete_confirm".into();
        second.step = "confirm".into();
        upsert(&mut conn, &second).await.unwrap();
        let stored = get(&mut conn, CHAT, USER).await.unwrap().unwrap();
        assert_eq!(stored, second);
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dialogs")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn dialogs_are_keyed_by_chat_and_user() {
        let db = db().await;
        let mut conn = db.conn().await.unwrap();
        with_chat(&mut conn).await;
        let ttl = now() + Duration::minutes(10);
        upsert(&mut conn, &row(USER, "AAAAAAAA", ttl))
            .await
            .unwrap();
        upsert(&mut conn, &row(USER + 1, "BBBBBBBB", ttl))
            .await
            .unwrap();
        assert_eq!(
            get(&mut conn, CHAT, USER).await.unwrap().unwrap().nonce,
            "AAAAAAAA"
        );
        assert_eq!(
            get(&mut conn, CHAT, USER + 1).await.unwrap().unwrap().nonce,
            "BBBBBBBB"
        );
        assert_eq!(get(&mut conn, CHAT, USER + 2).await.unwrap(), None);
    }

    #[tokio::test]
    async fn dialog_requires_chat_row() {
        let db = db().await;
        let mut conn = db.conn().await.unwrap();
        let err = upsert(&mut conn, &row(USER, "AAAAAAAA", now()))
            .await
            .unwrap_err();
        assert_eq!(
            crate::storage::test_util::constraint_kind(&err),
            Some(ConstraintKind::ForeignKey)
        );
    }

    #[tokio::test]
    async fn payload_over_schema_limit_is_a_check_violation() {
        let db = db().await;
        let mut conn = db.conn().await.unwrap();
        with_chat(&mut conn).await;
        let mut big = row(USER, "AAAAAAAA", now() + Duration::minutes(10));
        big.payload = "x".repeat(MAX_PAYLOAD_BYTES + 1);
        let err = upsert(&mut conn, &big).await.unwrap_err();
        assert_eq!(
            crate::storage::test_util::constraint_kind(&err),
            Some(ConstraintKind::Check)
        );
    }

    #[tokio::test]
    async fn update_step_requires_same_nonce_and_live_dialog() {
        let db = db().await;
        let mut conn = db.conn().await.unwrap();
        with_chat(&mut conn).await;
        let expires = now() + Duration::minutes(10);
        upsert(&mut conn, &row(USER, "AAAAAAAA", expires))
            .await
            .unwrap();
        let update = StepUpdate {
            kind: "add",
            step: "date",
            payload: testdata!("storage_dialogs/add_payload.json").trim_end(),
            prompt_message_id: Some(7),
            expires_at: now() + Duration::minutes(15),
        };
        assert!(
            !update_step(&mut conn, CHAT, USER, "BBBBBBBB", &update, now())
                .await
                .unwrap()
        );
        assert!(
            !update_step(&mut conn, CHAT, USER, "AAAAAAAA", &update, expires)
                .await
                .unwrap(),
            "expired at expires_at"
        );
        assert!(
            update_step(&mut conn, CHAT, USER, "AAAAAAAA", &update, now())
                .await
                .unwrap()
        );
        let stored = get(&mut conn, CHAT, USER).await.unwrap().unwrap();
        assert_eq!(stored.step, "date");
        assert_eq!(stored.prompt_message_id, Some(7));
        assert_eq!(stored.nonce, "AAAAAAAA");
        assert_eq!(stored.expires_at, unix_ts(now() + Duration::minutes(15)));
    }

    #[tokio::test]
    async fn set_prompt_only_for_live_dialog_with_nonce() {
        let db = db().await;
        let mut conn = db.conn().await.unwrap();
        with_chat(&mut conn).await;
        let expires = now() + Duration::minutes(10);
        upsert(&mut conn, &row(USER, "AAAAAAAA", expires))
            .await
            .unwrap();
        assert!(!set_prompt(&mut conn, CHAT, USER, "BBBBBBBB", 5, now())
            .await
            .unwrap());
        assert!(!set_prompt(&mut conn, CHAT, USER, "AAAAAAAA", 5, expires)
            .await
            .unwrap());
        assert!(set_prompt(&mut conn, CHAT, USER, "AAAAAAAA", 5, now())
            .await
            .unwrap());
        let stored = get(&mut conn, CHAT, USER).await.unwrap().unwrap();
        assert_eq!(stored.prompt_message_id, Some(5));
    }

    #[tokio::test]
    async fn take_is_single_use_and_checks_nonce_and_expiry() {
        let db = db().await;
        let mut conn = db.conn().await.unwrap();
        with_chat(&mut conn).await;
        let expires = now() + Duration::minutes(10);
        upsert(&mut conn, &row(USER, "AAAAAAAA", expires))
            .await
            .unwrap();
        assert_eq!(
            take(&mut conn, CHAT, USER, "BBBBBBBB", now())
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            take(&mut conn, CHAT, USER, "AAAAAAAA", expires)
                .await
                .unwrap(),
            None
        );
        let taken = take(&mut conn, CHAT, USER, "AAAAAAAA", now())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(taken.nonce, "AAAAAAAA");
        assert_eq!(
            take(&mut conn, CHAT, USER, "AAAAAAAA", now())
                .await
                .unwrap(),
            None
        );
        assert_eq!(get(&mut conn, CHAT, USER).await.unwrap(), None);
    }

    #[tokio::test]
    async fn delete_returns_removed_row() {
        let db = db().await;
        let mut conn = db.conn().await.unwrap();
        with_chat(&mut conn).await;
        upsert(&mut conn, &row(USER, "AAAAAAAA", now()))
            .await
            .unwrap();
        let removed = delete(&mut conn, CHAT, USER).await.unwrap().unwrap();
        assert_eq!(removed.nonce, "AAAAAAAA");
        assert_eq!(delete(&mut conn, CHAT, USER).await.unwrap(), None);
    }

    #[tokio::test]
    async fn delete_expired_removes_only_expired_rows() {
        let db = db().await;
        let mut conn = db.conn().await.unwrap();
        with_chat(&mut conn).await;
        upsert(&mut conn, &row(1, "AAAAAAAA", now() - Duration::seconds(1)))
            .await
            .unwrap();
        upsert(&mut conn, &row(2, "BBBBBBBB", now())).await.unwrap();
        upsert(&mut conn, &row(3, "CCCCCCCC", now() + Duration::seconds(1)))
            .await
            .unwrap();
        assert_eq!(delete_expired(&mut conn, now()).await.unwrap(), 2);
        assert_eq!(get(&mut conn, CHAT, 1).await.unwrap(), None);
        assert_eq!(get(&mut conn, CHAT, 2).await.unwrap(), None);
        assert!(get(&mut conn, CHAT, 3).await.unwrap().is_some());
        assert_eq!(delete_expired(&mut conn, now()).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn dialogs_cascade_on_chat_delete() {
        let db = db().await;
        let mut conn = db.conn().await.unwrap();
        with_chat(&mut conn).await;
        let expires = now() + Duration::minutes(10);
        upsert(&mut conn, &row(1, "AAAAAAAA", expires))
            .await
            .unwrap();
        upsert(&mut conn, &row(2, "BBBBBBBB", expires))
            .await
            .unwrap();
        sqlx::query("DELETE FROM chats WHERE chat_id = ?")
            .bind(CHAT)
            .execute(&mut *conn)
            .await
            .unwrap();
        assert_eq!(get(&mut conn, CHAT, 1).await.unwrap(), None);
        assert_eq!(get(&mut conn, CHAT, 2).await.unwrap(), None);
    }
}
