//! Encoding of a [`Dialog`] into its `(kind, step, payload)` row columns and back.
//!
//! Decoding is strict, so a row written by another version is reported as corrupt
//! instead of being misread.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use teloxide::types::MessageId;

use crate::storage::dialogs::MAX_PAYLOAD_BYTES;
use crate::telegram::callback::EditField;

use super::error::DialogError;
use super::state::{AddStep, Dialog, DialogKind, ImportRow};

/// `dialogs.step` of kinds that wait for input.
const STEP_WAIT: &str = "wait";
/// `dialogs.step` of confirmation kinds.
const STEP_CONFIRM: &str = "confirm";
/// Empty payload.
const EMPTY_PAYLOAD: &str = "{}";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EditPayload {
    birthday_id: i64,
    field: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeletePayload {
    birthday_id: i64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ImportPayload {
    rows: Vec<ImportRow>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyPayload {}

/// Code of an edited field in the `edit` payload.
pub const fn edit_field_code(field: EditField) -> &'static str {
    match field {
        EditField::Name => "name",
        EditField::Date => "date",
        EditField::Year => "year",
        EditField::Username => "username",
    }
}

/// Parses a code written by [`edit_field_code`].
pub fn parse_edit_field(s: &str) -> Option<EditField> {
    EditField::ALL
        .into_iter()
        .find(|field| edit_field_code(*field) == s)
}

/// Columns of an encoded dialog: `(kind, step, payload)`.
pub struct Encoded {
    /// `dialogs.kind`.
    pub kind: DialogKind,
    /// `dialogs.step`.
    pub step: &'static str,
    /// `dialogs.payload` (JSON).
    pub payload: String,
}

impl Dialog {
    /// Value stored in `dialogs.step`.
    pub const fn step(&self) -> &'static str {
        match self {
            Self::Add(step, _) => step.as_str(),
            Self::Edit { .. }
            | Self::ImportWait
            | Self::SettingsTz
            | Self::SettingsTime
            | Self::SettingsTemplate => STEP_WAIT,
            Self::DeleteConfirm { .. } | Self::ImportConfirm { .. } | Self::ForgetConfirm => {
                STEP_CONFIRM
            }
        }
    }

    /// Encodes the dialog into row columns; fails if the payload is too large.
    pub fn encode(&self) -> Result<Encoded, DialogError> {
        let payload = match self {
            Self::Add(_, draft) => serde_json::to_string(draft),
            Self::Edit { birthday_id, field } => serde_json::to_string(&EditPayload {
                birthday_id: *birthday_id,
                field: edit_field_code(*field).to_owned(),
            }),
            Self::DeleteConfirm { birthday_id } => serde_json::to_string(&DeletePayload {
                birthday_id: *birthday_id,
            }),
            Self::ImportConfirm { rows } => {
                serde_json::to_string(&ImportPayload { rows: rows.clone() })
            }
            Self::ImportWait
            | Self::SettingsTz
            | Self::SettingsTime
            | Self::SettingsTemplate
            | Self::ForgetConfirm => Ok(EMPTY_PAYLOAD.to_owned()),
        }
        .map_err(|_| DialogError::Encode)?;
        if payload.len() > MAX_PAYLOAD_BYTES {
            return Err(DialogError::PayloadTooLarge);
        }
        Ok(Encoded {
            kind: self.kind(),
            step: self.step(),
            payload,
        })
    }

    /// Decodes the columns of a stored row.
    pub fn decode(kind: &str, step: &str, payload: &str) -> Result<Self, DialogError> {
        fn json<T: for<'de> Deserialize<'de>>(payload: &str) -> Result<T, DialogError> {
            serde_json::from_str(payload).map_err(|_| DialogError::Corrupt {
                column: "dialogs.payload",
            })
        }
        let bad_step = || DialogError::Corrupt {
            column: "dialogs.step",
        };
        let kind = DialogKind::parse(kind).ok_or(DialogError::Corrupt {
            column: "dialogs.kind",
        })?;
        if kind == DialogKind::Add {
            let step = AddStep::parse(step).ok_or_else(bad_step)?;
            return Ok(Self::Add(step, json(payload)?));
        }
        let dialog = match kind {
            DialogKind::Add => return Err(bad_step()),
            DialogKind::Edit => {
                let p: EditPayload = json(payload)?;
                let field = parse_edit_field(&p.field).ok_or(DialogError::Corrupt {
                    column: "dialogs.payload",
                })?;
                Self::Edit {
                    birthday_id: p.birthday_id,
                    field,
                }
            }
            DialogKind::DeleteConfirm => {
                let p: DeletePayload = json(payload)?;
                Self::DeleteConfirm {
                    birthday_id: p.birthday_id,
                }
            }
            DialogKind::ImportConfirm => {
                let p: ImportPayload = json(payload)?;
                Self::ImportConfirm { rows: p.rows }
            }
            DialogKind::ImportWait => {
                json::<EmptyPayload>(payload)?;
                Self::ImportWait
            }
            DialogKind::SettingsTz => {
                json::<EmptyPayload>(payload)?;
                Self::SettingsTz
            }
            DialogKind::SettingsTime => {
                json::<EmptyPayload>(payload)?;
                Self::SettingsTime
            }
            DialogKind::SettingsTemplate => {
                json::<EmptyPayload>(payload)?;
                Self::SettingsTemplate
            }
            DialogKind::ForgetConfirm => {
                json::<EmptyPayload>(payload)?;
                Self::ForgetConfirm
            }
        };
        if dialog.step() != step {
            return Err(bad_step());
        }
        Ok(dialog)
    }
}

/// Decodes `dialogs.prompt_message_id`.
pub fn decode_prompt(value: Option<i64>) -> Result<Option<MessageId>, DialogError> {
    value
        .map(|id| {
            i32::try_from(id)
                .map(MessageId)
                .map_err(|_| DialogError::Corrupt {
                    column: "dialogs.prompt_message_id",
                })
        })
        .transpose()
}

/// Decodes `dialogs.expires_at` (unix seconds).
pub fn decode_time(seconds: i64) -> Result<DateTime<Utc>, DialogError> {
    DateTime::from_timestamp(seconds, 0).ok_or(DialogError::Corrupt {
        column: "dialogs.expires_at",
    })
}

#[cfg(test)]
mod tests {
    use crate::dialog::AddDraft;

    use super::*;

    /// `{}`: valid for kinds without a payload, missing fields for the others.
    const EMPTY_OBJECT: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/testdata/dialog/empty_object.json"
    ));
    /// Add-wizard draft with a field the draft does not have.
    const ADD_DRAFT_UNKNOWN_FIELD: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/testdata/dialog/add_draft_unknown_field.json"
    ));
    /// Payload with a field for a kind whose payload must be empty.
    const EMPTY_PAYLOAD_UNKNOWN_FIELD: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/testdata/dialog/empty_payload_unknown_field.json"
    ));
    /// Edit payload whose field code is not an editable field.
    const EDIT_UNKNOWN_FIELD_CODE: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/testdata/dialog/edit_unknown_field_code.json"
    ));

    fn draft() -> AddDraft {
        AddDraft {
            name: Some("Тестовый Персонаж".into()),
            day: Some(14),
            month: Some(3),
            year: None,
            username: None,
        }
    }

    fn every_dialog() -> Vec<Dialog> {
        let mut all: Vec<Dialog> = AddStep::ALL
            .into_iter()
            .map(|step| Dialog::Add(step, draft()))
            .collect();
        all.extend(EditField::ALL.into_iter().map(|field| Dialog::Edit {
            birthday_id: 9,
            field,
        }));
        all.extend([
            Dialog::DeleteConfirm { birthday_id: 9 },
            Dialog::ImportWait,
            Dialog::ImportConfirm {
                rows: vec![ImportRow {
                    name: "Тест".into(),
                    day: 29,
                    month: 2,
                    year: Some(2000),
                    username: Some("synthetic_user".into()),
                    note: None,
                }],
            },
            Dialog::SettingsTz,
            Dialog::SettingsTime,
            Dialog::SettingsTemplate,
            Dialog::ForgetConfirm,
        ]);
        all
    }

    #[test]
    fn every_dialog_encodes_and_decodes() {
        for dialog in every_dialog() {
            let encoded = dialog.encode().unwrap();
            let decoded =
                Dialog::decode(encoded.kind.as_str(), encoded.step, &encoded.payload).unwrap();
            assert_eq!(decoded, dialog);
        }
    }

    #[test]
    fn corrupt_rows_are_rejected_without_panic() {
        let cases = [
            ("nope", "wait", EMPTY_OBJECT, "dialogs.kind"),
            ("add", "nope", EMPTY_OBJECT, "dialogs.step"),
            ("add", "name", "not json", "dialogs.payload"),
            ("add", "name", ADD_DRAFT_UNKNOWN_FIELD, "dialogs.payload"),
            ("settings_tz", "confirm", EMPTY_OBJECT, "dialogs.step"),
            (
                "settings_tz",
                "wait",
                EMPTY_PAYLOAD_UNKNOWN_FIELD,
                "dialogs.payload",
            ),
            ("edit", "wait", EDIT_UNKNOWN_FIELD_CODE, "dialogs.payload"),
            ("delete_confirm", "confirm", EMPTY_OBJECT, "dialogs.payload"),
        ];
        for (kind, step, payload, column) in cases {
            match Dialog::decode(kind, step, payload) {
                Err(DialogError::Corrupt { column: got }) => assert_eq!(got, column, "{kind}"),
                other => panic!("{kind}/{step}: {other:?}"),
            }
        }
    }

    #[test]
    fn payload_size_is_checked_before_writing() {
        let rows = (0..4000)
            .map(|_| ImportRow {
                name: "x".repeat(100),
                day: 1,
                month: 1,
                year: None,
                username: None,
                note: Some("y".repeat(100)),
            })
            .collect();
        assert!(matches!(
            Dialog::ImportConfirm { rows }.encode(),
            Err(DialogError::PayloadTooLarge)
        ));
    }
}
