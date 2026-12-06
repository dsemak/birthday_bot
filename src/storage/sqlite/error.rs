//! Mapping of SQLx errors to [`StorageError`].

use sqlx::migrate::MigrateError;

use crate::storage::{ConstraintKind, StorageError};

/// Maps a constraint violation to [`StorageError::Constraint`], anything else
/// to [`StorageError::Query`].
pub fn query_error(error: sqlx::Error) -> StorageError {
    let kind = match &error {
        sqlx::Error::Database(db) => db
            .code()
            .and_then(|code| code.parse::<i32>().ok())
            .and_then(constraint_kind),
        _ => None,
    };
    match kind {
        Some(kind) => StorageError::Constraint {
            kind,
            source: Box::new(error),
        },
        None => StorageError::Query(Box::new(error)),
    }
}

/// The database could not be opened or checked at open.
pub fn open_error(error: sqlx::Error) -> StorageError {
    StorageError::Open(Box::new(error))
}

/// Applying or inspecting the migrations failed.
pub fn migrate_error(error: MigrateError) -> StorageError {
    StorageError::Migrate(Box::new(error))
}

/// Classifies an SQLite extended result code; `None` if not a constraint
/// violation.
const fn constraint_kind(code: i32) -> Option<ConstraintKind> {
    match code {
        2067 => Some(ConstraintKind::Unique),
        1555 => Some(ConstraintKind::PrimaryKey),
        787 => Some(ConstraintKind::ForeignKey),
        275 => Some(ConstraintKind::Check),
        1299 => Some(ConstraintKind::NotNull),
        _ if code & 0xff == 19 => Some(ConstraintKind::Other),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::AppError;
    use crate::storage::chats::{ChatDefaults, ChatKind};
    use crate::storage::test_util::{db, now};

    #[tokio::test]
    async fn constraint_kinds_are_distinguished() {
        let db = db().await;
        let mut tx = db.write_tx().await.unwrap();
        // FOREIGN KEY: a record in a chat without a row.
        let fk = sqlx::query("INSERT INTO notify_offsets (chat_id, days_before) VALUES (42, 0)")
            .execute(&mut *tx)
            .await
            .map_err(query_error)
            .unwrap_err();
        assert_eq!(
            crate::storage::test_util::constraint_kind(&fk),
            Some(ConstraintKind::ForeignKey)
        );
        crate::storage::sqlite::chats::ensure_chat(
            &mut tx,
            42,
            ChatKind::Private,
            None,
            &ChatDefaults::default(),
            now(),
        )
        .await
        .unwrap();
        // PRIMARY KEY: the offset row already exists.
        let pk = sqlx::query("INSERT INTO notify_offsets (chat_id, days_before) VALUES (42, 0)")
            .execute(&mut *tx)
            .await
            .map_err(query_error)
            .unwrap_err();
        assert_eq!(
            crate::storage::test_util::constraint_kind(&pk),
            Some(ConstraintKind::PrimaryKey)
        );
        // CHECK: an offset outside {0,1,3,7}.
        let check = sqlx::query("INSERT INTO notify_offsets (chat_id, days_before) VALUES (42, 2)")
            .execute(&mut *tx)
            .await
            .map_err(query_error)
            .unwrap_err();
        assert_eq!(
            crate::storage::test_util::constraint_kind(&check),
            Some(ConstraintKind::Check)
        );
        // UNIQUE: the idempotency key of delivery_items.
        for sql in [
            "INSERT INTO birthdays (id, chat_id, name, name_key, day, month, source, date_set_at, \
             created_at, updated_at) VALUES (1, 42, 'A', 'a', 1, 1, 'input', 0, 0, 0)",
            "INSERT INTO deliveries (id, chat_id, slot_date, due_at, status, created_at, updated_at) \
             VALUES (1, 42, '2026-01-01', 0, 'sent', 0, 0)",
        ] {
            sqlx::query(sql).execute(&mut *tx).await.unwrap();
        }
        for expected in [None, Some(ConstraintKind::Unique)] {
            let result = sqlx::query(
                "INSERT INTO delivery_items (delivery_id, chat_id, birthday_id, occurrence_date, \
                 days_before) VALUES (1, 42, 1, '2026-01-01', 0)",
            )
            .execute(&mut *tx)
            .await
            .map_err(query_error);
            assert_eq!(
                result
                    .err()
                    .and_then(|e| crate::storage::test_util::constraint_kind(&e)),
                expected
            );
        }
        // NOT NULL.
        let not_null = sqlx::query("INSERT INTO meta (key, value) VALUES ('k', NULL)")
            .execute(&mut *tx)
            .await
            .map_err(query_error)
            .unwrap_err();
        assert_eq!(
            crate::storage::test_util::constraint_kind(&not_null),
            Some(ConstraintKind::NotNull)
        );
    }

    #[tokio::test]
    async fn foreign_key_violation_is_internal_not_duplicate() {
        let db = db().await;
        let mut conn = db.conn().await.unwrap();
        let error = sqlx::query("INSERT INTO notify_offsets (chat_id, days_before) VALUES (7, 0)")
            .execute(&mut *conn)
            .await
            .map_err(query_error)
            .unwrap_err();
        let app = AppError::from_storage(error);
        let AppError::Internal(internal) = app else {
            panic!("FK violation must be internal: {app:?}");
        };
        assert_eq!(internal.context(), "storage.constraint.foreign_key");
    }

    #[test]
    fn extended_codes_map_to_kinds() {
        assert_eq!(constraint_kind(2067), Some(ConstraintKind::Unique));
        assert_eq!(constraint_kind(1555), Some(ConstraintKind::PrimaryKey));
        assert_eq!(constraint_kind(787), Some(ConstraintKind::ForeignKey));
        assert_eq!(constraint_kind(275), Some(ConstraintKind::Check));
        assert_eq!(constraint_kind(1299), Some(ConstraintKind::NotNull));
        assert_eq!(constraint_kind(19), Some(ConstraintKind::Other));
        assert_eq!(constraint_kind(5), None, "SQLITE_BUSY");
        assert_eq!(constraint_kind(1), None);
    }
}
