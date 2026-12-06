//! Persistence of dialogs in the `dialogs` table.
//!
//! Every write after [`start`] is conditional on the nonce read earlier, so a replaced,
//! cancelled or expired dialog yields [`DialogError::Gone`] instead of being overwritten.

use chrono::{DateTime, Utc};
use teloxide::types::MessageId;

use crate::storage::dialogs::{DialogRow, StepUpdate};
use crate::storage::{unix_ts, DialogRepository};
use crate::telegram::Nonce;

use super::codec::{decode_prompt, decode_time};
use super::error::DialogError;
use super::key::{DialogKey, DialogTtl};
use super::state::{Dialog, DialogKind};

/// A live dialog read from storage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveDialog {
    /// Key of the dialog.
    pub key: DialogKey,
    /// State of the dialog.
    pub dialog: Dialog,
    /// Nonce of the dialog (for confirmation buttons).
    pub nonce: Nonce,
    /// Current prompt message, if one was sent.
    pub prompt_message_id: Option<MessageId>,
    /// When the dialog expires.
    pub expires_at: DateTime<Utc>,
}

impl ActiveDialog {
    fn from_row(row: DialogRow) -> Result<Self, DialogError> {
        let dialog = Dialog::decode(&row.kind, &row.step, &row.payload)?;
        let nonce = Nonce::parse(&row.nonce).ok_or(DialogError::Corrupt {
            column: "dialogs.nonce",
        })?;
        Ok(Self {
            key: DialogKey::user(row.chat_id, row.user_id),
            dialog,
            nonce,
            prompt_message_id: decode_prompt(row.prompt_message_id)?,
            expires_at: decode_time(row.expires_at)?,
        })
    }
}

/// An expired dialog that has not been purged yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExpiredDialog {
    /// Kind of the expired dialog.
    pub kind: DialogKind,
    /// Its last prompt message, if any.
    pub prompt_message_id: Option<MessageId>,
}

/// Result of [`load`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lookup {
    /// The key has no dialog.
    None,
    /// The key has a dialog whose TTL ran out.
    Expired(ExpiredDialog),
    /// The key has a live dialog.
    Active(ActiveDialog),
}

impl Lookup {
    /// Consumes the lookup and returns the live dialog, if any.
    pub fn into_active(self) -> Option<ActiveDialog> {
        match self {
            Self::Active(dialog) => Some(dialog),
            Self::None | Self::Expired(_) => None,
        }
    }
}

fn is_live(expires_at: i64, now: DateTime<Utc>) -> bool {
    expires_at > unix_ts(now)
}

/// Starts a dialog with a fresh random nonce; see [`start_with_nonce`].
pub async fn start(
    conn: &mut impl DialogRepository,
    key: DialogKey,
    dialog: Dialog,
    ttl: DialogTtl,
    now: DateTime<Utc>,
) -> Result<ActiveDialog, DialogError> {
    start_with_nonce(conn, key, dialog, Nonce::random(), ttl, now).await
}

/// Starts a dialog with the given nonce, replacing any dialog of the key.
///
/// The chat row must already exist (`ensure_chat` in the same transaction),
/// otherwise a foreign-key error is returned.
pub async fn start_with_nonce(
    conn: &mut impl DialogRepository,
    key: DialogKey,
    dialog: Dialog,
    nonce: Nonce,
    ttl: DialogTtl,
    now: DateTime<Utc>,
) -> Result<ActiveDialog, DialogError> {
    let encoded = dialog.encode()?;
    let expires_at = ttl.expires_at(now);
    let row = DialogRow {
        chat_id: key.chat_id,
        user_id: key.user_id,
        kind: encoded.kind.as_str().to_owned(),
        step: encoded.step.to_owned(),
        payload: encoded.payload,
        nonce: nonce.as_str().to_owned(),
        prompt_message_id: None,
        expires_at: unix_ts(expires_at),
    };
    conn.upsert_dialog(&row)
        .await
        .map_err(DialogError::Storage)?;
    Ok(ActiveDialog {
        key,
        dialog,
        nonce,
        prompt_message_id: None,
        expires_at: decode_time(row.expires_at)?,
    })
}

/// Reads the dialog of `key` and classifies it at `now`; expired rows are left in place.
pub async fn load(
    conn: &mut impl DialogRepository,
    key: DialogKey,
    now: DateTime<Utc>,
) -> Result<Lookup, DialogError> {
    let Some(row) = conn
        .get_dialog(key.chat_id, key.user_id)
        .await
        .map_err(DialogError::Storage)?
    else {
        return Ok(Lookup::None);
    };
    if !is_live(row.expires_at, now) {
        let kind = DialogKind::parse(&row.kind).ok_or(DialogError::Corrupt {
            column: "dialogs.kind",
        })?;
        return Ok(Lookup::Expired(ExpiredDialog {
            kind,
            prompt_message_id: decode_prompt(row.prompt_message_id)?,
        }));
    }
    ActiveDialog::from_row(row).map(Lookup::Active)
}

/// Moves a live dialog to its next state and extends the TTL from `now`; the nonce stays.
///
/// Returns [`DialogError::Gone`] if the dialog changed or expired since it was loaded.
pub async fn advance(
    conn: &mut impl DialogRepository,
    current: &ActiveDialog,
    next: Dialog,
    prompt_message_id: Option<MessageId>,
    ttl: DialogTtl,
    now: DateTime<Utc>,
) -> Result<ActiveDialog, DialogError> {
    let encoded = next.encode()?;
    let expires_at = ttl.expires_at(now);
    let update = StepUpdate {
        kind: encoded.kind.as_str(),
        step: encoded.step,
        payload: &encoded.payload,
        prompt_message_id: prompt_message_id.map(|id| i64::from(id.0)),
        expires_at,
    };
    let updated = conn
        .update_dialog_step(
            current.key.chat_id,
            current.key.user_id,
            current.nonce.as_str(),
            &update,
            now,
        )
        .await
        .map_err(DialogError::Storage)?;
    if !updated {
        return Err(DialogError::Gone);
    }
    Ok(ActiveDialog {
        key: current.key,
        dialog: next,
        nonce: current.nonce,
        prompt_message_id,
        expires_at: decode_time(unix_ts(expires_at))?,
    })
}

/// Stores the prompt of the current step; [`DialogError::Gone`] if the dialog changed.
pub async fn set_prompt(
    conn: &mut impl DialogRepository,
    dialog: &mut ActiveDialog,
    prompt_message_id: MessageId,
    now: DateTime<Utc>,
) -> Result<(), DialogError> {
    let updated = conn
        .set_dialog_prompt(
            dialog.key.chat_id,
            dialog.key.user_id,
            dialog.nonce.as_str(),
            i64::from(prompt_message_id.0),
            now,
        )
        .await
        .map_err(DialogError::Storage)?;
    if !updated {
        return Err(DialogError::Gone);
    }
    dialog.prompt_message_id = Some(prompt_message_id);
    Ok(())
}

/// Deletes the dialog of `key`, live or expired. Returns `true` if a row was removed.
pub async fn finish(conn: &mut impl DialogRepository, key: DialogKey) -> Result<bool, DialogError> {
    Ok(conn
        .delete_dialog(key.chat_id, key.user_id)
        .await
        .map_err(DialogError::Storage)?
        .is_some())
}

/// Deletes a live dialog only if its nonce still matches, so a confirmation works once.
///
/// Call it in the mutation's transaction and roll back on [`DialogError::Gone`].
pub async fn consume(
    conn: &mut impl DialogRepository,
    dialog: &ActiveDialog,
    now: DateTime<Utc>,
) -> Result<(), DialogError> {
    conn.take_dialog(
        dialog.key.chat_id,
        dialog.key.user_id,
        dialog.nonce.as_str(),
        now,
    )
    .await
    .map_err(DialogError::Storage)?
    .map(|_| ())
    .ok_or(DialogError::Gone)
}

/// Result of [`cancel`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelOutcome {
    /// A live dialog was removed: answer "Cancelled".
    Cancelled,
    /// No live dialog: answer "Nothing to cancel" (an expired row is removed too).
    NothingToCancel,
}

/// `/cancel`: removes the initiator's dialog in this chat and nothing else.
pub async fn cancel(
    conn: &mut impl DialogRepository,
    key: DialogKey,
    now: DateTime<Utc>,
) -> Result<CancelOutcome, DialogError> {
    let removed = conn
        .delete_dialog(key.chat_id, key.user_id)
        .await
        .map_err(DialogError::Storage)?;
    Ok(match removed {
        Some(row) if is_live(row.expires_at, now) => CancelOutcome::Cancelled,
        _ => CancelOutcome::NothingToCancel,
    })
}

#[cfg(test)]
mod tests {
    use chrono::TimeDelta;

    use crate::dialog::tests::group_db;
    use crate::dialog::{AddDraft, AddStep};
    use crate::storage::chats::ChatKind;
    use crate::storage::test_util::{db, now};
    use crate::storage::{ChatRepository, Storage, StorageError};

    use super::*;

    /// `{}`: valid for kinds without a payload, missing fields for the others.
    const EMPTY_OBJECT: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/testdata/dialog/empty_object.json"
    ));

    const GROUP: i64 = -100_777;
    const ADMIN_A: i64 = 101;
    const ADMIN_B: i64 = 102;

    fn ttl() -> DialogTtl {
        DialogTtl::default()
    }

    fn secs(n: i64) -> TimeDelta {
        TimeDelta::seconds(n)
    }

    fn draft() -> AddDraft {
        AddDraft {
            name: Some("Тестовый Персонаж".into()),
            day: Some(14),
            month: Some(3),
            year: None,
            username: None,
        }
    }

    #[tokio::test]
    async fn start_replaces_previous_dialog_with_new_nonce() {
        let db = group_db(ChatKind::Supergroup, GROUP).await;
        let mut conn = db.session().await.unwrap();
        let key = DialogKey::user(GROUP, ADMIN_A);
        let first = start(
            &mut conn,
            key,
            Dialog::Add(AddStep::Name, AddDraft::default()),
            ttl(),
            now(),
        )
        .await
        .unwrap();
        let second = start_with_nonce(
            &mut conn,
            key,
            Dialog::DeleteConfirm { birthday_id: 5 },
            Nonce::from_bits(77),
            ttl(),
            now(),
        )
        .await
        .unwrap();
        assert_ne!(first.nonce, second.nonce);
        assert_eq!(
            load(&mut conn, key, now()).await.unwrap(),
            Lookup::Active(second)
        );
        // The replaced dialog can no longer be advanced (one step per operation).
        assert!(matches!(
            advance(
                &mut conn,
                &first,
                Dialog::Add(AddStep::Date, draft()),
                None,
                ttl(),
                now()
            )
            .await,
            Err(DialogError::Gone)
        ));
    }

    #[tokio::test]
    async fn ttl_boundary_and_extension_on_each_step() {
        let db = group_db(ChatKind::Supergroup, GROUP).await;
        let mut conn = db.session().await.unwrap();
        let key = DialogKey::user(GROUP, ADMIN_A);
        let dialog = start(
            &mut conn,
            key,
            Dialog::Add(AddStep::Name, AddDraft::default()),
            ttl(),
            now(),
        )
        .await
        .unwrap();
        let almost = now() + TimeDelta::minutes(10) - secs(1);
        assert!(load(&mut conn, key, almost)
            .await
            .unwrap()
            .into_active()
            .is_some());
        let exact = now() + TimeDelta::minutes(10);
        assert!(matches!(
            load(&mut conn, key, exact).await.unwrap(),
            Lookup::Expired(_)
        ));
        // A step at 9:59 extends the TTL by another 10 minutes.
        let next = advance(
            &mut conn,
            &dialog,
            Dialog::Add(AddStep::Date, draft()),
            None,
            ttl(),
            almost,
        )
        .await
        .unwrap();
        assert_eq!(next.expires_at, almost + TimeDelta::minutes(10));
        assert!(load(&mut conn, key, now() + TimeDelta::minutes(19))
            .await
            .unwrap()
            .into_active()
            .is_some());
    }

    async fn notifications(conn: &mut impl ChatRepository, chat: i64) -> Option<bool> {
        conn.get_chat(chat)
            .await
            .unwrap()
            .unwrap()
            .notifications_enabled
    }

    #[tokio::test]
    async fn cancel_removes_dialog_and_keeps_notifications_and_records() {
        for state in [None, Some(false), Some(true)] {
            let db = group_db(ChatKind::Supergroup, GROUP).await;
            let mut conn = db.session().await.unwrap();
            if let Some(enabled) = state {
                conn.set_chat_notifications_enabled(GROUP, enabled, now())
                    .await
                    .unwrap();
            }
            let key = DialogKey::user(GROUP, ADMIN_A);
            start(
                &mut conn,
                key,
                Dialog::Add(AddStep::Date, draft()),
                ttl(),
                now(),
            )
            .await
            .unwrap();
            // Another user's /cancel does not touch A's dialog.
            assert_eq!(
                cancel(&mut conn, DialogKey::user(GROUP, ADMIN_B), now())
                    .await
                    .unwrap(),
                CancelOutcome::NothingToCancel
            );
            assert!(load(&mut conn, key, now())
                .await
                .unwrap()
                .into_active()
                .is_some());
            assert_eq!(
                cancel(&mut conn, key, now()).await.unwrap(),
                CancelOutcome::Cancelled
            );
            assert_eq!(load(&mut conn, key, now()).await.unwrap(), Lookup::None);
            assert_eq!(
                cancel(&mut conn, key, now()).await.unwrap(),
                CancelOutcome::NothingToCancel
            );
            assert_eq!(notifications(&mut conn, GROUP).await, state, "{state:?}");
            // The in-memory pool has one connection: return it first.
            drop(conn);
            let birthdays: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM birthdays")
                .fetch_one(db.pool())
                .await
                .unwrap();
            assert_eq!(birthdays, 0);
        }
    }

    #[tokio::test]
    async fn cancel_of_expired_dialog_is_nothing_to_cancel() {
        let db = group_db(ChatKind::Supergroup, GROUP).await;
        let mut conn = db.session().await.unwrap();
        let key = DialogKey::user(GROUP, ADMIN_A);
        start(&mut conn, key, Dialog::SettingsTz, ttl(), now())
            .await
            .unwrap();
        let late = now() + TimeDelta::minutes(10);
        assert_eq!(
            cancel(&mut conn, key, late).await.unwrap(),
            CancelOutcome::NothingToCancel
        );
        assert_eq!(load(&mut conn, key, late).await.unwrap(), Lookup::None);
    }

    #[tokio::test]
    async fn dialog_expiry_does_not_change_notifications() {
        for state in [None, Some(false), Some(true)] {
            let db = group_db(ChatKind::Supergroup, GROUP).await;
            let mut conn = db.session().await.unwrap();
            if let Some(enabled) = state {
                conn.set_chat_notifications_enabled(GROUP, enabled, now())
                    .await
                    .unwrap();
            }
            let key = DialogKey::user(GROUP, ADMIN_A);
            start(&mut conn, key, Dialog::ImportWait, ttl(), now())
                .await
                .unwrap();
            let late = now() + TimeDelta::hours(1);
            assert!(matches!(
                load(&mut conn, key, late).await.unwrap(),
                Lookup::Expired(_)
            ));
            conn.delete_expired_dialogs(late).await.unwrap();
            assert_eq!(notifications(&mut conn, GROUP).await, state);
        }
    }

    #[tokio::test]
    async fn starting_dialog_without_chat_row_fails() {
        let db = db().await;
        let mut conn = db.session().await.unwrap();
        let err = start(
            &mut conn,
            DialogKey::user(GROUP, ADMIN_A),
            Dialog::SettingsTz,
            ttl(),
            now(),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            DialogError::Storage(StorageError::Constraint { .. })
        ));
    }

    #[tokio::test]
    async fn corrupt_stored_dialog_is_an_error_not_a_panic() {
        let db = group_db(ChatKind::Supergroup, GROUP).await;
        let mut conn = db.session().await.unwrap();
        let key = DialogKey::user(GROUP, ADMIN_A);
        let mut row = DialogRow {
            chat_id: GROUP,
            user_id: ADMIN_A,
            kind: "add".into(),
            step: "name".into(),
            payload: EMPTY_OBJECT.into(),
            nonce: "lowercase".into(),
            prompt_message_id: None,
            expires_at: unix_ts(now() + TimeDelta::minutes(1)),
        };
        conn.upsert_dialog(&row).await.unwrap();
        assert!(matches!(
            load(&mut conn, key, now()).await,
            Err(DialogError::Corrupt {
                column: "dialogs.nonce"
            })
        ));
        row.nonce = "AAAAAAAA".into();
        row.prompt_message_id = Some(i64::MAX);
        conn.upsert_dialog(&row).await.unwrap();
        assert!(matches!(
            load(&mut conn, key, now()).await,
            Err(DialogError::Corrupt {
                column: "dialogs.prompt_message_id"
            })
        ));
    }
}
