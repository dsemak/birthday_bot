//! Inline keyboards built from typed [`CallbackData`], so every button's data decodes back.
//!
//! Button labels are plain text: Telegram does not parse markup in them.

use std::fmt;

use teloxide::types::{InlineKeyboardButton, InlineKeyboardMarkup};

use super::callback::CallbackData;

/// One inline button: a plain-text label and typed callback data.
#[derive(Clone, PartialEq, Eq)]
pub struct InlineButton {
    label: String,
    data: CallbackData,
}

impl InlineButton {
    /// Creates a button.
    pub fn new(label: impl Into<String>, data: CallbackData) -> Self {
        Self {
            label: label.into(),
            data,
        }
    }

    /// The label as shown to the user.
    #[cfg(test)]
    pub fn label(&self) -> &str {
        &self.label
    }

    /// The callback data.
    #[cfg(test)]
    pub fn data(&self) -> &CallbackData {
        &self.data
    }
}

impl fmt::Debug for InlineButton {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The label may contain a name (record buttons), so it is not printed.
        f.debug_struct("InlineButton")
            .field("data", &self.data)
            .finish_non_exhaustive()
    }
}

/// Inline keyboard: rows of buttons.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct InlineKeyboard {
    rows: Vec<Vec<InlineButton>>,
}

impl InlineKeyboard {
    /// Creates an empty keyboard.
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends a row; empty rows are ignored.
    #[must_use]
    pub fn row<I>(mut self, buttons: I) -> Self
    where
        I: IntoIterator<Item = InlineButton>,
    {
        let row: Vec<InlineButton> = buttons.into_iter().collect();
        if !row.is_empty() {
            self.rows.push(row);
        }
        self
    }

    /// Appends a row with a single button.
    #[must_use]
    pub fn button(self, label: impl Into<String>, data: CallbackData) -> Self {
        self.row([InlineButton::new(label, data)])
    }

    /// The rows.
    #[cfg(test)]
    pub fn rows(&self) -> &[Vec<InlineButton>] {
        &self.rows
    }

    /// `true` when the keyboard has no buttons.
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Iterates over all buttons row by row.
    pub fn buttons(&self) -> impl Iterator<Item = &InlineButton> {
        self.rows.iter().flatten()
    }

    /// Converts to the teloxide markup with encoded callback data.
    pub fn to_markup(&self) -> InlineKeyboardMarkup {
        InlineKeyboardMarkup::new(self.rows.iter().map(|row| {
            row.iter()
                .map(|button| {
                    InlineKeyboardButton::callback(button.label.clone(), button.data.encode())
                })
                .collect::<Vec<_>>()
        }))
    }
}

impl fmt::Debug for InlineKeyboard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InlineKeyboard")
            .field("rows", &self.rows.len())
            .field("buttons", &self.buttons().count())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use teloxide::types::InlineKeyboardButtonKind;

    use super::*;

    #[test]
    fn markup_uses_encoded_callback_data() {
        let keyboard = InlineKeyboard::new()
            .row([
                InlineButton::new("◀", CallbackData::List { page: 0 }),
                InlineButton::new("▶", CallbackData::List { page: 2 }),
            ])
            .row([])
            .button("Меню", CallbackData::Menu);
        assert_eq!(keyboard.rows().len(), 2);
        assert_eq!(keyboard.buttons().count(), 3);
        let markup = keyboard.to_markup();
        let data: Vec<Vec<String>> = markup
            .inline_keyboard
            .iter()
            .map(|row| {
                row.iter()
                    .map(|b| match &b.kind {
                        InlineKeyboardButtonKind::CallbackData(d) => d.clone(),
                        other => panic!("unexpected kind {other:?}"),
                    })
                    .collect()
            })
            .collect();
        assert_eq!(
            data,
            vec![
                vec!["v1:list:0".to_owned(), "v1:list:2".to_owned()],
                vec!["v1:menu".to_owned()],
            ]
        );
        assert_eq!(markup.inline_keyboard[1][0].text, "Меню");
    }

    #[test]
    fn button_debug_hides_label() {
        let button = InlineButton::new("Zyxwvut", CallbackData::Delete { id: 1 });
        let debug = format!("{button:?}");
        assert!(!debug.contains("Zyxwvut"), "{debug}");
        assert_eq!(button.label(), "Zyxwvut");
        assert_eq!(button.data(), &CallbackData::Delete { id: 1 });
        assert!(InlineKeyboard::new().is_empty());
    }
}
