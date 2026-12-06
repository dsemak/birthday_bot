//! Validation constants and configurable quotas.
//!
//! Quota checks are pure functions over counts; the caller must read those counts in
//! the same `BEGIN IMMEDIATE` transaction as the write, so check and write cannot race.

use std::fmt;
use std::str::FromStr;

use thiserror::Error;

/// Maximum length of a person name typed by a user, in grapheme clusters.
pub const NAME_MAX_GRAPHEMES: usize = 64;

/// Maximum code points in one grapheme cluster of a name.
///
/// Fits real emoji ZWJ sequences (~10) but stops kilobyte-long "zalgo" graphemes.
pub const NAME_MAX_CHARS_PER_GRAPHEME: usize = 16;

/// Minimum username length (Telegram rule).
pub const USERNAME_MIN_LEN: usize = 5;

/// Maximum username length (Telegram rule).
pub const USERNAME_MAX_LEN: usize = 32;

/// Maximum note length in Unicode scalar values (matches the schema check).
pub const NOTE_MAX_CHARS: usize = 100;

/// Earliest accepted birth year.
pub const YEAR_MIN: u16 = 1900;

/// Byte cap on a one-line `/add` argument; a real Telegram message is far shorter.
pub const ADD_LINE_MAX_BYTES: usize = 16 * 1024;

/// Default for [`Limits::max_birthdays_per_chat`].
pub const DEFAULT_MAX_BIRTHDAYS_PER_CHAT: u32 = 500;
/// Default for [`Limits::max_new_per_hour`].
pub const DEFAULT_MAX_NEW_PER_HOUR: u32 = 100;
/// Default for [`Limits::max_import_file_bytes`] (256 KiB).
pub const DEFAULT_MAX_IMPORT_FILE_BYTES: u64 = 262_144;
/// Default for [`Limits::max_import_rows`].
pub const DEFAULT_MAX_IMPORT_ROWS: u32 = 500;

/// Where a birthday record came from.
///
/// Only [`BirthdaySource::Input`] counts toward the hourly limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BirthdaySource {
    /// Typed by a user: `/add` or the wizard.
    Input,
    /// A confirmed file import in a chat.
    File,
    /// Imported from v1 by `scripts/import-v1.py`.
    Legacy,
}

impl BirthdaySource {
    /// Value stored in `birthdays.source`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Input => "input",
            Self::File => "file",
            Self::Legacy => "legacy",
        }
    }
}

impl fmt::Display for BirthdaySource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The stored `birthdays.source` value is unknown.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("unknown birthday source")]
pub struct UnknownSource;

impl FromStr for BirthdaySource {
    type Err = UnknownSource;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "input" => Ok(Self::Input),
            "file" => Ok(Self::File),
            "legacy" => Ok(Self::Legacy),
            _ => Err(UnknownSource),
        }
    }
}

/// Configurable quotas from the `[limits]` section of the config.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Maximum number of records in one chat.
    pub max_birthdays_per_chat: u32,
    /// Maximum number of records created by manual input per chat per hour.
    pub max_new_per_hour: u32,
    /// Maximum size of an imported file in bytes, checked before download.
    pub max_import_file_bytes: u64,
    /// Maximum number of rows in one imported file.
    pub max_import_rows: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_birthdays_per_chat: DEFAULT_MAX_BIRTHDAYS_PER_CHAT,
            max_new_per_hour: DEFAULT_MAX_NEW_PER_HOUR,
            max_import_file_bytes: DEFAULT_MAX_IMPORT_FILE_BYTES,
            max_import_rows: DEFAULT_MAX_IMPORT_ROWS,
        }
    }
}

/// An operation would exceed a quota (carries only counts).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum QuotaError {
    /// The chat already holds the maximum number of records.
    #[error("chat already has the maximum number of records ({max})")]
    ChatFull {
        /// Configured maximum.
        max: u32,
    },
    /// Too many records were added by hand during the last hour.
    #[error("too many new records in the last hour (max {max})")]
    HourlyLimit {
        /// Configured maximum.
        max: u32,
    },
    /// An import would push the chat over the record quota.
    #[error("import of {incoming} records exceeds the chat quota ({max}, already {current})")]
    ImportExceedsChat {
        /// Records already in the chat.
        current: u64,
        /// Records in the file.
        incoming: u64,
        /// Configured maximum.
        max: u32,
    },
    /// The file has more rows than allowed for one import.
    #[error("import has {rows} rows, the maximum is {max}")]
    TooManyRows {
        /// Rows in the file.
        rows: u64,
        /// Configured maximum.
        max: u32,
    },
    /// The file is larger than allowed.
    #[error("file of {size} bytes exceeds the limit of {max} bytes")]
    FileTooLarge {
        /// Declared file size.
        size: u64,
        /// Configured maximum.
        max: u64,
    },
}

impl Limits {
    /// Checks whether one more record may be added to a chat.
    ///
    /// `created_last_hour` counts `source='input'` records. Legacy records are never
    /// limited, so v1 chats import whole even over the quota.
    pub fn check_add(
        &self,
        current_count: u64,
        created_last_hour: u64,
        source: BirthdaySource,
    ) -> Result<(), QuotaError> {
        match source {
            BirthdaySource::Legacy => Ok(()),
            BirthdaySource::File => self.check_chat_room(current_count),
            BirthdaySource::Input => {
                self.check_chat_room(current_count)?;
                if created_last_hour >= u64::from(self.max_new_per_hour) {
                    return Err(QuotaError::HourlyLimit {
                        max: self.max_new_per_hour,
                    });
                }
                Ok(())
            }
        }
    }

    /// Checks an import of `rows` records against the row limit and the chat quota.
    pub fn check_import(&self, current_count: u64, rows: u64) -> Result<(), QuotaError> {
        if rows > u64::from(self.max_import_rows) {
            return Err(QuotaError::TooManyRows {
                rows,
                max: self.max_import_rows,
            });
        }
        if current_count.saturating_add(rows) > u64::from(self.max_birthdays_per_chat) {
            return Err(QuotaError::ImportExceedsChat {
                current: current_count,
                incoming: rows,
                max: self.max_birthdays_per_chat,
            });
        }
        Ok(())
    }

    /// Checks a declared file size before downloading it.
    pub fn check_file_size(&self, size: u64) -> Result<(), QuotaError> {
        if size > self.max_import_file_bytes {
            return Err(QuotaError::FileTooLarge {
                size,
                max: self.max_import_file_bytes,
            });
        }
        Ok(())
    }

    fn check_chat_room(&self, current_count: u64) -> Result<(), QuotaError> {
        if current_count >= u64::from(self.max_birthdays_per_chat) {
            return Err(QuotaError::ChatFull {
                max: self.max_birthdays_per_chat,
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_limits_match_expected_values() {
        let l = Limits::default();
        assert_eq!(l.max_birthdays_per_chat, 500);
        assert_eq!(l.max_new_per_hour, 100);
        assert_eq!(l.max_import_file_bytes, 256 * 1024);
        assert_eq!(l.max_import_rows, 500);
    }

    #[test]
    fn chat_quota_boundary_500_and_501() {
        let l = Limits::default();
        assert_eq!(l.check_add(499, 0, BirthdaySource::Input), Ok(()));
        assert_eq!(
            l.check_add(500, 0, BirthdaySource::Input),
            Err(QuotaError::ChatFull { max: 500 })
        );
        assert_eq!(
            l.check_add(500, 0, BirthdaySource::File),
            Err(QuotaError::ChatFull { max: 500 })
        );
    }

    #[test]
    fn hourly_limit_applies_to_input_only() {
        let l = Limits::default();
        assert_eq!(l.check_add(10, 99, BirthdaySource::Input), Ok(()));
        assert_eq!(
            l.check_add(10, 100, BirthdaySource::Input),
            Err(QuotaError::HourlyLimit { max: 100 })
        );
        assert_eq!(l.check_add(10, 100, BirthdaySource::File), Ok(()));
    }

    #[test]
    fn legacy_is_never_limited() {
        let l = Limits::default();
        assert_eq!(l.check_add(10_000, 10_000, BirthdaySource::Legacy), Ok(()));
    }

    #[test]
    fn import_rows_and_chat_quota() {
        let l = Limits::default();
        assert_eq!(l.check_import(0, 500), Ok(()));
        assert_eq!(
            l.check_import(0, 501),
            Err(QuotaError::TooManyRows {
                rows: 501,
                max: 500
            })
        );
        assert_eq!(l.check_import(400, 100), Ok(()));
        assert_eq!(
            l.check_import(401, 100),
            Err(QuotaError::ImportExceedsChat {
                current: 401,
                incoming: 100,
                max: 500
            })
        );
        assert!(l.check_import(u64::MAX, 1).is_err());
    }

    #[test]
    fn file_size_boundary() {
        let l = Limits::default();
        assert_eq!(l.check_file_size(262_144), Ok(()));
        assert_eq!(
            l.check_file_size(262_145),
            Err(QuotaError::FileTooLarge {
                size: 262_145,
                max: 262_144
            })
        );
    }

    #[test]
    fn source_round_trip() {
        for s in [
            BirthdaySource::Input,
            BirthdaySource::File,
            BirthdaySource::Legacy,
        ] {
            assert_eq!(s.as_str().parse::<BirthdaySource>(), Ok(s));
            assert_eq!(s.to_string(), s.as_str());
        }
        assert_eq!("other".parse::<BirthdaySource>(), Err(UnknownSource));
    }
}
