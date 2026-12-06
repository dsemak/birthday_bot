//! Birthday records. Name and date are not unique, since two people may
//! share both; probable duplicates are confirmed by the user.

use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, Utc};

use super::chats::UnknownValue;
use super::unix_ts;
use crate::domain::{BirthDate, BirthdaySource, DayMonth, Note, PersonName, Username};

/// Review reason for a record without a date, which the schema forbids for `ok`.
pub const REVIEW_DATE_EMPTY: &str = "date_empty";

/// Validation status of a record (`birthdays.status`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BirthdayStatus {
    /// Valid; reminders are sent.
    Ok,
    /// Imported with a problem (`review_reason`); no reminders.
    NeedsReview,
}

impl BirthdayStatus {
    /// Value stored in `birthdays.status`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::NeedsReview => "needs_review",
        }
    }
}

impl FromStr for BirthdayStatus {
    type Err = UnknownValue;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "ok" => Ok(Self::Ok),
            "needs_review" => Ok(Self::NeedsReview),
            _ => Err(UnknownValue),
        }
    }
}

/// A row of `birthdays`. `Debug` omits personal data so it cannot reach the logs.
#[derive(Clone, PartialEq, Eq)]
pub struct Birthday {
    /// Record id.
    pub id: i64,
    /// Chat the record belongs to.
    pub chat_id: i64,
    /// Display name as stored.
    pub name: PersonName,
    /// Lowercased name with collapsed spaces, for duplicates and search.
    pub name_key: String,
    /// Day of month.
    pub day: Option<u8>,
    /// Month.
    pub month: Option<u8>,
    /// Birth year.
    pub year: Option<u16>,
    /// Origin of the record.
    pub source: BirthdaySource,
    /// Username without `@`.
    pub username: Option<Username>,
    /// Free-form note.
    pub notes: Option<Note>,
    /// Validation status.
    pub status: BirthdayStatus,
    /// Problem code for `needs_review`.
    pub review_reason: Option<String>,
    /// Non-blocking warning codes.
    pub warnings: Vec<String>,
    /// When the date was last set, unix seconds (0 for legacy records); slots
    /// that passed before it get no reminder.
    pub date_set_at: i64,
    /// Telegram user id of the creator.
    pub created_by: Option<i64>,
    /// Unix seconds.
    pub created_at: i64,
    /// Unix seconds.
    pub updated_at: i64,
}

impl Birthday {
    /// Day and month as a validated value; `None` if unknown or invalid.
    pub fn day_month(&self) -> Option<DayMonth> {
        let (day, month) = (self.day?, self.month?);
        DayMonth::new(u32::from(day), u32::from(month)).ok()
    }
}

impl fmt::Debug for Birthday {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Birthday")
            .field("id", &self.id)
            .field("chat_id", &self.chat_id)
            .field("source", &self.source)
            .field("status", &self.status)
            .field("review_reason", &self.review_reason)
            .field("warnings", &self.warnings)
            .field("date_set_at", &self.date_set_at)
            .finish_non_exhaustive()
    }
}

/// Values of a record to insert. `review_reason: None` gives `ok` (a date is
/// then required), `Some` gives `needs_review`.
#[derive(Clone, PartialEq, Eq)]
pub struct NewBirthday {
    /// Name.
    pub name: PersonName,
    /// Day and month.
    pub day_month: Option<DayMonth>,
    /// Birth year.
    pub year: Option<u16>,
    /// Username without `@`.
    pub username: Option<Username>,
    /// Note.
    pub notes: Option<Note>,
    /// Only `input` counts toward the hourly limit.
    pub source: BirthdaySource,
    /// `Some` makes the record `needs_review`.
    pub review_reason: Option<&'static str>,
    /// Warning codes.
    pub warnings: Vec<&'static str>,
    /// Unix seconds (0 for legacy records).
    pub date_set_at: i64,
    /// Telegram user id of the creator.
    pub created_by: Option<i64>,
}

impl NewBirthday {
    /// A valid `ok` record with `date_set_at = now`.
    pub fn from_input(
        name: PersonName,
        date: BirthDate,
        username: Option<Username>,
        notes: Option<Note>,
        source: BirthdaySource,
        created_by: Option<i64>,
        now: DateTime<Utc>,
    ) -> Self {
        Self {
            name,
            day_month: Some(date.day_month()),
            year: date.year(),
            username,
            notes,
            source,
            review_reason: None,
            warnings: Vec::new(),
            date_set_at: unix_ts(now),
            created_by,
        }
    }
}

impl fmt::Debug for NewBirthday {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NewBirthday")
            .field("source", &self.source)
            .field("review_reason", &self.review_reason)
            .field("warnings", &self.warnings)
            .finish_non_exhaustive()
    }
}

/// One user edit of a record; each variant changes one field.
#[derive(Clone, PartialEq, Eq)]
pub enum BirthdayEdit {
    /// New name.
    Name(PersonName),
    /// New date; also replaces the year and sets `date_set_at`.
    Date(BirthDate),
    /// New year or no year.
    Year(Option<u16>),
    /// New username or none.
    Username(Option<Username>),
}

impl fmt::Debug for BirthdayEdit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let field = match self {
            Self::Name(_) => "Name",
            Self::Date(_) => "Date",
            Self::Year(_) => "Year",
            Self::Username(_) => "Username",
        };
        write!(f, "BirthdayEdit::{field}(<redacted>)")
    }
}

impl BirthdayEdit {
    /// Prefixes of warning and review codes this edit resolves.
    pub fn resolved_prefixes(&self) -> &'static [&'static str] {
        match self {
            Self::Name(_) => &["name_"],
            Self::Date(_) => &["date_", "year_"],
            Self::Year(_) => &["year_"],
            Self::Username(_) => &["username_"],
        }
    }
}

/// Number of records over all chats, for `/status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BirthdayTotals {
    /// All records.
    pub total: i64,
    /// Records in `needs_review`.
    pub needs_review: i64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::test_util::now;

    #[test]
    fn debug_hides_personal_data() {
        let mut new = NewBirthday::from_input(
            PersonName::parse("Zyxwvut").unwrap(),
            BirthDate::new(DayMonth::new(14, 3).unwrap(), None, 2026).unwrap(),
            None,
            None,
            BirthdaySource::Input,
            Some(111),
            now(),
        );
        new.username = Some(Username::parse("qponml_user").unwrap());
        let text = format!(
            "{new:?} {:?}",
            BirthdayEdit::Name(PersonName::parse("Zyxwvut").unwrap())
        );
        assert!(!text.contains("Zyxwvut"), "{text}");
        assert!(!text.contains("qponml"), "{text}");
        let record = Birthday {
            id: 1,
            chat_id: 2,
            name: PersonName::parse("Zyxwvut").unwrap(),
            name_key: "zyxwvut".into(),
            day: Some(14),
            month: Some(3),
            year: Some(1987),
            source: BirthdaySource::Input,
            username: None,
            notes: None,
            status: BirthdayStatus::Ok,
            review_reason: None,
            warnings: Vec::new(),
            date_set_at: 0,
            created_by: None,
            created_at: 0,
            updated_at: 0,
        };
        let text = format!("{record:?}");
        assert!(
            !text.contains("Zyxwvut") && !text.contains("zyxwvut"),
            "{text}"
        );
        assert!(!text.contains("1987"), "{text}");
    }
}
