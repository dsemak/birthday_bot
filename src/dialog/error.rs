//! Error of a dialog operation and its mapping to the application error.

use thiserror::Error;

use crate::error::{AppError, UserError};
use crate::storage::StorageError;

/// Error of a dialog operation.
///
/// `Display` is static and never contains the payload.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum DialogError {
    /// The storage layer failed.
    #[error(transparent)]
    Storage(StorageError),
    /// The encoded payload is larger than
    /// [`MAX_PAYLOAD_BYTES`](crate::storage::dialogs::MAX_PAYLOAD_BYTES).
    #[error("dialog payload is too large")]
    PayloadTooLarge,
    /// The payload could not be serialized.
    #[error("dialog payload cannot be encoded")]
    Encode,
    /// A stored dialog cannot be decoded. The source error is dropped because a
    /// JSON error may quote the payload.
    #[error("stored dialog in {column} is invalid")]
    Corrupt {
        /// Column that failed to decode, e.g. `dialogs.payload`.
        column: &'static str,
    },
    /// The dialog was replaced, cancelled or expired before this step.
    #[error("dialog was replaced, cancelled or expired")]
    Gone,
}

impl DialogError {
    /// Static context used as `error_code` for internal errors.
    pub fn context(&self) -> &'static str {
        match self {
            Self::Storage(error) => error.context(),
            Self::PayloadTooLarge => "dialog.payload_too_large",
            Self::Encode => "dialog.encode",
            Self::Corrupt { .. } => "dialog.corrupt",
            Self::Gone => "dialog.gone",
        }
    }
}

impl AppError {
    /// Maps a dialog error; [`DialogError::Gone`] becomes [`UserError::DialogExpired`].
    pub fn from_dialog(error: DialogError) -> Self {
        match error {
            DialogError::Gone => AppError::User(UserError::DialogExpired),
            DialogError::Storage(storage) => AppError::from_storage(storage),
            other => AppError::internal(other.context(), other),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gone_maps_to_dialog_expired_user_error() {
        match AppError::from_dialog(DialogError::Gone) {
            AppError::User(UserError::DialogExpired) => {}
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            AppError::from_dialog(DialogError::PayloadTooLarge),
            AppError::Internal(_)
        ));
    }
}
