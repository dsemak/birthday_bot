//! SQL of the change journal.

use chrono::{DateTime, Utc};
use sqlx::SqliteConnection;

use super::error::query_error;
use crate::storage::change_log::{ChangeAction, ChangeLogEntry};
use crate::storage::{unix_ts, StorageError};

#[derive(sqlx::FromRow)]
struct EntryRow {
    id: i64,
    ts: i64,
    chat_id: i64,
    actor_user_id: Option<i64>,
    action: String,
    entity_id: Option<i64>,
}

impl TryFrom<EntryRow> for ChangeLogEntry {
    type Error = StorageError;

    fn try_from(row: EntryRow) -> Result<Self, Self::Error> {
        Ok(Self {
            id: row.id,
            ts: row.ts,
            chat_id: row.chat_id,
            actor_user_id: row.actor_user_id,
            action: row.action.parse().map_err(|_| StorageError::CorruptValue {
                column: "change_log.action",
            })?,
            entity_id: row.entity_id,
        })
    }
}

/// Writes one journal row; call it inside the mutating transaction.
pub async fn record(
    conn: &mut SqliteConnection,
    chat_id: i64,
    actor_user_id: Option<i64>,
    action: ChangeAction,
    entity_id: Option<i64>,
    now: DateTime<Utc>,
) -> Result<(), StorageError> {
    sqlx::query(
        "INSERT INTO change_log (ts, chat_id, actor_user_id, action, entity_id) \
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(unix_ts(now))
    .bind(chat_id)
    .bind(actor_user_id)
    .bind(action.as_str())
    .bind(entity_id)
    .execute(&mut *conn)
    .await
    .map_err(query_error)?;
    Ok(())
}

/// Journal rows of a chat, newest first, at most `limit`.
pub async fn list_for_chat(
    conn: &mut SqliteConnection,
    chat_id: i64,
    limit: u32,
) -> Result<Vec<ChangeLogEntry>, StorageError> {
    let rows: Vec<EntryRow> = sqlx::query_as(
        "SELECT id, ts, chat_id, actor_user_id, action, entity_id FROM change_log \
         WHERE chat_id = ? ORDER BY ts DESC, id DESC LIMIT ?",
    )
    .bind(chat_id)
    .bind(i64::from(limit))
    .fetch_all(&mut *conn)
    .await
    .map_err(query_error)?;
    rows.into_iter().map(ChangeLogEntry::try_from).collect()
}

/// Deletes rows with `ts < cutoff`; returns how many.
pub async fn delete_older_than(
    conn: &mut SqliteConnection,
    cutoff: DateTime<Utc>,
) -> Result<u64, StorageError> {
    let result = sqlx::query("DELETE FROM change_log WHERE ts < ?")
        .bind(unix_ts(cutoff))
        .execute(&mut *conn)
        .await
        .map_err(query_error)?;
    Ok(result.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::change_log::retention_cutoff;
    use crate::storage::chats::{ChatDefaults, ChatKind};
    use crate::storage::sqlite::chats::ensure_chat;
    use crate::storage::test_util::{db, now};
    use chrono::Duration;

    #[tokio::test]
    async fn schema_has_no_personal_data_columns() {
        let db = db().await;
        let mut conn = db.conn().await.unwrap();
        let columns: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('change_log') ORDER BY cid")
                .fetch_all(&mut *conn)
                .await
                .unwrap();
        assert_eq!(
            columns,
            [
                "id",
                "ts",
                "chat_id",
                "actor_user_id",
                "action",
                "entity_id"
            ]
        );
        for forbidden in ["name", "username", "day", "month", "year", "notes", "text"] {
            assert!(
                !columns.iter().any(|c| c.contains(forbidden)),
                "{forbidden}"
            );
        }
    }

    #[tokio::test]
    async fn record_is_rolled_back_with_the_transaction() {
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
        tx.commit().await.unwrap();

        let mut tx = db.write_tx().await.unwrap();
        record(&mut tx, 1, Some(42), ChangeAction::Settings, None, now())
            .await
            .unwrap();
        tx.rollback().await.unwrap();
        let mut conn = db.conn().await.unwrap();
        assert_eq!(list_for_chat(&mut conn, 1, 100).await.unwrap().len(), 0);
        drop(conn);

        let mut tx = db.write_tx().await.unwrap();
        record(&mut tx, 1, None, ChangeAction::Notifications, None, now())
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let mut conn = db.conn().await.unwrap();
        let entries = list_for_chat(&mut conn, 1, 10).await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].action, ChangeAction::Notifications);
        assert_eq!(entries[0].actor_user_id, None);
        assert_eq!(entries[0].ts, unix_ts(now()));
    }

    #[tokio::test]
    async fn record_needs_existing_chat() {
        let db = db().await;
        let mut tx = db.write_tx().await.unwrap();
        let error = record(&mut tx, 404, Some(1), ChangeAction::Add, Some(1), now())
            .await
            .unwrap_err();
        assert_eq!(
            crate::storage::test_util::constraint_kind(&error),
            Some(crate::storage::ConstraintKind::ForeignKey)
        );
    }

    #[tokio::test]
    async fn retention_removes_day_91_and_keeps_day_89() {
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
        let old = now() - Duration::days(91);
        let recent = now() - Duration::days(89);
        record(&mut tx, 1, Some(1), ChangeAction::Add, Some(1), old)
            .await
            .unwrap();
        record(&mut tx, 1, Some(1), ChangeAction::Edit, Some(1), recent)
            .await
            .unwrap();
        let removed = delete_older_than(&mut tx, retention_cutoff(now()))
            .await
            .unwrap();
        assert_eq!(removed, 1);
        let left = list_for_chat(&mut tx, 1, 10).await.unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].action, ChangeAction::Edit);
    }

    #[tokio::test]
    async fn list_for_chat_narrows_by_chat_and_orders_newest_first() {
        let db = db().await;
        let mut tx = db.write_tx().await.unwrap();
        for chat in [1, 2] {
            ensure_chat(
                &mut tx,
                chat,
                ChatKind::Group,
                None,
                &ChatDefaults::default(),
                now(),
            )
            .await
            .unwrap();
        }
        record(&mut tx, 1, Some(1), ChangeAction::Add, Some(10), now())
            .await
            .unwrap();
        record(
            &mut tx,
            1,
            Some(1),
            ChangeAction::Delete,
            Some(10),
            now() + Duration::seconds(1),
        )
        .await
        .unwrap();
        record(&mut tx, 2, Some(2), ChangeAction::Import, None, now())
            .await
            .unwrap();
        let entries = list_for_chat(&mut tx, 1, 10).await.unwrap();
        let actions: Vec<ChangeAction> = entries.iter().map(|e| e.action).collect();
        assert_eq!(actions, [ChangeAction::Delete, ChangeAction::Add]);
        assert!(entries.iter().all(|e| e.chat_id == 1));
        assert_eq!(list_for_chat(&mut tx, 1, 1).await.unwrap().len(), 1);
        assert_eq!(list_for_chat(&mut tx, 2, 100).await.unwrap().len(), 1);
    }
}
