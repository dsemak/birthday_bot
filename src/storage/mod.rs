//! Storage: the single source of truth of the bot.
//!
//! The rest of the bot reaches the database only through [`Storage`],
//! [`Transaction`] and the per-area repository traits; [`sqlite`] is the
//! only backend.

pub mod birthdays;
pub mod change_log;
pub mod chats;
pub mod deliveries;
pub mod dialogs;
mod error;
pub mod meta;
mod repository;
pub mod sqlite;

use chrono::{DateTime, Utc};

pub use error::{ConstraintKind, StorageError};
pub use repository::*;

/// Unix seconds of `time` (the storage representation of instants).
pub fn unix_ts(time: DateTime<Utc>) -> i64 {
    time.timestamp()
}

#[cfg(test)]
pub mod test_util {
    //! Helpers shared by the storage tests.

    use std::path::Path;

    use chrono::{DateTime, Utc};

    use super::sqlite::{OpenMode, SqliteStorage};
    use super::{ConstraintKind, Storage, StorageError};

    /// Fixed "now" of the tests: 2026-03-14 12:00:00 UTC.
    pub fn now() -> DateTime<Utc> {
        DateTime::from_timestamp(1_773_489_600, 0).unwrap()
    }

    /// Migrated in-memory database.
    pub async fn db() -> SqliteStorage {
        let db = SqliteStorage::open_in_memory().await.unwrap();
        db.migrate().await.unwrap();
        db
    }

    /// Migrated file database in `dir`, for tests that need several connections.
    pub async fn file_db(dir: &Path) -> SqliteStorage {
        let db = SqliteStorage::open(&dir.join("bot.sqlite"), OpenMode::CreateIfMissing)
            .await
            .unwrap();
        db.migrate().await.unwrap();
        db
    }

    /// The constraint kind of `error` if it is a constraint violation.
    pub fn constraint_kind(error: &StorageError) -> Option<ConstraintKind> {
        match error {
            StorageError::Constraint { kind, .. } => Some(*kind),
            _ => None,
        }
    }
}
