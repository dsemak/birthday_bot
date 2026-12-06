//! SQL of the key-value table `meta`.

use chrono::{DateTime, Utc};
use sqlx::SqliteConnection;

use super::error::query_error;
use crate::storage::meta::MetaKey;
use crate::storage::{unix_ts, StorageError};

/// Reads a value; `None` if the key is not set.
pub async fn get(
    conn: &mut SqliteConnection,
    key: MetaKey,
) -> Result<Option<String>, StorageError> {
    let value: Option<String> = sqlx::query_scalar("SELECT value FROM meta WHERE key = ?")
        .bind(key.as_str())
        .fetch_optional(&mut *conn)
        .await
        .map_err(query_error)?;
    Ok(value)
}

/// Inserts or replaces a value.
pub async fn set(
    conn: &mut SqliteConnection,
    key: MetaKey,
    value: &str,
) -> Result<(), StorageError> {
    sqlx::query(
        "INSERT INTO meta (key, value) VALUES (?, ?) \
         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
    )
    .bind(key.as_str())
    .bind(value)
    .execute(&mut *conn)
    .await
    .map_err(query_error)?;
    Ok(())
}

/// Removes a key; returns `true` if it was set.
pub async fn delete(conn: &mut SqliteConnection, key: MetaKey) -> Result<bool, StorageError> {
    let affected = sqlx::query("DELETE FROM meta WHERE key = ?")
        .bind(key.as_str())
        .execute(&mut *conn)
        .await
        .map_err(query_error)?
        .rows_affected();
    Ok(affected == 1)
}

/// Reads a unix-seconds timestamp; a non-integer is [`StorageError::CorruptValue`].
pub async fn get_time(
    conn: &mut SqliteConnection,
    key: MetaKey,
) -> Result<Option<DateTime<Utc>>, StorageError> {
    let Some(value) = get(conn, key).await? else {
        return Ok(None);
    };
    let corrupt = || StorageError::CorruptValue {
        column: "meta.value",
    };
    let seconds: i64 = value.parse().map_err(|_| corrupt())?;
    DateTime::from_timestamp(seconds, 0)
        .map(Some)
        .ok_or_else(corrupt)
}

/// Stores a timestamp as unix seconds.
pub async fn set_time(
    conn: &mut SqliteConnection,
    key: MetaKey,
    time: DateTime<Utc>,
) -> Result<(), StorageError> {
    set(conn, key, &unix_ts(time).to_string()).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::test_util::{db, now};

    #[tokio::test]
    async fn meta_set_get_overwrite_delete() {
        let db = db().await;
        let mut conn = db.conn().await.unwrap();
        assert_eq!(
            get(&mut conn, MetaKey::LastBackupError).await.unwrap(),
            None
        );
        set(&mut conn, MetaKey::LastBackupError, "io")
            .await
            .unwrap();
        set(&mut conn, MetaKey::LastBackupError, "disk_full")
            .await
            .unwrap();
        assert_eq!(
            get(&mut conn, MetaKey::LastBackupError)
                .await
                .unwrap()
                .as_deref(),
            Some("disk_full")
        );
        assert!(delete(&mut conn, MetaKey::LastBackupError).await.unwrap());
        assert!(!delete(&mut conn, MetaKey::LastBackupError).await.unwrap());
        assert_eq!(
            get(&mut conn, MetaKey::LastBackupError).await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn meta_times_round_trip_and_keys_are_independent() {
        let db = db().await;
        let mut conn = db.conn().await.unwrap();
        set_time(&mut conn, MetaKey::LastTickAt, now())
            .await
            .unwrap();
        assert_eq!(
            get_time(&mut conn, MetaKey::LastTickAt).await.unwrap(),
            Some(now())
        );
        assert_eq!(
            get_time(&mut conn, MetaKey::LastBackupAt).await.unwrap(),
            None
        );
        assert_eq!(
            get(&mut conn, MetaKey::LastTickAt)
                .await
                .unwrap()
                .as_deref(),
            Some("1773489600")
        );
    }

    #[tokio::test]
    async fn meta_bad_time_is_corrupt_value() {
        let db = db().await;
        let mut conn = db.conn().await.unwrap();
        set(&mut conn, MetaKey::LastBackupAt, "yesterday")
            .await
            .unwrap();
        let error = get_time(&mut conn, MetaKey::LastBackupAt)
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            StorageError::CorruptValue {
                column: "meta.value"
            }
        ));
    }
}
