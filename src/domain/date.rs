//! Birthday dates: parsing, validation and the 29 February rule.
//!
//! Formats: `DD.MM`, `DD-MM`, `DD/MM` with an optional year, ASCII digits and one
//! separator only. Day and month are never swapped (`12-25` is "month 25").

use std::fmt;
use std::str::FromStr;

use chrono::NaiveDate;
use thiserror::Error;

use super::limits::YEAR_MIN;

/// Leap year used to validate a day against its month.
const REFERENCE_LEAP_YEAR: i32 = 2000;

/// Why a date was rejected.
///
/// Variants carry the parsed numbers for precise messages, but `Debug` and `Display`
/// never print them: a date is personal data.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Error)]
pub enum DateError {
    /// Nothing was entered.
    #[error("date is empty")]
    Empty,
    /// The input contains non-ASCII digits (e.g. Arabic-Indic `٠١-٠١`).
    #[error("date contains non-ASCII digits")]
    NonAsciiDigit,
    /// The input does not match any accepted format.
    #[error("date format is not recognised")]
    BadFormat,
    /// The month is not in `1..=12`.
    #[error("month does not exist")]
    MonthOutOfRange {
        /// Parsed month.
        month: u32,
    },
    /// The month has no such day (31.04, 30.02, 00.01).
    #[error("day does not exist in this month")]
    DayOutOfRange {
        /// Parsed day.
        day: u32,
        /// Parsed month (valid).
        month: u32,
    },
    /// The year is before [`YEAR_MIN`].
    #[error("year is too early")]
    YearTooEarly {
        /// Parsed year.
        year: u32,
    },
    /// The year is after the current year.
    #[error("year is in the future")]
    YearInFuture {
        /// Parsed year.
        year: u32,
    },
    /// 29 February with a year that is not a leap year.
    #[error("29 February does not exist in this year")]
    NotLeapYear {
        /// Parsed year.
        year: u32,
    },
}

impl DateError {
    /// Stable machine code of the error kind, without personal data.
    pub fn code(self) -> &'static str {
        match self {
            Self::Empty => "date_empty",
            Self::NonAsciiDigit => "date_non_ascii_digit",
            Self::BadFormat => "date_bad_format",
            Self::MonthOutOfRange { .. } => "date_month_out_of_range",
            Self::DayOutOfRange { .. } => "date_day_out_of_range",
            Self::YearTooEarly { .. } => "date_year_too_early",
            Self::YearInFuture { .. } => "date_year_in_future",
            Self::NotLeapYear { .. } => "date_not_leap_year",
        }
    }
}

impl fmt::Debug for DateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DateError({})", self.code())
    }
}

/// What to do with 29 February in a non-leap year (`chats.feb29_policy`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Feb29Policy {
    /// Remind on 28 February (default).
    #[default]
    Feb28,
    /// Remind on 1 March.
    Mar1,
}

impl Feb29Policy {
    /// Value stored in `chats.feb29_policy`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Feb28 => "feb28",
            Self::Mar1 => "mar1",
        }
    }
}

impl fmt::Display for Feb29Policy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The stored policy value is neither `feb28` nor `mar1`.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("unknown feb29 policy")]
pub struct UnknownFeb29Policy;

impl FromStr for Feb29Policy {
    type Err = UnknownFeb29Policy;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "feb28" => Ok(Self::Feb28),
            "mar1" => Ok(Self::Mar1),
            _ => Err(UnknownFeb29Policy),
        }
    }
}

/// A valid day and month without a year (29.02 is valid).
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DayMonth {
    // Field order gives chronological ordering through the derived `Ord`.
    month: u8,
    day: u8,
}

impl DayMonth {
    /// Validates a day and a month.
    pub fn new(day: u32, month: u32) -> Result<Self, DateError> {
        if !(1..=12).contains(&month) {
            return Err(DateError::MonthOutOfRange { month });
        }
        if NaiveDate::from_ymd_opt(REFERENCE_LEAP_YEAR, month, day).is_none() {
            return Err(DateError::DayOutOfRange { day, month });
        }
        // Unreachable after the checks above, but keeps the function panic-free.
        let day8 = u8::try_from(day).map_err(|_| DateError::DayOutOfRange { day, month })?;
        let month8 = u8::try_from(month).map_err(|_| DateError::MonthOutOfRange { month })?;
        Ok(Self {
            month: month8,
            day: day8,
        })
    }

    /// Day of the month, `1..=31`.
    pub fn day(self) -> u8 {
        self.day
    }

    /// Month, `1..=12`.
    pub fn month(self) -> u8 {
        self.month
    }

    /// Whether this is 29 February.
    pub fn is_feb29(self) -> bool {
        self.month == 2 && self.day == 29
    }

    /// The date the birthday is observed in `year`, after the 29 February rule.
    ///
    /// Returns `None` only for years outside the range supported by `chrono`.
    pub fn occurrence_in_year(self, year: i32, policy: Feb29Policy) -> Option<NaiveDate> {
        let (month, day) = if self.is_feb29() && !is_leap_year(year) {
            match policy {
                Feb29Policy::Feb28 => (2, 28),
                Feb29Policy::Mar1 => (3, 1),
            }
        } else {
            (u32::from(self.month), u32::from(self.day))
        };
        NaiveDate::from_ymd_opt(year, month, day)
    }
}

impl fmt::Debug for DayMonth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DayMonth(<redacted>)")
    }
}

/// A birthday: day and month, optionally the year of birth.
///
/// A present year was in `YEAR_MIN..=current year` when validated; 29.02 needs a leap year.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct BirthDate {
    day_month: DayMonth,
    year: Option<u16>,
}

impl BirthDate {
    /// Builds a date and validates the optional year against `current_year`.
    pub fn new(
        day_month: DayMonth,
        year: Option<u32>,
        current_year: i32,
    ) -> Result<Self, DateError> {
        let year = match year {
            Some(y) => Some(check_year(y, day_month, current_year)?),
            None => None,
        };
        Ok(Self { day_month, year })
    }

    /// Day and month.
    pub fn day_month(self) -> DayMonth {
        self.day_month
    }

    /// Year of birth, if known.
    pub fn year(self) -> Option<u16> {
        self.year
    }
}

impl fmt::Debug for BirthDate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BirthDate(<redacted>)")
    }
}

/// Whether `year` is a leap year in the proleptic Gregorian calendar.
pub fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

/// Strict date parser for every user input path.
///
/// `current_year` is in the chat's time zone; the domain has no clock of its own.
pub fn parse_date(input: &str, current_year: i32) -> Result<BirthDate, DateError> {
    let raw = split_date(input)?;
    let day_month = DayMonth::new(raw.day, raw.month)?;
    BirthDate::new(day_month, raw.year, current_year)
}

/// Strict parser for the wizard's year step: four ASCII digits in range.
pub fn parse_year(input: &str, day_month: DayMonth, current_year: i32) -> Result<u16, DateError> {
    let s = input.trim();
    if s.is_empty() {
        return Err(DateError::Empty);
    }
    check_digits(s)?;
    let year = parse_digits(s, 4, 4).ok_or(DateError::BadFormat)?;
    check_year(year, day_month, current_year)
}

/// Numbers of a syntactically valid date, not yet range-checked.
struct RawDate {
    day: u32,
    month: u32,
    year: Option<u32>,
}

fn split_date(input: &str) -> Result<RawDate, DateError> {
    let s = input.trim();
    if s.is_empty() {
        return Err(DateError::Empty);
    }
    check_digits(s)?;
    let sep = s
        .chars()
        .find(|c| !c.is_ascii_digit())
        .ok_or(DateError::BadFormat)?;
    if !matches!(sep, '.' | '-' | '/') {
        return Err(DateError::BadFormat);
    }
    let mut parts = s.split(sep);
    let day = parts
        .next()
        .and_then(|p| parse_digits(p, 1, 2))
        .ok_or(DateError::BadFormat)?;
    let month = parts
        .next()
        .and_then(|p| parse_digits(p, 1, 2))
        .ok_or(DateError::BadFormat)?;
    let year = match parts.next() {
        None => None,
        Some(p) => Some(parse_digits(p, 4, 4).ok_or(DateError::BadFormat)?),
    };
    if parts.next().is_some() {
        return Err(DateError::BadFormat);
    }
    Ok(RawDate { day, month, year })
}

/// Rejects non-ASCII digits first, so `٠١-٠١` gets its own error, not "bad format".
fn check_digits(s: &str) -> Result<(), DateError> {
    if s.chars().any(|c| c.is_numeric() && !c.is_ascii_digit()) {
        return Err(DateError::NonAsciiDigit);
    }
    Ok(())
}

/// Parses `min..=max` ASCII digits.
fn parse_digits(s: &str, min: usize, max: usize) -> Option<u32> {
    if s.len() < min || s.len() > max || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

fn check_year(year: u32, day_month: DayMonth, current_year: i32) -> Result<u16, DateError> {
    if year < u32::from(YEAR_MIN) {
        return Err(DateError::YearTooEarly { year });
    }
    if i64::from(year) > i64::from(current_year) {
        return Err(DateError::YearInFuture { year });
    }
    let year16 = u16::try_from(year).map_err(|_| DateError::YearInFuture { year })?;
    if day_month.is_feb29() && !is_leap_year(i32::from(year16)) {
        return Err(DateError::NotLeapYear { year });
    }
    Ok(year16)
}

#[cfg(test)]
mod tests {
    use chrono::Datelike;
    use proptest::prelude::*;

    use super::*;

    const NOW: i32 = 2026;

    fn dm(day: u32, month: u32) -> DayMonth {
        DayMonth::new(day, month).unwrap()
    }

    fn ymd(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    #[test]
    fn accepts_all_formats() {
        let cases: &[(&str, u8, u8, Option<u16>)] = &[
            ("01.01", 1, 1, None),
            ("1.1", 1, 1, None),
            ("15-03", 15, 3, None),
            ("15/03", 15, 3, None),
            ("5.12", 5, 12, None),
            ("05.1", 5, 1, None),
            ("  25.09  ", 25, 9, None),
            ("25.09.1990", 25, 9, Some(1990)),
            ("25-09-1990", 25, 9, Some(1990)),
            ("25/09/1990", 25, 9, Some(1990)),
            ("29.02", 29, 2, None),
            ("29.02.2024", 29, 2, Some(2024)),
            ("31.12.1900", 31, 12, Some(1900)),
        ];
        for &(input, d, m, y) in cases {
            let date = parse_date(input, NOW).unwrap_or_else(|e| panic!("{input}: {e:?}"));
            assert_eq!(date.day_month().day(), d, "{input}");
            assert_eq!(date.day_month().month(), m, "{input}");
            assert_eq!(date.year(), y, "{input}");
        }
    }

    #[test]
    fn rejects_v1_garbage_dates() {
        let cases: &[(&str, DateError)] = &[
            ("99-99", DateError::MonthOutOfRange { month: 99 }),
            ("31-02", DateError::DayOutOfRange { day: 31, month: 2 }),
            ("00-00", DateError::MonthOutOfRange { month: 0 }),
            ("٠١-٠١", DateError::NonAsciiDigit),
            ("12-25", DateError::MonthOutOfRange { month: 25 }),
            ("1.13", DateError::MonthOutOfRange { month: 13 }),
            ("15.0", DateError::MonthOutOfRange { month: 0 }),
            ("", DateError::Empty),
            ("   ", DateError::Empty),
        ];
        for &(input, expected) in cases {
            assert_eq!(parse_date(input, NOW), Err(expected), "{input}");
        }
    }

    #[test]
    fn boundary_days_and_months() {
        assert!(parse_date("29.02", NOW).is_ok());
        assert_eq!(
            parse_date("31.04", NOW),
            Err(DateError::DayOutOfRange { day: 31, month: 4 })
        );
        assert_eq!(
            parse_date("30.02", NOW),
            Err(DateError::DayOutOfRange { day: 30, month: 2 })
        );
        assert_eq!(
            parse_date("00.01", NOW),
            Err(DateError::DayOutOfRange { day: 0, month: 1 })
        );
        assert_eq!(
            parse_date("01.13", NOW),
            Err(DateError::MonthOutOfRange { month: 13 })
        );
        assert!(parse_date("31.01", NOW).is_ok());
        assert!(parse_date("30.04", NOW).is_ok());
    }

    #[test]
    fn year_current_accepted_next_rejected() {
        assert_eq!(parse_date("01.01.2026", NOW).unwrap().year(), Some(2026));
        assert_eq!(
            parse_date("01.01.2027", NOW),
            Err(DateError::YearInFuture { year: 2027 })
        );
        assert_eq!(
            parse_date("01.01.1899", NOW),
            Err(DateError::YearTooEarly { year: 1899 })
        );
        assert_eq!(parse_date("01.01.1900", NOW).unwrap().year(), Some(1900));
    }

    #[test]
    fn feb29_requires_leap_year_when_year_given() {
        assert_eq!(
            parse_date("29.02.2023", NOW),
            Err(DateError::NotLeapYear { year: 2023 })
        );
        assert_eq!(
            parse_date("29.02.1900", NOW),
            Err(DateError::NotLeapYear { year: 1900 })
        );
        assert!(parse_date("29.02.2000", NOW).is_ok());
    }

    #[test]
    fn rejects_bad_formats() {
        for input in [
            "0101",
            "01.01.",
            "01.01.90",
            "01.01.19900",
            "001.01",
            "01.001",
            "01.01-1990",
            "01 . 01",
            "01,01",
            "1 1",
            "a.b",
            "01.01.1990.1",
            ".01",
            "01.",
            "+1.1",
            "-1.1",
            "01..01",
            "１.１",
        ] {
            let res = parse_date(input, NOW);
            assert!(
                matches!(
                    res,
                    Err(DateError::BadFormat) | Err(DateError::NonAsciiDigit)
                ),
                "{input}: {res:?}"
            );
        }
    }

    #[test]
    fn parse_year_step() {
        assert_eq!(parse_year(" 1990 ", dm(1, 1), NOW), Ok(1990));
        assert_eq!(parse_year("", dm(1, 1), NOW), Err(DateError::Empty));
        assert_eq!(parse_year("90", dm(1, 1), NOW), Err(DateError::BadFormat));
        assert_eq!(
            parse_year("2027", dm(1, 1), NOW),
            Err(DateError::YearInFuture { year: 2027 })
        );
        assert_eq!(
            parse_year("2023", dm(29, 2), NOW),
            Err(DateError::NotLeapYear { year: 2023 })
        );
        assert_eq!(
            parse_year("١٩٩٠", dm(1, 1), NOW),
            Err(DateError::NonAsciiDigit)
        );
    }

    #[test]
    fn feb29_policy_feb28() {
        let d = dm(29, 2);
        assert_eq!(
            d.occurrence_in_year(2027, Feb29Policy::Feb28),
            Some(ymd(2027, 2, 28))
        );
        assert_eq!(
            d.occurrence_in_year(2028, Feb29Policy::Feb28),
            Some(ymd(2028, 2, 29))
        );
    }

    #[test]
    fn feb29_policy_mar1() {
        let d = dm(29, 2);
        assert_eq!(
            d.occurrence_in_year(2027, Feb29Policy::Mar1),
            Some(ymd(2027, 3, 1))
        );
        assert_eq!(
            d.occurrence_in_year(2028, Feb29Policy::Mar1),
            Some(ymd(2028, 2, 29))
        );
    }

    #[test]
    fn regular_dates_ignore_policy() {
        let feb28 = dm(28, 2);
        let mar1 = dm(1, 3);
        for policy in [Feb29Policy::Feb28, Feb29Policy::Mar1] {
            assert_eq!(
                feb28.occurrence_in_year(2027, policy),
                Some(ymd(2027, 2, 28))
            );
            assert_eq!(mar1.occurrence_in_year(2027, policy), Some(ymd(2027, 3, 1)));
            assert_eq!(
                feb28.occurrence_in_year(2028, policy),
                Some(ymd(2028, 2, 28))
            );
        }
        assert_eq!(
            dm(29, 2).occurrence_in_year(i32::MAX, Feb29Policy::Feb28),
            None
        );
    }

    #[test]
    fn leap_years() {
        assert!(is_leap_year(2000));
        assert!(is_leap_year(2028));
        assert!(!is_leap_year(1900));
        assert!(!is_leap_year(2027));
        assert!(!is_leap_year(2100));
    }

    #[test]
    fn policy_round_trip() {
        assert_eq!(Feb29Policy::default(), Feb29Policy::Feb28);
        for p in [Feb29Policy::Feb28, Feb29Policy::Mar1] {
            assert_eq!(p.as_str().parse::<Feb29Policy>(), Ok(p));
            assert_eq!(p.to_string(), p.as_str());
        }
        assert_eq!("feb29".parse::<Feb29Policy>(), Err(UnknownFeb29Policy));
    }

    #[test]
    fn debug_and_display_do_not_leak_dates() {
        let date = parse_date("17.08.1985", NOW).unwrap();
        let dbg = format!("{date:?} {:?}", date.day_month());
        assert!(!dbg.contains("17") && !dbg.contains("1985"), "{dbg}");
        let err = DateError::DayOutOfRange { day: 31, month: 4 };
        let text = format!("{err:?} {err}");
        assert!(!text.contains("31") && !text.contains('4'), "{text}");
    }

    #[test]
    fn day_month_ordering_is_chronological() {
        assert!(dm(31, 1) < dm(1, 2));
        assert!(dm(1, 2) < dm(2, 2));
    }

    proptest! {
        #[test]
        fn parse_date_never_panics(s in "\\PC*") {
            let _ = parse_date(&s, NOW);
            let _ = parse_year(&s, dm(29, 2), NOW);
        }

        #[test]
        fn date_like_input_never_panics(s in "[0-9٠-٩.\\-/ ]{0,16}", year in -5000i32..5000) {
            let _ = parse_date(&s, year);
        }

        #[test]
        fn accepted_date_is_always_valid(s in "[0-9]{1,2}[.\\-/][0-9]{1,2}([.\\-/][0-9]{4})?") {
            if let Ok(d) = parse_date(&s, NOW) {
                let m = u32::from(d.day_month().month());
                let day = u32::from(d.day_month().day());
                prop_assert!(NaiveDate::from_ymd_opt(2000, m, day).is_some());
                if let Some(y) = d.year() {
                    prop_assert!((1900..=2026).contains(&y));
                    prop_assert!(NaiveDate::from_ymd_opt(i32::from(y), m, day).is_some());
                }
            }
        }

        #[test]
        fn occurrence_always_exists(day in 1u32..=31, month in 1u32..=12, year in 1900i32..2200) {
            if let Ok(d) = DayMonth::new(day, month) {
                for policy in [Feb29Policy::Feb28, Feb29Policy::Mar1] {
                    let occ = d.occurrence_in_year(year, policy);
                    prop_assert!(occ.is_some());
                    prop_assert!(occ.is_some_and(|o| o.year() == year));
                }
            }
        }
    }
}
