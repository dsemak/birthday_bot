//! Application error type.
//!
//! [`AppError::User`] is localized and shown to the user;
//! [`AppError::Internal`] is shown only as an incident code. Neither kind
//! prints personal data: internal errors log a static context and the
//! source's type name, never the source text.

use std::error::Error as StdError;
use std::fmt;

use thiserror::Error;

/// Error returned by handlers and services.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum AppError {
    /// Expected error, localized and shown to the user.
    #[error(transparent)]
    User(UserError),
    /// Unexpected error; the user sees only an incident code.
    #[error(transparent)]
    Internal(InternalError),
}

impl AppError {
    /// Wraps `source` into [`AppError::Internal`] with a static `context`.
    pub fn internal<E>(context: &'static str, source: E) -> Self
    where
        E: StdError + Send + Sync + 'static,
    {
        Self::Internal(InternalError::new(context, source))
    }

    /// Converts the error into what may be shown to the user.
    ///
    /// Internal errors are logged under a fresh [`IncidentCode`] first.
    pub fn into_user_facing(self) -> UserFacing {
        match self {
            Self::User(error) => UserFacing::Error(error),
            Self::Internal(error) => {
                let code = IncidentCode::generate();
                error.log(code);
                UserFacing::Incident(code)
            }
        }
    }
}

/// What may be shown to the user for an [`AppError`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserFacing {
    /// Localize and show this error.
    Error(UserError),
    /// Show "Internal error (code …)" with this code.
    Incident(IncidentCode),
}

/// Expected, user-visible error without personal data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Error)]
#[non_exhaustive]
pub enum UserError {
    /// Input failed validation; carries the reason, never the input itself.
    #[error("invalid input")]
    InvalidInput(crate::domain::InputError),
    /// Record does not exist (in this chat).
    #[error("record not found")]
    NotFound,
    /// A quota was reached.
    #[error("limit of {limit} reached")]
    LimitReached {
        /// Configured limit.
        limit: u32,
    },
    /// Unknown or outdated callback data.
    #[error("stale button")]
    StaleButton,
    /// The dialog expired or was replaced.
    #[error("dialog expired")]
    DialogExpired,
    /// Uploaded file is too large.
    #[error("file too large, at most {max_bytes} bytes")]
    FileTooLarge {
        /// Configured maximum size in bytes.
        max_bytes: u64,
    },
}

impl UserError {
    /// Stable code for the `error_code` log field.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidInput(_) => "invalid_input",
            Self::NotFound => "not_found",
            Self::LimitReached { .. } => "limit_reached",
            Self::StaleButton => "stale_button",
            Self::DialogExpired => "dialog_expired",
            Self::FileTooLarge { .. } => "file_too_large",
        }
    }
}

/// Unexpected error whose text is never shown to the user.
///
/// `Display` prints only the static context.
pub struct InternalError {
    context: &'static str,
    source_type: &'static str,
    source: Option<Box<dyn StdError + Send + Sync + 'static>>,
}

impl InternalError {
    /// Creates an internal error with a static `context`.
    pub fn new<E>(context: &'static str, source: E) -> Self
    where
        E: StdError + Send + Sync + 'static,
    {
        Self {
            context,
            source_type: std::any::type_name::<E>(),
            source: Some(Box::new(source)),
        }
    }

    /// Creates an internal error without a source, e.g. a broken invariant.
    pub const fn message(context: &'static str) -> Self {
        Self {
            context,
            source_type: "none",
            source: None,
        }
    }

    /// Static context, e.g. `"storage.add_birthday"`.
    pub const fn context(&self) -> &'static str {
        self.context
    }

    /// Logs the error at `error` level without personal data.
    pub fn log(&self, code: IncidentCode) {
        tracing::error!(
            event = "internal_error",
            incident = %code,
            error_code = self.context,
            source_type = self.source_type,
            "internal error"
        );
    }
}

impl fmt::Display for InternalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "internal error in {}", self.context)
    }
}

impl fmt::Debug for InternalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The source is not printed: its text may contain personal data.
        f.debug_struct("InternalError")
            .field("context", &self.context)
            .field("source_type", &self.source_type)
            .finish_non_exhaustive()
    }
}

impl StdError for InternalError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        self.source
            .as_deref()
            .map(|source| source as &(dyn StdError + 'static))
    }
}

/// Incident code shown instead of an internal error: 8 lowercase hex chars.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct IncidentCode(u32);

impl IncidentCode {
    /// Generates a random code.
    pub fn generate() -> Self {
        Self(rand::random())
    }
}

impl fmt::Display for IncidentCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:08x}", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{DateError, InputError, NameError};
    use crate::logging::{LogCapture, LogFormat};

    /// Source error whose text imitates leaked personal data.
    #[derive(Debug, Error)]
    #[error("constraint failed for name Zyxwvut Qponml born 1987-03-14")]
    struct LeakySource;

    #[test]
    fn incident_code_is_eight_lowercase_hex_chars() {
        assert_eq!(IncidentCode(0).to_string(), "00000000");
        assert_eq!(IncidentCode(0xDEAD_BEEF).to_string(), "deadbeef");
        for _ in 0..100 {
            let text = IncidentCode::generate().to_string();
            assert_eq!(text.len(), 8);
            assert!(text
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        }
    }

    #[test]
    fn internal_error_display_hides_source_text() {
        let error = AppError::internal("storage.add_birthday", LeakySource);
        let display = error.to_string();
        let debug = format!("{error:?}");
        for text in [&display, &debug] {
            assert!(!text.contains("Zyxwvut"), "{text}");
            assert!(!text.contains("1987"), "{text}");
        }
        assert_eq!(display, "internal error in storage.add_birthday");
    }

    #[test]
    fn internal_error_keeps_source_for_error_chain() {
        let error = InternalError::new("telegram.send", LeakySource);
        assert!(error.source().is_some());
        assert!(error.source_type.ends_with("LeakySource"));
        assert_eq!(error.context(), "telegram.send");
        let bare = InternalError::message("invariant.empty_page");
        assert!(bare.source().is_none());
        assert_eq!(bare.source_type, "none");
    }

    #[test]
    fn internal_error_reaches_user_only_as_incident_code() {
        let capture = LogCapture::new();
        let facing = capture.in_scope(LogFormat::Text, tracing::Level::TRACE, || {
            AppError::internal("storage.add_birthday", LeakySource).into_user_facing()
        });
        let UserFacing::Incident(code) = facing else {
            panic!("internal error must become an incident code: {facing:?}");
        };
        let logs = capture.contents();
        assert!(logs.contains(&code.to_string()), "{logs}");
        assert!(logs.contains("internal_error"), "{logs}");
        assert!(logs.contains("storage.add_birthday"), "{logs}");
        // The source text is not logged either: it may hold personal data.
        assert!(!logs.contains("Zyxwvut"), "{logs}");
        assert!(!logs.contains("1987"), "{logs}");
    }

    #[test]
    fn user_error_is_passed_through_for_localization() {
        let capture = LogCapture::new();
        let facing = capture.in_scope(LogFormat::Text, tracing::Level::TRACE, || {
            AppError::User(UserError::LimitReached { limit: 500 }).into_user_facing()
        });
        assert_eq!(
            facing,
            UserFacing::Error(UserError::LimitReached { limit: 500 })
        );
        assert!(capture.contents().is_empty());
    }

    #[test]
    fn each_incident_gets_a_fresh_code() {
        let capture = LogCapture::new();
        let codes: Vec<UserFacing> =
            capture.in_scope(LogFormat::Text, tracing::Level::INFO, || {
                (0..16)
                    .map(|_| AppError::Internal(InternalError::message("bug")))
                    .map(AppError::into_user_facing)
                    .collect()
            });
        let mut unique = codes.clone();
        unique.dedup();
        assert!(unique.len() > 1, "codes must be random: {codes:?}");
    }

    #[test]
    fn invalid_input_keeps_specific_reason() {
        let date = DateError::DayOutOfRange { day: 31, month: 2 };
        let error = AppError::User(UserError::InvalidInput(InputError::Date(date)));
        let UserFacing::Error(UserError::InvalidInput(InputError::Date(reason))) =
            error.into_user_facing()
        else {
            panic!("the date error must reach the handler layer");
        };
        assert_eq!(reason, DateError::DayOutOfRange { day: 31, month: 2 });
        let user = UserError::InvalidInput(InputError::Name(NameError::Url));
        assert_eq!(user.code(), "invalid_input");
        assert_eq!(
            user,
            UserError::InvalidInput(InputError::Name(NameError::Url))
        );
        // Neither Debug nor Display prints the parsed numbers.
        let user = UserError::InvalidInput(InputError::Date(date));
        for text in [format!("{user:?}"), user.to_string()] {
            assert!(!text.contains("31"), "{text}");
        }
    }

    #[test]
    fn user_error_codes_are_stable_and_distinct() {
        let all = [
            UserError::InvalidInput(InputError::Empty),
            UserError::NotFound,
            UserError::LimitReached { limit: 1 },
            UserError::StaleButton,
            UserError::DialogExpired,
            UserError::FileTooLarge { max_bytes: 1 },
        ];
        let mut codes: Vec<&str> = all.iter().map(UserError::code).collect();
        assert!(codes
            .iter()
            .all(|code| code.chars().all(|c| c.is_ascii_lowercase() || c == '_')));
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(codes.len(), all.len());
    }
}
