//! In-memory dialog state: kind, add-wizard steps and drafts, import preview.
//!
//! Payloads may hold personal data, so `Debug` is hand-written and hides it.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::telegram::callback::EditField;

/// Kind of a dialog (`dialogs.kind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DialogKind {
    /// Add wizard.
    Add,
    /// Editing a field of a record.
    Edit,
    /// Confirming the deletion of a record.
    DeleteConfirm,
    /// Waiting for an import file.
    ImportWait,
    /// Confirming an import preview.
    ImportConfirm,
    /// Entering a time zone.
    SettingsTz,
    /// Entering a reminder time.
    SettingsTime,
    /// Entering a greeting template.
    SettingsTemplate,
    /// Confirming `/forget`.
    ForgetConfirm,
}

impl DialogKind {
    /// Every kind, in a stable order.
    pub const ALL: [DialogKind; 9] = [
        Self::Add,
        Self::Edit,
        Self::DeleteConfirm,
        Self::ImportWait,
        Self::ImportConfirm,
        Self::SettingsTz,
        Self::SettingsTime,
        Self::SettingsTemplate,
        Self::ForgetConfirm,
    ];

    /// Value stored in `dialogs.kind`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Add => "add",
            Self::Edit => "edit",
            Self::DeleteConfirm => "delete_confirm",
            Self::ImportWait => "import_wait",
            Self::ImportConfirm => "import_confirm",
            Self::SettingsTz => "settings_tz",
            Self::SettingsTime => "settings_time",
            Self::SettingsTemplate => "settings_template",
            Self::ForgetConfirm => "forget_confirm",
        }
    }

    /// Parses a stored kind.
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == s)
    }

    /// Returns `true` if the confirmation button of this kind must carry
    /// the dialog's nonce (`v1:dely`, `v1:imp:ok`, `v1:fgt:y`).
    pub const fn requires_nonce(self) -> bool {
        matches!(
            self,
            Self::DeleteConfirm | Self::ImportConfirm | Self::ForgetConfirm
        )
    }
}

/// Step of the add wizard: Name → Date → Year → Username → Confirm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AddStep {
    /// Waiting for the name.
    Name,
    /// Waiting for the day and month.
    Date,
    /// Waiting for the year (optional).
    Year,
    /// Waiting for the username (optional).
    Username,
    /// Showing the confirmation card.
    Confirm,
}

impl AddStep {
    /// Every step, in wizard order.
    pub const ALL: [AddStep; 5] = [
        Self::Name,
        Self::Date,
        Self::Year,
        Self::Username,
        Self::Confirm,
    ];

    /// Value stored in `dialogs.step`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Date => "date",
            Self::Year => "year",
            Self::Username => "username",
            Self::Confirm => "confirm",
        }
    }

    /// Parses a stored step.
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|step| step.as_str() == s)
    }

    /// The step after this one (after input or "Skip"); `Confirm` stays `Confirm`.
    pub const fn next(self) -> Self {
        match self {
            Self::Name => Self::Date,
            Self::Date => Self::Year,
            Self::Year => Self::Username,
            Self::Username | Self::Confirm => Self::Confirm,
        }
    }

    /// Returns `true` if the step may be skipped ("Skip" button).
    pub const fn is_optional(self) -> bool {
        matches!(self, Self::Year | Self::Username)
    }
}

/// Draft of the add wizard (validated values); `Debug` hides the name and username.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AddDraft {
    /// Normalized name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Day of month.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub day: Option<u8>,
    /// Month (1–12).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub month: Option<u8>,
    /// Birth year.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<i32>,
    /// Username without `@`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
}

impl fmt::Debug for AddDraft {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AddDraft")
            .field("name", &self.name.as_ref().map(|_| "<redacted>"))
            .field("date", &(self.day.is_some() && self.month.is_some()))
            .field("year", &self.year.is_some())
            .field("username", &self.username.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// Validated import preview row, kept until confirmed; `Debug` hides every value.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportRow {
    /// Normalized name.
    pub name: String,
    /// Day of month.
    pub day: u8,
    /// Month (1–12).
    pub month: u8,
    /// Birth year.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<i32>,
    /// Username without `@`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// Note.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl fmt::Debug for ImportRow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ImportRow(<redacted>)")
    }
}

/// What the dialog waits for at its current step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputExpectation {
    /// A text message (reply to the prompt in a group).
    Text,
    /// A document (import file).
    Document,
    /// Only a button press; text is ignored.
    Buttons,
}

/// A dialog with its state; `Debug` shows the number of import rows, not the rows.
#[derive(Clone, PartialEq, Eq)]
pub enum Dialog {
    /// Add wizard at a step with the draft so far.
    Add(AddStep, AddDraft),
    /// Waiting for the new value of a field of a record.
    Edit {
        /// Record id.
        birthday_id: i64,
        /// Field being edited.
        field: EditField,
    },
    /// Waiting for the deletion to be confirmed.
    DeleteConfirm {
        /// Record id.
        birthday_id: i64,
    },
    /// Waiting for an import file.
    ImportWait,
    /// Waiting for an import preview to be confirmed.
    ImportConfirm {
        /// Parsed rows (at most the import quota).
        rows: Vec<ImportRow>,
    },
    /// Waiting for a time zone.
    SettingsTz,
    /// Waiting for a reminder time.
    SettingsTime,
    /// Waiting for a greeting template.
    SettingsTemplate,
    /// Waiting for `/forget` to be confirmed.
    ForgetConfirm,
}

impl fmt::Debug for Dialog {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Add(step, draft) => f.debug_tuple("Add").field(step).field(draft).finish(),
            Self::Edit { birthday_id, field } => f
                .debug_struct("Edit")
                .field("birthday_id", birthday_id)
                .field("field", field)
                .finish(),
            Self::DeleteConfirm { birthday_id } => f
                .debug_struct("DeleteConfirm")
                .field("birthday_id", birthday_id)
                .finish(),
            Self::ImportWait => f.write_str("ImportWait"),
            Self::ImportConfirm { rows } => f
                .debug_struct("ImportConfirm")
                .field("rows", &rows.len())
                .finish(),
            Self::SettingsTz => f.write_str("SettingsTz"),
            Self::SettingsTime => f.write_str("SettingsTime"),
            Self::SettingsTemplate => f.write_str("SettingsTemplate"),
            Self::ForgetConfirm => f.write_str("ForgetConfirm"),
        }
    }
}

impl Dialog {
    /// Kind of the dialog.
    pub const fn kind(&self) -> DialogKind {
        match self {
            Self::Add(..) => DialogKind::Add,
            Self::Edit { .. } => DialogKind::Edit,
            Self::DeleteConfirm { .. } => DialogKind::DeleteConfirm,
            Self::ImportWait => DialogKind::ImportWait,
            Self::ImportConfirm { .. } => DialogKind::ImportConfirm,
            Self::SettingsTz => DialogKind::SettingsTz,
            Self::SettingsTime => DialogKind::SettingsTime,
            Self::SettingsTemplate => DialogKind::SettingsTemplate,
            Self::ForgetConfirm => DialogKind::ForgetConfirm,
        }
    }

    /// What the dialog waits for now.
    pub const fn input_expected(&self) -> InputExpectation {
        match self {
            Self::Add(AddStep::Confirm, _)
            | Self::DeleteConfirm { .. }
            | Self::ImportConfirm { .. }
            | Self::ForgetConfirm => InputExpectation::Buttons,
            Self::ImportWait => InputExpectation::Document,
            Self::Add(..)
            | Self::Edit { .. }
            | Self::SettingsTz
            | Self::SettingsTime
            | Self::SettingsTemplate => InputExpectation::Text,
        }
    }

    /// Record the dialog refers to, if any.
    pub const fn birthday_id(&self) -> Option<i64> {
        match self {
            Self::Edit { birthday_id, .. } | Self::DeleteConfirm { birthday_id } => {
                Some(*birthday_id)
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft() -> AddDraft {
        AddDraft {
            name: Some("Тестовый Персонаж".into()),
            day: Some(14),
            month: Some(3),
            year: None,
            username: None,
        }
    }

    #[test]
    fn add_steps_follow_wizard_order() {
        let mut step = AddStep::Name;
        let mut seen = vec![step];
        while step != AddStep::Confirm {
            step = step.next();
            seen.push(step);
        }
        assert_eq!(seen, AddStep::ALL);
        assert_eq!(AddStep::Confirm.next(), AddStep::Confirm);
        assert!(AddStep::Year.is_optional());
        assert!(AddStep::Username.is_optional());
        assert!(!AddStep::Name.is_optional());
        assert!(!AddStep::Date.is_optional());
        assert!(!AddStep::Confirm.is_optional());
    }

    #[test]
    fn input_expectation_per_dialog() {
        assert_eq!(
            Dialog::Add(AddStep::Name, AddDraft::default()).input_expected(),
            InputExpectation::Text
        );
        assert_eq!(
            Dialog::Add(AddStep::Confirm, AddDraft::default()).input_expected(),
            InputExpectation::Buttons
        );
        assert_eq!(
            Dialog::ImportWait.input_expected(),
            InputExpectation::Document
        );
        assert_eq!(
            Dialog::ForgetConfirm.input_expected(),
            InputExpectation::Buttons
        );
        assert_eq!(Dialog::SettingsTz.input_expected(), InputExpectation::Text);
    }

    #[test]
    fn debug_hides_personal_data() {
        let dialog = Dialog::ImportConfirm {
            rows: vec![ImportRow {
                name: "Синтетика".into(),
                day: 1,
                month: 1,
                year: None,
                username: Some("synthetic_user".into()),
                note: Some("заметка".into()),
            }],
        };
        let add = Dialog::Add(AddStep::Year, draft());
        for text in [format!("{dialog:?}"), format!("{add:?}")] {
            for secret in ["Синтетика", "synthetic_user", "заметка", "Тестовый"]
            {
                assert!(!text.contains(secret), "{text}");
            }
        }
    }
}
