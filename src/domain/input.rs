//! One-line add: `/add <name>, <date>[, @username]`.
//!
//! Fields are separated by `,` or `;`; names cannot contain either, so splitting is
//! unambiguous. The first failing field determines the error.

use thiserror::Error;

use super::date::{parse_date, BirthDate, DateError};
use super::limits::ADD_LINE_MAX_BYTES;
use super::name::{NameError, PersonName};
use super::username::{Username, UsernameError};

/// A parsed and validated one-line add.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddLine {
    /// Normalised name.
    pub name: PersonName,
    /// Birthday, optionally with the year.
    pub date: BirthDate,
    /// Optional username without `@`.
    pub username: Option<Username>,
}

/// Why a one-line add was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Error)]
pub enum InputError {
    /// No arguments at all: the caller shows the format help.
    #[error("no arguments")]
    Empty,
    /// The input is far longer than any real message.
    #[error("input is too long")]
    TooLong,
    /// Only one field: the separator between name and date is missing.
    #[error("separator between name and date is missing")]
    MissingSeparator,
    /// More than three fields.
    #[error("too many fields")]
    TooManyFields,
    /// The name field is invalid.
    #[error("invalid name: {0}")]
    Name(NameError),
    /// The date field is invalid.
    #[error("invalid date: {0}")]
    Date(DateError),
    /// The username field is invalid.
    #[error("invalid username: {0}")]
    Username(UsernameError),
}

impl InputError {
    /// Stable machine code (logs, metrics, i18n keys).
    pub fn code(self) -> &'static str {
        match self {
            Self::Empty => "input_empty",
            Self::TooLong => "input_too_long",
            Self::MissingSeparator => "input_missing_separator",
            Self::TooManyFields => "input_too_many_fields",
            Self::Name(e) => e.code(),
            Self::Date(e) => e.code(),
            Self::Username(e) => e.code(),
        }
    }
}

/// Parses the arguments of `/add`; `current_year` is in the chat's time zone.
pub fn parse_add_line(args: &str, current_year: i32) -> Result<AddLine, InputError> {
    if args.len() > ADD_LINE_MAX_BYTES {
        return Err(InputError::TooLong);
    }
    if args.trim().is_empty() {
        return Err(InputError::Empty);
    }
    let mut fields = args.split([',', ';']);
    let name = fields.next().unwrap_or_default();
    let Some(date) = fields.next() else {
        return Err(InputError::MissingSeparator);
    };
    let username = fields.next().filter(|u| !u.trim().is_empty());
    // A fourth field is allowed only as the trailing empty one.
    match fields.next() {
        Some(extra) if !extra.trim().is_empty() || fields.next().is_some() => {
            return Err(InputError::TooManyFields);
        }
        Some(_) if username.is_none() => return Err(InputError::TooManyFields),
        _ => {}
    }

    let name = PersonName::parse(name).map_err(InputError::Name)?;
    let date = parse_date(date, current_year).map_err(InputError::Date)?;
    let username = username
        .map(Username::parse)
        .transpose()
        .map_err(InputError::Username)?;
    Ok(AddLine {
        name,
        date,
        username,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::date::DayMonth;
    use crate::domain::name::ForbiddenChar;
    use proptest::prelude::*;

    const NOW: i32 = 2026;

    /// Expected (name, day, month, year, username).
    type Expected<'a> = (&'a str, u8, u8, Option<u16>, Option<&'a str>);

    fn parsed(s: &str) -> (String, u8, u8, Option<u16>, Option<String>) {
        let a = parse_add_line(s, NOW).unwrap_or_else(|e| panic!("{s:?}: {e:?}"));
        (
            a.name.into_string(),
            a.date.day_month().day(),
            a.date.day_month().month(),
            a.date.year(),
            a.username.map(Username::into_string),
        )
    }

    #[test]
    fn accepts_documented_examples() {
        assert_eq!(
            parsed("Анна-Мария, 01.01"),
            ("Анна-Мария".into(), 1, 1, None, None)
        );
        assert_eq!(
            parsed("Иван Иванович Петров, 1.1"),
            ("Иван Иванович Петров".into(), 1, 1, None, None)
        );
        assert_eq!(
            parsed("O'Brien;01-01"),
            ("O'Brien".into(), 1, 1, None, None)
        );
    }

    #[test]
    fn accepts_lines_rejected_by_v1() {
        let cases: &[(&str, Expected<'_>)] = &[
            ("Иван,01-01", ("Иван", 1, 1, None, None)),
            ("  Иван , 01-01  ", ("Иван", 1, 1, None, None)),
            ("Иван ; 15/03", ("Иван", 15, 3, None, None)),
            (
                "Иван Иванов, 25.09.1990, @ivan_ivanov",
                ("Иван Иванов", 25, 9, Some(1990), Some("ivan_ivanov")),
            ),
            (
                "Иван Иванов;25.09;ivan_ivanov",
                ("Иван Иванов", 25, 9, None, Some("ivan_ivanov")),
            ),
            ("Мама ❤️, 08.03", ("Мама ❤️", 8, 3, None, None)),
            ("Саша 2, 29.02", ("Саша 2", 29, 2, None, None)),
            ("👨‍👩‍👧 Семья, 1.6", ("👨‍👩‍👧 Семья", 1, 6, None, None)),
            ("Иван, 01.01,", ("Иван", 1, 1, None, None)),
            ("Иван, 01.01, ", ("Иван", 1, 1, None, None)),
            (
                "Иван, 01.01, @ivan_ivanov,",
                ("Иван", 1, 1, None, Some("ivan_ivanov")),
            ),
        ];
        for (input, (name, d, m, y, u)) in cases {
            let got = parsed(input);
            assert_eq!(
                got,
                ((*name).to_owned(), *d, *m, *y, u.map(str::to_owned)),
                "{input:?}"
            );
        }
    }

    #[test]
    fn rejects_with_specific_reason() {
        assert_eq!(
            parse_add_line("Иван, 31.02", NOW),
            Err(InputError::Date(DateError::DayOutOfRange {
                day: 31,
                month: 2
            }))
        );
        assert_eq!(
            parse_add_line("Иван, 12-25", NOW),
            Err(InputError::Date(DateError::MonthOutOfRange { month: 25 }))
        );
        assert_eq!(
            parse_add_line("Иван, ٠١-٠١", NOW),
            Err(InputError::Date(DateError::NonAsciiDigit))
        );
    }

    #[test]
    fn rejects_v1_garbage() {
        let cases: &[(&str, InputError)] = &[
            ("", InputError::Empty),
            ("   ", InputError::Empty),
            ("Иван 01.01", InputError::MissingSeparator),
            ("Иван", InputError::MissingSeparator),
            (
                "Иван, 99-99",
                InputError::Date(DateError::MonthOutOfRange { month: 99 }),
            ),
            (
                "Иван, 00-00",
                InputError::Date(DateError::MonthOutOfRange { month: 0 }),
            ),
            (
                "Иван, 15.0",
                InputError::Date(DateError::MonthOutOfRange { month: 0 }),
            ),
            (
                "Иван, 1.13",
                InputError::Date(DateError::MonthOutOfRange { month: 13 }),
            ),
            ("Иван,", InputError::Date(DateError::Empty)),
            ("Иван,, 01.01", InputError::Date(DateError::Empty)),
            (", 01.01", InputError::Name(NameError::Empty)),
            (
                "Иван\nПетров, 01.01",
                InputError::Name(NameError::LineBreak),
            ),
            (
                "@Вася, 01.01",
                InputError::Name(NameError::Forbidden(ForbiddenChar::At)),
            ),
            (
                "a_b, 01.01",
                InputError::Name(NameError::Forbidden(ForbiddenChar::Underscore)),
            ),
            (
                "http://x.y, 01.01",
                InputError::Name(NameError::Forbidden(ForbiddenChar::Slash)),
            ),
            ("example.com, 01.01", InputError::Name(NameError::Url)),
            (
                "Иван, 01.01, @Вася",
                InputError::Username(UsernameError::Charset),
            ),
            (
                "Иван, 01.01, @v",
                InputError::Username(UsernameError::TooShort),
            ),
            (
                "Иван, 01.01, @ivan_ivanov, лишнее",
                InputError::TooManyFields,
            ),
            ("Иван, 01.01, , ", InputError::TooManyFields),
            ("Иван, 01.01, @ivan_ivanov,,", InputError::TooManyFields),
            (
                "Иван, 01.01.2027",
                InputError::Date(DateError::YearInFuture { year: 2027 }),
            ),
        ];
        for &(input, expected) in cases {
            assert_eq!(parse_add_line(input, NOW), Err(expected), "{input:?}");
        }
    }

    #[test]
    fn first_failing_field_wins() {
        assert_eq!(
            parse_add_line("a/b, 99.99, @x", NOW),
            Err(InputError::Name(NameError::Forbidden(ForbiddenChar::Slash)))
        );
        assert_eq!(
            parse_add_line("Иван, 99.99, @x", NOW),
            Err(InputError::Date(DateError::MonthOutOfRange { month: 99 }))
        );
    }

    #[test]
    fn rejects_oversized_input() {
        let huge = format!("{}, 01.01", "а".repeat(ADD_LINE_MAX_BYTES));
        assert_eq!(parse_add_line(&huge, NOW), Err(InputError::TooLong));
        let long_name = format!("{}, 01.01", "а".repeat(65));
        assert_eq!(
            parse_add_line(&long_name, NOW),
            Err(InputError::Name(NameError::TooLong))
        );
    }

    #[test]
    fn result_date_is_usable() {
        let a = parse_add_line("Иван, 29.02.2024", NOW).unwrap();
        assert_eq!(a.date.day_month(), DayMonth::new(29, 2).unwrap());
        assert_eq!(a.date.year(), Some(2024));
    }

    #[test]
    fn error_codes_delegate_to_fields() {
        assert_eq!(
            InputError::MissingSeparator.code(),
            "input_missing_separator"
        );
        assert_eq!(InputError::Date(DateError::Empty).code(), "date_empty");
        assert_eq!(InputError::Name(NameError::Url).code(), "name_url");
        assert_eq!(
            InputError::Username(UsernameError::TooLong).code(),
            "username_too_long"
        );
    }

    #[test]
    fn errors_do_not_leak_input() {
        let e = parse_add_line("Секретов, 31.04.1985", NOW).unwrap_err();
        let text = format!("{e:?} {e}");
        assert!(
            !text.contains("Секретов") && !text.contains("31") && !text.contains("1985"),
            "{text}"
        );
        let ok = parse_add_line("Секретов, 17.08.1985, @secret_user", NOW).unwrap();
        let dbg = format!("{ok:?}");
        assert!(
            !dbg.contains("Секретов") && !dbg.contains("17") && !dbg.contains("secret"),
            "{dbg}"
        );
    }

    proptest! {
        #[test]
        fn parse_add_line_never_panics(s in "\\PC*") {
            let _ = parse_add_line(&s, NOW);
        }

        #[test]
        fn parse_add_line_any_unicode_never_panics(s in any::<String>(), year in i32::MIN..i32::MAX) {
            let _ = parse_add_line(&s, year);
        }

        #[test]
        fn structured_lines_never_panic(
            name in "\\PC{0,70}",
            sep in "[,;]",
            date in "[0-9٠-٩.\\-/ ]{0,12}",
            user in "(@?[A-Za-z0-9_]{0,40})?",
        ) {
            let line = format!("{name}{sep}{date}{sep}{user}");
            if let Ok(a) = parse_add_line(&line, NOW) {
                let m = u32::from(a.date.day_month().month());
                let d = u32::from(a.date.day_month().day());
                prop_assert!(chrono::NaiveDate::from_ymd_opt(2000, m, d).is_some());
            }
        }
    }
}
