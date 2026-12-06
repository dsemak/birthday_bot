//! Raw stored state of an input dialog per `(chat_id, user_id)`; typed
//! dialogs and the TTL policy live in `crate::dialog`.

use std::fmt;

use chrono::{DateTime, Utc};

/// Maximum payload size in bytes; stricter than the schema's character
/// limit, so a payload within it always passes the `CHECK`.
pub const MAX_PAYLOAD_BYTES: usize = 400_000;

/// A row of `dialogs`. `Debug` hides the payload (personal data) and the
/// nonce (it authorizes a confirmation).
#[derive(Clone, PartialEq, Eq)]
pub struct DialogRow {
    /// Chat of the dialog.
    pub chat_id: i64,
    /// Initiator; `GroupAnonymousBot` for an anonymous admin.
    pub user_id: i64,
    /// Dialog kind, e.g. `add` or `delete_confirm`.
    pub kind: String,
    /// Step inside the kind, e.g. `name`.
    pub step: String,
    /// JSON payload of the dialog.
    pub payload: String,
    /// 8 characters of RFC 4648 base32.
    pub nonce: String,
    /// Message id of the current prompt, if one was sent.
    pub prompt_message_id: Option<i64>,
    /// Unix seconds; the dialog is live while `expires_at > now`.
    pub expires_at: i64,
}

impl fmt::Debug for DialogRow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DialogRow")
            .field("chat_id", &self.chat_id)
            .field("user_id", &self.user_id)
            .field("kind", &self.kind)
            .field("step", &self.step)
            .field("payload", &format_args!("<{} bytes>", self.payload.len()))
            .field("nonce", &"<redacted>")
            .field("prompt_message_id", &self.prompt_message_id)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// New state written by [`super::DialogRepository::update_dialog_step`].
#[derive(Clone, PartialEq, Eq)]
pub struct StepUpdate<'a> {
    /// New kind.
    pub kind: &'a str,
    /// New step.
    pub step: &'a str,
    /// New payload.
    pub payload: &'a str,
    /// `None` until the next prompt is sent.
    pub prompt_message_id: Option<i64>,
    /// The TTL is extended on every step.
    pub expires_at: DateTime<Utc>,
}

impl fmt::Debug for StepUpdate<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StepUpdate")
            .field("kind", &self.kind)
            .field("step", &self.step)
            .field("payload", &format_args!("<{} bytes>", self.payload.len()))
            .field("prompt_message_id", &self.prompt_message_id)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::test_util::now;
    use crate::storage::unix_ts;

    #[test]
    fn debug_hides_payload_and_nonce() {
        let r = DialogRow {
            chat_id: -100_200,
            user_id: 42,
            kind: "add".into(),
            step: "name".into(),
            payload: testdata!("storage_dialogs/add_payload_secret_name.json")
                .trim_end()
                .into(),
            nonce: "SECRETNC".into(),
            prompt_message_id: None,
            expires_at: unix_ts(now()),
        };
        let debug = format!("{r:?}");
        assert!(!debug.contains("Синтетический"));
        assert!(!debug.contains("SECRETNC"));
        let update = StepUpdate {
            kind: "add",
            step: "date",
            payload: &r.payload,
            prompt_message_id: None,
            expires_at: now(),
        };
        assert!(!format!("{update:?}").contains("Синтетический"));
    }
}
