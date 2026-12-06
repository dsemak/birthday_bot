//! Telegram usernames: `^[A-Za-z0-9_]{5,32}$`, stored without `@`.

use std::fmt;

use thiserror::Error;

use super::limits::{USERNAME_MAX_LEN, USERNAME_MIN_LEN};

/// Why a username was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Error)]
pub enum UsernameError {
    /// Nothing left after trimming and removing `@`.
    #[error("username is empty")]
    Empty,
    /// Contains characters other than ASCII letters, digits and `_`.
    #[error("username contains characters that are not allowed")]
    Charset,
    /// Shorter than 5 characters.
    #[error("username is too short")]
    TooShort,
    /// Longer than 32 characters.
    #[error("username is too long")]
    TooLong,
}

impl UsernameError {
    /// Stable machine code (logs, metrics, i18n keys).
    pub fn code(self) -> &'static str {
        match self {
            Self::Empty => "username_empty",
            Self::Charset => "username_charset",
            Self::TooShort => "username_too_short",
            Self::TooLong => "username_too_long",
        }
    }
}

/// A valid Telegram username without the leading `@`; `Debug` never prints it.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Username(String);

impl Username {
    /// Validates a username typed by a user.
    pub fn parse(input: &str) -> Result<Self, UsernameError> {
        let s = input.trim();
        let s = s.strip_prefix('@').unwrap_or(s);
        if s.is_empty() {
            return Err(UsernameError::Empty);
        }
        if !s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return Err(UsernameError::Charset);
        }
        // ASCII only from here on, so the byte length is the character count.
        if s.len() < USERNAME_MIN_LEN {
            return Err(UsernameError::TooShort);
        }
        if s.len() > USERNAME_MAX_LEN {
            return Err(UsernameError::TooLong);
        }
        Ok(Self(s.to_owned()))
    }

    /// Wraps a value read from storage without re-validating it.
    pub fn from_stored(username: String) -> Self {
        Self(username)
    }

    /// The username without `@`, as stored.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The username with `@` for display.
    pub fn mention(&self) -> String {
        format!("@{}", self.0)
    }

    /// Consumes the value and returns the username without `@`.
    pub fn into_string(self) -> String {
        self.0
    }
}

impl fmt::Debug for Username {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Username(<redacted>)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn accepts_valid_usernames() {
        for (input, stored) in [
            ("ivan_", "ivan_"),
            ("@ivan_petrov", "ivan_petrov"),
            ("  @Ivan123  ", "Ivan123"),
            ("abcde", "abcde"),
            ("_____", "_____"),
        ] {
            let u = Username::parse(input).unwrap();
            assert_eq!(u.as_str(), stored, "{input}");
            assert_eq!(u.mention(), format!("@{stored}"));
        }
        let max = "a".repeat(32);
        assert_eq!(Username::parse(&max).unwrap().into_string(), max);
    }

    #[test]
    fn username_length_boundaries() {
        assert_eq!(Username::parse("abcd"), Err(UsernameError::TooShort));
        assert!(Username::parse("abcde").is_ok());
        assert!(Username::parse(&"a".repeat(32)).is_ok());
        assert_eq!(
            Username::parse(&"a".repeat(33)),
            Err(UsernameError::TooLong)
        );
        assert_eq!(Username::parse("@a"), Err(UsernameError::TooShort));
    }

    #[test]
    fn rejects_bad_usernames() {
        let cases: &[(&str, UsernameError)] = &[
            ("", UsernameError::Empty),
            ("@", UsernameError::Empty),
            ("  ", UsernameError::Empty),
            ("@Вася_Пупкин", UsernameError::Charset),
            ("@@ivan_petrov", UsernameError::Charset),
            ("ivan petrov", UsernameError::Charset),
            ("ivan-petrov", UsernameError::Charset),
            ("ivan.petrov", UsernameError::Charset),
            ("ivan\npetrov", UsernameError::Charset),
            ("ｉｖａｎｐｅｔｒｏｖ", UsernameError::Charset),
        ];
        for &(input, expected) in cases {
            assert_eq!(Username::parse(input), Err(expected), "{input:?}");
        }
    }

    #[test]
    fn debug_does_not_leak_username() {
        let u = Username::parse("secret_user").unwrap();
        assert!(!format!("{u:?}").contains("secret"));
    }

    proptest! {
        #[test]
        fn parse_username_never_panics(s in "\\PC*") {
            let _ = Username::parse(&s);
        }

        #[test]
        fn accepted_username_matches_regex(s in "@?[A-Za-z0-9_.\\- ]{0,40}") {
            if let Ok(u) = Username::parse(&s) {
                let v = u.as_str();
                prop_assert!((5..=32).contains(&v.len()));
                prop_assert!(v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'));
            }
        }
    }
}
