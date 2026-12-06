//! Person names.
//!
//! [`PersonName::parse`] is the strict profile for every input path: no control
//! characters, no `/`, `@`, `_`, nothing Telegram could auto-link, only letters, digits,
//! emoji and a few punctuation marks, at most 64 grapheme clusters.

use std::borrow::Cow;
use std::fmt;

use thiserror::Error;
use unicode_segmentation::UnicodeSegmentation;

use super::limits::{NAME_MAX_CHARS_PER_GRAPHEME, NAME_MAX_GRAPHEMES};
use super::text::{grapheme_has_hidden, is_always_invisible, is_extended_pictographic};

/// Raw byte cap checked before segmentation; leaves room for whitespace collapsed later.
const NAME_MAX_RAW_BYTES: usize = NAME_MAX_GRAPHEMES * NAME_MAX_CHARS_PER_GRAPHEME * 4 * 2;

/// A character forbidden in names regardless of context.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ForbiddenChar {
    /// `/`: bot commands and URLs.
    Slash,
    /// `@`: mentions.
    At,
    /// `_`: markup.
    Underscore,
}

/// Why a name was rejected by the strict profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Error)]
pub enum NameError {
    /// Nothing left after trimming.
    #[error("name is empty")]
    Empty,
    /// More than 64 grapheme clusters (or an input far too long to count).
    #[error("name is too long")]
    TooLong,
    /// Contains a line break.
    #[error("name contains a line break")]
    LineBreak,
    /// Contains a control or invisible formatting character.
    #[error("name contains a control character")]
    ControlChar,
    /// Contains `/`, `@` or `_`.
    #[error("name contains a forbidden character")]
    Forbidden(ForbiddenChar),
    /// Looks like a URL or a domain name.
    #[error("name looks like a link")]
    Url,
    /// Contains a character outside the allowed set (punctuation, symbols).
    #[error("name contains a character that is not allowed")]
    Charset,
    /// One grapheme cluster is unreasonably long (stacked combining marks).
    #[error("name contains an overly complex character")]
    TooComplex,
}

impl NameError {
    /// Stable machine code (logs, metrics, i18n keys).
    pub fn code(self) -> &'static str {
        match self {
            Self::Empty => "name_empty",
            Self::TooLong => "name_too_long",
            Self::LineBreak => "name_line_break",
            Self::ControlChar => "name_control_char",
            Self::Forbidden(ForbiddenChar::Slash) => "name_slash",
            Self::Forbidden(ForbiddenChar::At) => "name_at",
            Self::Forbidden(ForbiddenChar::Underscore) => "name_underscore",
            Self::Url => "name_url",
            Self::Charset => "name_charset",
            Self::TooComplex => "name_too_complex",
        }
    }
}

/// A normalised person name; `Debug` never prints it.
///
/// Stored v1 names ([`PersonName::from_stored`]) may be longer than 64 graphemes.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct PersonName(String);

impl PersonName {
    /// Strict validation and normalisation for user input.
    pub fn parse(input: &str) -> Result<Self, NameError> {
        if input.len() > NAME_MAX_RAW_BYTES {
            return Err(NameError::TooLong);
        }
        for c in input.chars() {
            if is_line_break(c) {
                return Err(NameError::LineBreak);
            }
            if c.is_control() || is_always_invisible(c) {
                return Err(NameError::ControlChar);
            }
        }
        let name = normalize_whitespace(input);
        if name.is_empty() {
            return Err(NameError::Empty);
        }
        if let Some(f) = name.chars().find_map(forbidden_kind) {
            return Err(NameError::Forbidden(f));
        }
        if looks_like_link(&name) {
            return Err(NameError::Url);
        }
        let mut count = 0usize;
        for g in name.graphemes(true) {
            count += 1;
            if count > NAME_MAX_GRAPHEMES {
                return Err(NameError::TooLong);
            }
            check_grapheme(g)?;
        }
        Ok(Self(name))
    }

    /// Wraps a name read from storage without re-validating it.
    pub fn from_stored(name: String) -> Self {
        Self(name)
    }

    /// The normalised name.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Consumes the value and returns the normalised name.
    pub fn into_string(self) -> String {
        self.0
    }

    /// `birthdays.name_key` for duplicate detection and search; see [`name_key`].
    pub fn key(&self) -> String {
        name_key(&self.0)
    }

    /// The first `max` grapheme clusters, followed by `…` if the name is longer.
    pub fn truncated(&self, max: usize) -> Cow<'_, str> {
        let mut graphemes = self.0.grapheme_indices(true);
        match graphemes.nth(max) {
            None => Cow::Borrowed(&self.0),
            Some((cut, _)) => {
                let head = self.0.get(..cut).unwrap_or(&self.0);
                Cow::Owned(format!("{head}…"))
            }
        }
    }
}

impl fmt::Debug for PersonName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PersonName(<redacted>)")
    }
}

/// Trims and collapses every run of Unicode whitespace into one ASCII space.
fn normalize_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for word in input.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

/// `name_key` for any string: whitespace-normalised and lower-cased.
///
/// No case folding or NFC normalisation: that needs another dependency, and Telegram
/// clients already send NFC text.
pub fn name_key(name: &str) -> String {
    normalize_whitespace(name).to_lowercase()
}

fn is_line_break(c: char) -> bool {
    matches!(
        c,
        '\n' | '\r' | '\u{0B}' | '\u{0C}' | '\u{85}' | '\u{2028}' | '\u{2029}'
    )
}

fn forbidden_kind(c: char) -> Option<ForbiddenChar> {
    match c {
        '/' => Some(ForbiddenChar::Slash),
        '@' => Some(ForbiddenChar::At),
        '_' => Some(ForbiddenChar::Underscore),
        _ => None,
    }
}

/// Matches the shape of a domain Telegram auto-links (`example.com`, `t.me`).
///
/// Looks at the base character of each grapheme, so attached marks or joiners
/// cannot hide a domain.
fn looks_like_link(s: &str) -> bool {
    let bases: Vec<char> = s.graphemes(true).filter_map(|g| g.chars().next()).collect();
    bases.windows(4).any(|w| {
        matches!(w, [a, '.', b, c]
            if a.is_alphanumeric() && b.is_alphanumeric() && c.is_alphanumeric())
    })
}

fn check_grapheme(g: &str) -> Result<(), NameError> {
    let mut chars = g.chars();
    let Some(base) = chars.next() else {
        return Err(NameError::Charset);
    };
    if g.chars().count() > NAME_MAX_CHARS_PER_GRAPHEME {
        return Err(NameError::TooComplex);
    }
    let rest_ok = |mut rest: std::str::Chars<'_>| rest.all(is_extension_char);
    let ok = match base {
        ' ' | '-' | '\'' | '’' | '.' => chars.next().is_none(),
        '#' | '*' => {
            // Keycap sequence: `#️⃣`, `*️⃣`.
            g.contains('\u{20E3}') && rest_ok(chars)
        }
        c if is_regional_indicator(c) => {
            // A flag is exactly two regional indicators.
            matches!((chars.next(), chars.next()), (Some(second), None) if is_regional_indicator(second))
        }
        c if c.is_alphanumeric() || is_extended_pictographic(c) => rest_ok(chars),
        _ => false,
    };
    if !ok {
        return Err(NameError::Charset);
    }
    if grapheme_has_hidden(g) {
        return Err(NameError::ControlChar);
    }
    Ok(())
}

/// Characters allowed after the base of a grapheme cluster; whether an invisible
/// one fits its base is checked separately by `grapheme_has_hidden`.
fn is_extension_char(c: char) -> bool {
    !c.is_control() && !c.is_whitespace() && !is_always_invisible(c) && forbidden_kind(c).is_none()
}

fn is_regional_indicator(c: char) -> bool {
    ('\u{1F1E6}'..='\u{1F1FF}').contains(&c)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn ok(s: &str) -> String {
        PersonName::parse(s)
            .unwrap_or_else(|e| panic!("{s:?} must be accepted: {e:?}"))
            .into_string()
    }

    #[test]
    fn accepts_names_rejected_by_v1() {
        assert_eq!(ok("Анна-Мария"), "Анна-Мария");
        assert_eq!(ok("O'Brien"), "O'Brien");
        assert_eq!(ok("O’Brien"), "O’Brien");
        assert_eq!(ok("Иван Иванович Петров"), "Иван Иванович Петров");
        assert_eq!(ok("  Иван  "), "Иван");
        assert_eq!(ok("Иван \u{A0}  Петров"), "Иван Петров");
    }

    #[test]
    fn accepts_digits_and_emoji() {
        for s in [
            "Мама ❤️",
            "Саша 2",
            "👨‍👩‍👧 Семья",
            "Петя 👍🏽",
            "Команда 🇷🇺",
            "Номер #️⃣",
            "Номер 1️⃣",
            "England 🏴󠁧󠁢󠁥󠁮󠁧󠁿",
            "👩🏻‍❤️‍💋‍👨🏼",
            "Петров И.И.",
            "A.B. Smith",
            "Jr.",
            "張偉",
            "محمد",
            "Zoë",
            "\u{419}оан",  // precomposed Й
            "И\u{306}оан", // И + combining breve
            "김민준",
            "Иван ٢",
        ] {
            ok(s);
        }
    }

    #[test]
    fn rejects_dangerous_names() {
        let cases: &[(&str, NameError)] = &[
            ("Иван\nПетров", NameError::LineBreak),
            ("Иван\r\nПетров", NameError::LineBreak),
            ("Иван\u{2028}Петров", NameError::LineBreak),
            ("Иван\u{7}", NameError::ControlChar),
            ("Иван\tПетров\u{0}", NameError::ControlChar),
            ("Иван\u{202E}вонаП", NameError::ControlChar),
            ("Иван\u{200B}Петров", NameError::ControlChar),
            ("@Вася", NameError::Forbidden(ForbiddenChar::At)),
            ("@ivan", NameError::Forbidden(ForbiddenChar::At)),
            ("a_b", NameError::Forbidden(ForbiddenChar::Underscore)),
            ("a/b", NameError::Forbidden(ForbiddenChar::Slash)),
            ("/start", NameError::Forbidden(ForbiddenChar::Slash)),
            ("http://x.y", NameError::Forbidden(ForbiddenChar::Slash)),
            ("example.com", NameError::Url),
            ("Иван t.me", NameError::Url),
            ("пример.рф", NameError::Url),
            ("Иван <b>", NameError::Charset),
            ("Иван!", NameError::Charset),
            ("Иван, Петр", NameError::Charset),
            ("Иван;", NameError::Charset),
            ("Иван:", NameError::Charset),
            ("#hashtag", NameError::Charset),
            ("Иван $", NameError::Charset),
            ("\u{301}Иван", NameError::Charset),
            ("\u{200D}Иван", NameError::Charset),
            ("Иван \u{1F3FB}", NameError::Charset),
            ("Флаг \u{1F1F7}", NameError::Charset),
            ("", NameError::Empty),
            ("   \t ", NameError::ControlChar),
            ("    ", NameError::Empty),
            ("\u{A0}\u{3000}", NameError::Empty),
        ];
        for &(input, expected) in cases {
            assert_eq!(PersonName::parse(input), Err(expected), "{input:?}");
        }
    }

    #[test]
    fn length_64_and_65_graphemes() {
        let a64 = "а".repeat(64);
        assert_eq!(
            PersonName::parse(&a64).map(|n| n.as_str().graphemes(true).count()),
            Ok(64)
        );
        let a65 = "а".repeat(65);
        assert_eq!(PersonName::parse(&a65), Err(NameError::TooLong));

        // Multi-code-point emoji count as one grapheme each.
        let family = "👨‍👩‍👧";
        let e64 = family.repeat(64);
        assert_eq!(
            PersonName::parse(&e64).map(|n| n.as_str().graphemes(true).count()),
            Ok(64)
        );
        let e65 = family.repeat(65);
        assert_eq!(PersonName::parse(&e65), Err(NameError::TooLong));

        // Combining characters: one grapheme per letter.
        let c64 = "й".repeat(64);
        assert!(PersonName::parse(&c64).is_ok());
        let c65 = "й".repeat(65);
        assert_eq!(PersonName::parse(&c65), Err(NameError::TooLong));

        // Collapsed whitespace does not count.
        let spaced = format!("{}     {}", "а".repeat(31), "б".repeat(32));
        assert_eq!(
            PersonName::parse(&spaced).map(|n| n.as_str().graphemes(true).count()),
            Ok(64)
        );

        assert_eq!(
            PersonName::parse(&"а".repeat(5000)),
            Err(NameError::TooLong)
        );
    }

    #[test]
    fn rejects_zalgo_grapheme() {
        let zalgo = format!("И{}", "\u{301}".repeat(40));
        assert_eq!(PersonName::parse(&zalgo), Err(NameError::TooComplex));
    }

    #[test]
    fn name_key_is_lowercased_and_whitespace_normalised() {
        let n = PersonName::parse("  Иван   ИВАНОВ ").unwrap();
        assert_eq!(n.key(), "иван иванов");
        assert_eq!(name_key("Ivan\n  Ivanov"), "ivan ivanov");
    }

    #[test]
    fn name_key_is_lowercase_without_normalization() {
        assert_ne!(name_key("\u{419}"), name_key("И\u{306}"));
        assert_eq!(name_key("\u{419}"), "\u{439}");
        assert_eq!(name_key("И\u{306}"), "и\u{306}");
        assert_ne!(name_key("STRASSE"), name_key("straße"));
    }

    #[test]
    fn rejects_url_with_combining_mark() {
        for s in [
            "example\u{301}.com",
            "example.c\u{301}om",
            "cafe\u{301}.com",
            "t\u{301}.me",
        ] {
            assert_eq!(PersonName::parse(s), Err(NameError::Url), "{s:?}");
        }
    }

    #[test]
    fn rejects_url_with_zwj() {
        for s in [
            "example\u{200D}.com",
            "a\u{200C}.com",
            "ex\u{200D}.c\u{200C}om",
        ] {
            assert_eq!(PersonName::parse(s), Err(NameError::Url), "{s:?}");
        }
    }

    #[test]
    fn rejects_invisible_fillers_and_tags() {
        for s in [
            "\u{3164}",
            "\u{3164}\u{3164}",
            "Иван \u{3164}",
            "\u{FFA0}",
            "Иван\u{115F}",
            "Иван\u{1160}",
            "Ан\u{200D}на",
            "Ан\u{200C}на",
            "Anna\u{200D}",
            "Ан\u{034F}на",
            "Anna\u{E0041}\u{E0042}\u{E0043}",
            "Иван\u{E0068}\u{E0069}",
            "Иван\u{E0001}",
            "Иван\u{FE01}\u{FE02}",
            "Иван\u{FE0F}",
            "1\u{FE0F}",
            "Иван\u{E0100}",
            "Иван\u{AD}",
            "Иван\u{17B4}",
            "Иван\u{180E}",
            "🏴\u{E0067}\u{E0062}",
        ] {
            assert_eq!(PersonName::parse(s), Err(NameError::ControlChar), "{s:?}");
        }
        // Joiners stay valid where a script needs them, and in emoji.
        for s in [
            "می\u{200C}خواهم",
            "क्\u{200D}ष",
            "👨\u{200D}👩\u{200D}👧",
            "葛\u{E0100}城",
        ] {
            ok(s);
        }
    }

    #[test]
    fn truncated_view_of_long_names() {
        let n = PersonName::from_stored("я".repeat(70));
        assert_eq!(n.truncated(64), format!("{}…", "я".repeat(64)));
        let short = PersonName::from_stored("Иван".to_owned());
        assert_eq!(short.truncated(64), "Иван");
        let emoji = PersonName::from_stored("👨‍👩‍👧".repeat(3));
        assert_eq!(emoji.truncated(2), format!("{}…", "👨‍👩‍👧".repeat(2)));
    }

    #[test]
    fn debug_does_not_leak_names() {
        let n = PersonName::parse("Секретов").unwrap();
        assert!(!format!("{n:?}").contains("Секретов"));
        assert!(!format!("{}", NameError::Charset).contains("Секретов"));
    }

    #[test]
    fn error_codes_are_distinct() {
        let all = [
            NameError::Empty,
            NameError::TooLong,
            NameError::LineBreak,
            NameError::ControlChar,
            NameError::Forbidden(ForbiddenChar::Slash),
            NameError::Forbidden(ForbiddenChar::At),
            NameError::Forbidden(ForbiddenChar::Underscore),
            NameError::Url,
            NameError::Charset,
            NameError::TooComplex,
        ];
        let codes: std::collections::HashSet<_> = all.iter().map(|e| e.code()).collect();
        assert_eq!(codes.len(), all.len());
    }

    proptest! {
        #[test]
        fn parse_name_never_panics(s in "\\PC*") {
            let _ = PersonName::parse(&s);
        }

        #[test]
        fn parse_name_any_unicode_never_panics(s in any::<String>()) {
            let _ = PersonName::parse(&s);
        }

        #[test]
        fn accepted_name_satisfies_invariants(s in "\\PC{0,80}") {
            if let Ok(n) = PersonName::parse(&s) {
                let v = n.as_str();
                prop_assert!(!v.is_empty());
                prop_assert_eq!(v.trim(), v);
                prop_assert!(!v.contains("  "));
                prop_assert!(n.as_str().graphemes(true).count() <= NAME_MAX_GRAPHEMES);
                prop_assert!(!v.chars().any(|c| c.is_control() || matches!(c, '/' | '@' | '_')));
            }
        }
    }
}
