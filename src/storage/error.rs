//! Backend-neutral errors of the storage.

use std::io;
use std::path::PathBuf;

use thiserror::Error;

use crate::domain::QuotaError;
use crate::error::{AppError, UserError};

/// Error of a storage backend kept as the source of a [`StorageError`].
pub type BackendError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// Kind of a violated constraint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConstraintKind {
    /// A unique constraint.
    Unique,
    /// A primary key.
    PrimaryKey,
    /// A foreign key.
    ForeignKey,
    /// A `CHECK` constraint.
    Check,
    /// A `NOT NULL` constraint.
    NotNull,
    /// Any other constraint.
    Other,
}

impl ConstraintKind {
    /// Stable code for logs, e.g. `foreign_key`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unique => "unique",
            Self::PrimaryKey => "primary_key",
            Self::ForeignKey => "foreign_key",
            Self::Check => "check",
            Self::NotNull => "not_null",
            Self::Other => "other",
        }
    }

    const fn context(self) -> &'static str {
        match self {
            Self::Unique => "storage.constraint.unique",
            Self::PrimaryKey => "storage.constraint.primary_key",
            Self::ForeignKey => "storage.constraint.foreign_key",
            Self::Check => "storage.constraint.check",
            Self::NotNull => "storage.constraint.not_null",
            Self::Other => "storage.constraint.other",
        }
    }
}

/// Error of the storage layer. `Display` is static text only: stored values
/// and backend messages may hold personal data.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum StorageError {
    /// The database file is required but does not exist.
    #[error("database file does not exist")]
    DatabaseMissing {
        /// Path that was looked up.
        path: PathBuf,
    },
    /// A file system operation on the database failed.
    #[error("file system error during {context}")]
    Io {
        /// Static description of the operation.
        context: &'static str,
        /// The I/O error.
        #[source]
        source: io::Error,
    },
    /// The database could not be opened.
    #[error("cannot open database")]
    Open(#[source] BackendError),
    /// Migration failed, or an applied migration is unknown to this binary.
    #[error("database migration failed")]
    Migrate(#[source] BackendError),
    /// A constraint was violated.
    #[error("{} constraint violated", kind.as_str())]
    Constraint {
        /// Which constraint.
        kind: ConstraintKind,
        /// The original error.
        #[source]
        source: BackendError,
    },
    /// Any other database error.
    #[error("database query failed")]
    Query(#[source] BackendError),
    /// A stored value cannot be decoded into its Rust type.
    #[error("stored value of {column} is invalid")]
    CorruptValue {
        /// Table and column, e.g. `chats.timezone`.
        column: &'static str,
    },
    /// The requested row does not exist (or not in this chat).
    #[error("row not found")]
    NotFound,
    /// The record is `needs_review` and must not be delivered.
    #[error("record is not deliverable")]
    NotDeliverable,
    /// A quota would be exceeded.
    #[error(transparent)]
    Quota(QuotaError),
}

impl StorageError {
    /// Static context used as `error_code` for internal errors.
    pub fn context(&self) -> &'static str {
        match self {
            Self::DatabaseMissing { .. } => "storage.database_missing",
            Self::Io { .. } => "storage.io",
            Self::Open(_) => "storage.open",
            Self::Migrate(_) => "storage.migrate",
            Self::Constraint { kind, .. } => kind.context(),
            Self::Query(_) => "storage.query",
            Self::CorruptValue { .. } => "storage.corrupt_value",
            Self::NotFound => "storage.not_found",
            Self::NotDeliverable => "storage.not_deliverable",
            Self::Quota(_) => "storage.quota",
        }
    }
}

impl AppError {
    /// Maps a storage error. Only `NotFound` and `Quota` reach the user;
    /// everything else becomes an internal error.
    pub fn from_storage(error: StorageError) -> Self {
        match error {
            StorageError::NotFound => AppError::User(UserError::NotFound),
            StorageError::Quota(quota) => AppError::User(quota_to_user(quota)),
            other => AppError::internal(other.context(), other),
        }
    }
}

fn quota_to_user(quota: QuotaError) -> UserError {
    match quota {
        QuotaError::ChatFull { max }
        | QuotaError::HourlyLimit { max }
        | QuotaError::ImportExceedsChat { max, .. }
        | QuotaError::TooManyRows { max, .. } => UserError::LimitReached { limit: max },
        QuotaError::FileTooLarge { max, .. } => UserError::FileTooLarge { max_bytes: max },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quota_errors_become_user_errors() {
        let app = AppError::from_storage(StorageError::Quota(QuotaError::ChatFull { max: 500 }));
        assert!(matches!(
            app,
            AppError::User(UserError::LimitReached { limit: 500 })
        ));
        let app = AppError::from_storage(StorageError::NotFound);
        assert!(matches!(app, AppError::User(UserError::NotFound)));
        let app = AppError::from_storage(StorageError::CorruptValue {
            column: "chats.timezone",
        });
        assert!(matches!(app, AppError::Internal(_)));
    }

    #[test]
    fn storage_error_display_is_static() {
        let error = StorageError::CorruptValue {
            column: "birthdays.day",
        };
        assert_eq!(
            error.to_string(),
            "stored value of birthdays.day is invalid"
        );
        let error = StorageError::Constraint {
            kind: ConstraintKind::Check,
            source: Box::new(io::Error::other("CHECK failed for Zyxwvut")),
        };
        assert_eq!(error.to_string(), "check constraint violated");
    }
}
