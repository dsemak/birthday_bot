//! Greeting template of a chat and the age shown in reminders.
//!
//! A template is plain text with `{names}`, `{name}`, `{username}` and `{age}`
//! placeholders; it is escaped like any other text. `{names}` may occur once and never
//! with a per-person placeholder, so a reminder cannot grow quadratically.
//! Substitution is a single pass, so substituted values are never expanded again.

use std::fmt;

use chrono::{Datelike, NaiveDate};
use thiserror::Error;

use super::text::is_always_invisible;

/// Longest template in characters (`chats.template` `CHECK`).
const TEMPLATE_MAX_CHARS: usize = 1000;

/// Most placeholders one template may contain.
const TEMPLATE_MAX_PLACEHOLDERS: usize = 10;

/// Oldest age shown in a reminder; a larger one is a typo in the year.
const MAX_SHOWN_AGE: u32 = 150;

/// A placeholder of the template language.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Placeholder {
    /// `{names}`: every person of the section.
    Names,
    /// `{name}`: one person.
    Name,
    /// `{username}`: `@username` of one person, or nothing.
    Username,
    /// `{age}`: the age one person turns, or nothing.
    Age,
}

impl Placeholder {
    /// Every placeholder, in the order the help lists them.
    pub const ALL: [Placeholder; 4] = [Self::Names, Self::Name, Self::Username, Self::Age];

    /// The name between the braces.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Names => "names",
            Self::Name => "name",
            Self::Username => "username",
            Self::Age => "age",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.as_str() == name)
    }

    /// Whether the placeholder takes the value of one person.
    const fn is_per_person(self) -> bool {
        matches!(self, Self::Name | Self::Username | Self::Age)
    }
}

/// Why a template was rejected. Carries no part of the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum TemplateError {
    /// Nothing but whitespace.
    #[error("template is empty")]
    Empty,
    /// Longer than [`TEMPLATE_MAX_CHARS`] characters.
    #[error("template is longer than {max} characters")]
    TooLong {
        /// The limit.
        max: usize,
    },
    /// A control (other than a line break), separator or invisible character.
    #[error("template contains a control or invisible character")]
    ForbiddenChar,
    /// A name in placeholder syntax that is not a placeholder.
    #[error("template contains an unknown placeholder")]
    UnknownPlaceholder,
    /// More than [`TEMPLATE_MAX_PLACEHOLDERS`] placeholders.
    #[error("template contains more than {max} placeholders")]
    TooManyPlaceholders {
        /// The limit.
        max: usize,
    },
    /// `{names}` occurs more than once.
    #[error("template contains the list placeholder more than once")]
    RepeatedNames,
    /// `{names}` together with `{name}`, `{username}` or `{age}`.
    #[error("template mixes the list placeholder with per-person placeholders")]
    NamesInPerPerson,
}

impl TemplateError {
    /// Stable code for logs.
    pub const fn code(self) -> &'static str {
        match self {
            Self::Empty => "template_empty",
            Self::TooLong { .. } => "template_too_long",
            Self::ForbiddenChar => "template_forbidden_char",
            Self::UnknownPlaceholder => "template_unknown_placeholder",
            Self::TooManyPlaceholders { .. } => "template_too_many_placeholders",
            Self::RepeatedNames => "template_repeated_names",
            Self::NamesInPerPerson => "template_names_in_per_person",
        }
    }
}

/// One piece of a parsed template.
#[derive(Clone, PartialEq, Eq)]
enum Segment {
    Text(String),
    Placeholder(Placeholder),
}

/// A validated greeting template; `Debug` never prints the text.
#[derive(Clone, PartialEq, Eq)]
pub struct Template {
    /// The normalized text, as stored in `chats.template`.
    text: String,
    segments: Vec<Segment>,
}

impl fmt::Debug for Template {
    /// Prints only the shape, never the text.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Template")
            .field("chars", &self.text.chars().count())
            .field("per_person", &self.is_per_person())
            .finish_non_exhaustive()
    }
}

/// Values substituted into one rendering of a template.
///
/// Inserted verbatim; escaping is done afterwards by the HTML builder.
#[derive(Clone, Copy, Default)]
pub struct TemplateValues<'a> {
    /// `{names}`.
    pub names: &'a str,
    /// `{name}`.
    pub name: &'a str,
    /// `{username}` (with `@`), or empty.
    pub username: &'a str,
    /// `{age}`, or empty.
    pub age: &'a str,
}

impl fmt::Debug for TemplateValues<'_> {
    /// Values are personal data and are never printed.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TemplateValues(..)")
    }
}

impl Template {
    /// Validates and parses `input`; the error names the first rule that failed.
    pub fn parse(input: &str) -> Result<Self, TemplateError> {
        let normalized = input.replace("\r\n", "\n").replace('\r', "\n");
        let text = normalized.trim();
        if text.is_empty() {
            return Err(TemplateError::Empty);
        }
        if text.chars().count() > TEMPLATE_MAX_CHARS {
            return Err(TemplateError::TooLong {
                max: TEMPLATE_MAX_CHARS,
            });
        }
        if text.chars().any(is_forbidden) {
            return Err(TemplateError::ForbiddenChar);
        }
        let segments = parse_segments(text)?;
        let placeholders = segments
            .iter()
            .filter(|s| matches!(s, Segment::Placeholder(_)))
            .count();
        if placeholders > TEMPLATE_MAX_PLACEHOLDERS {
            return Err(TemplateError::TooManyPlaceholders {
                max: TEMPLATE_MAX_PLACEHOLDERS,
            });
        }
        let names = segments
            .iter()
            .filter(|s| matches!(s, Segment::Placeholder(Placeholder::Names)))
            .count();
        if names > 1 {
            return Err(TemplateError::RepeatedNames);
        }
        let per_person = segments
            .iter()
            .any(|s| matches!(s, Segment::Placeholder(p) if p.is_per_person()));
        if names == 1 && per_person {
            return Err(TemplateError::NamesInPerPerson);
        }
        Ok(Self {
            text: text.to_owned(),
            segments,
        })
    }

    /// The normalized text, as it is stored and shown to the chat.
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Whether the template is repeated for every person (`{name}`, `{username}`, `{age}`).
    pub fn is_per_person(&self) -> bool {
        self.placeholders().any(Placeholder::is_per_person)
    }

    /// Whether the template names the people itself; otherwise the reminder lists them.
    pub fn mentions_people(&self) -> bool {
        self.placeholders()
            .any(|p| matches!(p, Placeholder::Names | Placeholder::Name))
    }

    /// Whether `placeholder` occurs in the template.
    pub fn uses(&self, placeholder: Placeholder) -> bool {
        self.placeholders().any(|p| p == placeholder)
    }

    /// Substitutes `values` in a single pass.
    pub fn render(&self, values: &TemplateValues<'_>) -> String {
        let mut out = String::with_capacity(self.text.len() + 64);
        for segment in &self.segments {
            match segment {
                Segment::Text(text) => out.push_str(text),
                Segment::Placeholder(p) => out.push_str(match p {
                    Placeholder::Names => values.names,
                    Placeholder::Name => values.name,
                    Placeholder::Username => values.username,
                    Placeholder::Age => values.age,
                }),
            }
        }
        out
    }

    fn placeholders(&self) -> impl Iterator<Item = Placeholder> + '_ {
        self.segments.iter().filter_map(|s| match s {
            Segment::Placeholder(p) => Some(*p),
            Segment::Text(_) => None,
        })
    }
}

/// Characters a template may not contain.
fn is_forbidden(c: char) -> bool {
    (c.is_control() && c != '\n') || matches!(c, '\u{2028}' | '\u{2029}') || is_always_invisible(c)
}

/// Splits `text` into text and placeholder segments.
fn parse_segments(text: &str) -> Result<Vec<Segment>, TemplateError> {
    let mut segments = Vec::new();
    let mut plain = String::new();
    let mut rest = text;
    while let Some(open) = rest.find('{') {
        plain.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        match parse_placeholder_name(after) {
            Some(name) => {
                let placeholder =
                    Placeholder::from_name(name).ok_or(TemplateError::UnknownPlaceholder)?;
                if !plain.is_empty() {
                    segments.push(Segment::Text(std::mem::take(&mut plain)));
                }
                segments.push(Segment::Placeholder(placeholder));
                rest = &after[name.len() + 1..];
            }
            None => {
                plain.push('{');
                rest = after;
            }
        }
    }
    plain.push_str(rest);
    if !plain.is_empty() {
        segments.push(Segment::Text(plain));
    }
    Ok(segments)
}

/// Returns `name` if `s` starts with `name}` in placeholder syntax (`[a-z_]+`).
fn parse_placeholder_name(s: &str) -> Option<&str> {
    let close = s.find('}')?;
    let name = s.get(..close)?;
    let valid = !name.is_empty() && name.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
    valid.then_some(name)
}

/// The age a person born in `birth_year` turns on `occurrence`, if plausible.
#[must_use]
pub fn age_on(birth_year: u16, occurrence: NaiveDate) -> Option<u32> {
    let age = occurrence.year().checked_sub(i32::from(birth_year))?;
    let age = u32::try_from(age).ok()?;
    (1..=MAX_SHOWN_AGE).contains(&age).then_some(age)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values<'a>(
        names: &'a str,
        name: &'a str,
        username: &'a str,
        age: &'a str,
    ) -> TemplateValues<'a> {
        TemplateValues {
            names,
            name,
            username,
            age,
        }
    }

    #[test]
    fn names_template_renders_list_once() {
        let t = Template::parse("Поздравьте {names} с днём рождения 🎉").unwrap();
        assert!(!t.is_per_person());
        assert!(t.mentions_people());
        assert_eq!(
            t.render(&values("Иван, Мария", "", "", "")),
            "Поздравьте Иван, Мария с днём рождения 🎉"
        );
    }

    #[test]
    fn per_person_placeholders() {
        let t = Template::parse("{name} {username} — {age}!").unwrap();
        assert!(t.is_per_person());
        assert!(t.uses(Placeholder::Age));
        assert!(!t.uses(Placeholder::Names));
        assert_eq!(
            t.render(&values("", "Иван", "@ivan", "35")),
            "Иван @ivan — 35!"
        );
        assert_eq!(t.render(&values("", "Мария", "", "")), "Мария  — !");
    }

    #[test]
    fn template_without_placeholders_does_not_mention_people() {
        let t = Template::parse("С праздником!").unwrap();
        assert!(!t.mentions_people());
        assert!(!t.is_per_person());
        assert_eq!(t.render(&TemplateValues::default()), "С праздником!");
    }

    #[test]
    fn values_are_inserted_verbatim_and_not_expanded() {
        let t = Template::parse("{name}").unwrap();
        assert_eq!(t.render(&values("x", "{names}", "", "")), "{names}");
        let t = Template::parse("<b>{name}</b> & co").unwrap();
        // Markup stays text here; escaping is the HTML builder's job.
        assert_eq!(t.render(&values("", "<i>", "", "")), "<b><i></b> & co");
    }

    #[test]
    fn braces_that_are_not_placeholders_are_text() {
        let t = Template::parse("{ } {Имя} {1} {} {name").unwrap();
        assert_eq!(
            t.render(&TemplateValues::default()),
            "{ } {Имя} {1} {} {name"
        );
        assert!(!t.is_per_person());
    }

    #[test]
    fn unknown_placeholder_is_rejected() {
        assert_eq!(
            Template::parse("Привет, {nmae}"),
            Err(TemplateError::UnknownPlaceholder)
        );
        assert_eq!(
            Template::parse("{user_name}"),
            Err(TemplateError::UnknownPlaceholder)
        );
    }

    #[test]
    fn length_limit_is_1000_characters() {
        let ok = "я".repeat(TEMPLATE_MAX_CHARS);
        assert!(Template::parse(&ok).is_ok());
        let long = "я".repeat(TEMPLATE_MAX_CHARS + 1);
        assert_eq!(
            Template::parse(&long),
            Err(TemplateError::TooLong {
                max: TEMPLATE_MAX_CHARS
            })
        );
        // Surrounding whitespace does not count.
        assert!(Template::parse(&format!("  {ok}\n")).is_ok());
    }

    #[test]
    fn empty_template_is_rejected() {
        assert_eq!(Template::parse(""), Err(TemplateError::Empty));
        assert_eq!(Template::parse(" \n\t "), Err(TemplateError::Empty));
    }

    #[test]
    fn control_and_invisible_characters_are_rejected() {
        for bad in [
            "a\u{0}b",
            "a\u{7}b",
            "a\tb",
            "a\u{202E}b",
            "a\u{200B}b",
            "a\u{2028}b",
            "a\u{2029}b",
            "a\u{FEFF}b",
        ] {
            assert_eq!(
                Template::parse(bad),
                Err(TemplateError::ForbiddenChar),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn line_breaks_are_kept_and_normalized() {
        let t = Template::parse("Строка 1\r\nСтрока 2\rСтрока 3").unwrap();
        assert_eq!(t.as_str(), "Строка 1\nСтрока 2\nСтрока 3");
    }

    #[test]
    fn placeholder_count_is_limited() {
        let ok = "{name}".repeat(TEMPLATE_MAX_PLACEHOLDERS);
        assert!(Template::parse(&ok).is_ok());
        let many = "{name}".repeat(TEMPLATE_MAX_PLACEHOLDERS + 1);
        assert_eq!(
            Template::parse(&many),
            Err(TemplateError::TooManyPlaceholders {
                max: TEMPLATE_MAX_PLACEHOLDERS
            })
        );
    }

    #[test]
    fn names_placeholder_once() {
        assert!(Template::parse("Поздравьте {names}!").is_ok());
        assert_eq!(
            Template::parse("{names} и ещё раз {names}"),
            Err(TemplateError::RepeatedNames)
        );
        assert_eq!(
            Template::parse(&"{names}".repeat(TEMPLATE_MAX_PLACEHOLDERS)),
            Err(TemplateError::RepeatedNames)
        );
    }

    #[test]
    fn names_rejected_in_per_person_template() {
        for text in [
            "{name} {names}",
            "{username}: {names}",
            "{names} — {age}",
            "{name} {names}{names}",
        ] {
            let err = Template::parse(text).unwrap_err();
            assert!(
                matches!(
                    err,
                    TemplateError::NamesInPerPerson | TemplateError::RepeatedNames
                ),
                "{text}: {err:?}"
            );
        }
        assert_eq!(
            Template::parse("{name} {names}"),
            Err(TemplateError::NamesInPerPerson)
        );
    }

    #[test]
    fn debug_hides_text() {
        let t = Template::parse("Секрет Qwzxv {name}").unwrap();
        let debug = format!("{t:?}");
        assert!(!debug.contains("Qwzxv"), "{debug}");
        assert!(!debug.contains("Секрет"), "{debug}");
        let v = values("Qwzxv", "Qwzxv", "@q", "1");
        assert_eq!(format!("{v:?}"), "TemplateValues(..)");
        for error in [
            TemplateError::Empty,
            TemplateError::TooLong { max: 1 },
            TemplateError::ForbiddenChar,
            TemplateError::UnknownPlaceholder,
            TemplateError::TooManyPlaceholders { max: 1 },
            TemplateError::RepeatedNames,
            TemplateError::NamesInPerPerson,
        ] {
            assert!(error.code().starts_with("template_"));
        }
    }

    #[test]
    fn age_on_occurrence_year() {
        let d = |y, m, day| NaiveDate::from_ymd_opt(y, m, day).unwrap();
        assert_eq!(age_on(1990, d(2025, 3, 18)), Some(35));
        assert_eq!(age_on(2024, d(2025, 1, 1)), Some(1));
        // Born this year or later, or an absurd year: nothing is shown.
        assert_eq!(age_on(2025, d(2025, 3, 18)), None);
        assert_eq!(age_on(2030, d(2025, 3, 18)), None);
        assert_eq!(age_on(1800, d(2025, 3, 18)), None);
        assert_eq!(age_on(1875, d(2025, 3, 18)), Some(150));
    }

    proptest::proptest! {
        #[test]
        fn parse_never_panics_and_respects_limits(input in "\\PC{0,1200}") {
            if let Ok(t) = Template::parse(&input) {
                proptest::prop_assert!(t.as_str().chars().count() <= TEMPLATE_MAX_CHARS);
                proptest::prop_assert!(!t.as_str().is_empty());
                let _ = t.render(&TemplateValues::default());
            }
        }
    }
}
