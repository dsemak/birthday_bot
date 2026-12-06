//! Free-text note attached to a record.
//!
//! At most 100 characters after trimming, no control or invisible characters
//! (same invisible-character rules as names).

use std::fmt;

use thiserror::Error;
use unicode_segmentation::UnicodeSegmentation;

use super::limits::NOTE_MAX_CHARS;
use super::text::{grapheme_has_hidden, is_always_invisible};

/// Why a note was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum NoteError {
    /// Nothing left after trimming.
    #[error("note is empty")]
    Empty,
    /// Longer than 100 characters.
    #[error("note is too long")]
    TooLong,
    /// Contains a control or invisible formatting character.
    #[error("note contains a control character")]
    ControlChar,
}

/// A validated note; `Debug` never prints the content.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Note(String);

impl Note {
    /// Validates a note typed by a user.
    pub fn parse(input: &str) -> Result<Self, NoteError> {
        let s = input.trim();
        if s.is_empty() {
            return Err(NoteError::Empty);
        }
        if s.chars().any(|c| {
            c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') || is_always_invisible(c)
        }) {
            return Err(NoteError::ControlChar);
        }
        if s.chars().nth(NOTE_MAX_CHARS).is_some() {
            return Err(NoteError::TooLong);
        }
        if s.graphemes(true).any(grapheme_has_hidden) {
            return Err(NoteError::ControlChar);
        }
        Ok(Self(s.to_owned()))
    }

    /// Wraps a value read from storage without re-validating it.
    pub fn from_stored(note: String) -> Self {
        Self(note)
    }

    /// The note text.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Consumes the value and returns the text.
    pub fn into_string(self) -> String {
        self.0
    }
}

impl fmt::Debug for Note {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Note(<redacted>)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn note_length_boundary() {
        let n100 = "я".repeat(100);
        assert_eq!(Note::parse(&n100).unwrap().as_str(), n100);
        assert_eq!(Note::parse(&"я".repeat(101)), Err(NoteError::TooLong));
        assert_eq!(
            Note::parse(&format!("  {n100}  ")).unwrap().into_string(),
            n100
        );
    }

    #[test]
    fn note_rejects_control_and_empty() {
        assert_eq!(Note::parse("   "), Err(NoteError::Empty));
        assert_eq!(Note::parse("a\nb"), Err(NoteError::ControlChar));
        assert_eq!(Note::parse("a\u{0}b"), Err(NoteError::ControlChar));
        assert_eq!(Note::parse("a\u{202E}b"), Err(NoteError::ControlChar));
        assert_eq!(Note::parse("a\u{2028}b"), Err(NoteError::ControlChar));
        for hidden in [
            "a\u{061C}b",
            "a\u{AD}b",
            "a\u{E0041}b",
            "a\u{180E}b",
            "a\u{FFF9}b",
            "a\u{3164}b",
            "\u{E0041}",
            "a\u{200D}b",
        ] {
            assert_eq!(
                Note::parse(hidden),
                Err(NoteError::ControlChar),
                "{hidden:?}"
            );
        }
        assert!(Note::parse("любит 👨\u{200D}👩\u{200D}👧 и ❤\u{FE0F}").is_ok());
        assert!(Note::parse("любит чай, не кофе! <3 @work").is_ok());
    }

    #[test]
    fn debug_does_not_leak_note() {
        let n = Note::parse("секрет").unwrap();
        assert!(!format!("{n:?}").contains("секрет"));
        assert_eq!(Note::from_stored("x".to_owned()).as_str(), "x");
    }

    proptest! {
        #[test]
        fn parse_note_never_panics(s in any::<String>()) {
            if let Ok(n) = Note::parse(&s) {
                prop_assert!(n.as_str().chars().count() <= NOTE_MAX_CHARS);
            }
        }
    }
}
