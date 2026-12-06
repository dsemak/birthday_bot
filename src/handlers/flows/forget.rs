//! `/forget` and the `v1:fgt` buttons: deleting all data of a chat after a
//! confirmation.
//!
//! The confirmation consumes its dialog and deletes every row of the chat,
//! `change_log` included, in one transaction: of two presses only one acts
//! and the deletion is all or nothing. A chat without a row gets no row and
//! no dialog. Logs carry only row counts.

use teloxide::types::{ChatId, Message};

use crate::auth::actor::chat_kind;
use crate::auth::{Actor, ChatKind};
use crate::dialog::{self, ActiveDialog, Dialog};
use crate::error::{AppError, InternalError, UserError};
use crate::handlers::callbacks::{show_screen, Checked, Press};
use crate::handlers::{dialog_key, Ctx};
use crate::i18n::{self, Key, Lang};
use crate::storage::{BirthdayRepository, ChatRepository, Storage, Transaction};
use crate::telegram::callback::ExportFormat;
use crate::telegram::{CallbackData, Html, InlineButton, InlineKeyboard, Nonce, SendOptions};

/// Outcome of [`start_confirmation`].
enum Started {
    /// The chat has no row: nothing to delete, nothing was written.
    NothingToForget,
    /// The `ForgetConfirm` dialog was started.
    Dialog {
        /// The started dialog; its nonce goes into the button.
        dialog: ActiveDialog,
        /// Number of records of the chat.
        records: u64,
    },
}

/// `/forget` after the rights check: starts the confirmation, in a group as
/// a reply to the command.
///
/// # Errors
///
/// Storage and Telegram failures; an actor without a dialog key is an
/// internal error.
pub async fn forget_command<S: Storage>(
    ctx: &Ctx<S>,
    message: &Message,
    actor: &Actor,
) -> Result<(), AppError> {
    let chat = message.chat.id;
    let lang = ctx.lang().await;
    let started = start_confirmation(ctx, chat, actor).await?;
    let (text, keyboard) = screen(lang, &started);
    let mut options = SendOptions::new();
    if let Some(keyboard) = keyboard {
        options = options.keyboard(keyboard);
    }
    match chat_kind(&message.chat) {
        ChatKind::Private => {}
        ChatKind::Group | ChatKind::Supergroup | ChatKind::Channel => {
            options = options.reply_to(message.id);
        }
    }
    ctx.deps
        .telegram
        .send_text(chat, &text, options)
        .await
        .map(|_| ())
        .map_err(|error| AppError::internal("forget.send_confirmation", error))
}

/// Buttons of this flow after the router's checks.
///
/// # Errors
///
/// Storage and Telegram failures; [`UserError::StaleButton`] for a foreign
/// button or an unmatched confirmation; [`UserError::DialogExpired`] if the
/// dialog was consumed or replaced before the deletion.
pub async fn handle_callback<S: Storage>(
    ctx: &Ctx<S>,
    press: &Press<'_>,
    data: CallbackData,
    checked: Checked,
) -> Result<(), AppError> {
    match data {
        CallbackData::Forget => ask_from_button(ctx, press).await,
        CallbackData::ForgetConfirm { .. } => match checked.dialog {
            Some(dialog) => confirm(ctx, press, &dialog).await,
            // The router always resolves the dialog of a confirmation.
            None => Err(AppError::User(UserError::StaleButton)),
        },
        _ => Err(AppError::User(UserError::StaleButton)),
    }
}

/// `v1:fgt`: the confirmation screen in place of the pressed message.
async fn ask_from_button<S: Storage>(ctx: &Ctx<S>, press: &Press<'_>) -> Result<(), AppError> {
    let lang = ctx.lang().await;
    let started = start_confirmation(ctx, press.chat, &press.actor).await?;
    let (text, keyboard) = screen(lang, &started);
    show_screen(ctx, press, &text, keyboard.unwrap_or_default()).await
}

/// `v1:fgt:y:<nonce>`: consumes the dialog and deletes every row of the
/// chat in one transaction, then replaces the screen.
async fn confirm<S: Storage>(
    ctx: &Ctx<S>,
    press: &Press<'_>,
    dialog: &ActiveDialog,
) -> Result<(), AppError> {
    // The chat row (and with it the chat language) is about to disappear.
    let lang = ctx.lang().await;
    let report = {
        let mut tx = ctx.deps.db.begin().await.map_err(AppError::from_storage)?;
        dialog::consume(&mut tx, dialog, ctx.deps.clock.now_utc())
            .await
            .map_err(AppError::from_dialog)?;
        let report = tx
            .forget_chat(press.chat.0)
            .await
            .map_err(AppError::from_storage)?;
        Transaction::commit(tx)
            .await
            .map_err(AppError::from_storage)?;
        report
    };
    // The WAL still holds the deleted rows until it is truncated.
    ctx.deps.db.scrub_deleted().await;
    tracing::info!(
        event = "chat_forgotten",
        chat_existed = report.chat_existed,
        birthdays = report.birthdays,
        deliveries = report.deliveries,
        delivery_items = report.delivery_items,
        change_log = report.change_log,
        dialogs = report.dialogs,
        tombstones = report.tombstones,
        "chat data deleted by /forget"
    );
    let text = Html::text(&i18n::t(lang, Key::ForgetDone, &[]));
    show_screen(ctx, press, &text, InlineKeyboard::new()).await
}

/// Starts the `ForgetConfirm` dialog if the chat has a row. One transaction,
/// so the dialog never refers to a chat deleted meanwhile.
async fn start_confirmation<S: Storage>(
    ctx: &Ctx<S>,
    chat: ChatId,
    actor: &Actor,
) -> Result<Started, AppError> {
    let key = dialog_key(chat, actor)
        .ok_or_else(|| AppError::Internal(InternalError::message("forget.dialog_without_key")))?;
    let deps = &ctx.deps;
    let now = deps.clock.now_utc();
    let mut tx = deps.db.begin().await.map_err(AppError::from_storage)?;
    if tx
        .get_chat(chat.0)
        .await
        .map_err(AppError::from_storage)?
        .is_none()
    {
        tracing::debug!(
            event = "forget_requested",
            outcome = "nothing",
            "forget requested for a chat without data"
        );
        return Ok(Started::NothingToForget);
    }
    let records = tx
        .count_birthdays(chat.0)
        .await
        .map_err(AppError::from_storage)?;
    let dialog = dialog::start(&mut tx, key, Dialog::ForgetConfirm, deps.dialog_ttl, now)
        .await
        .map_err(AppError::from_dialog)?;
    Transaction::commit(tx)
        .await
        .map_err(AppError::from_storage)?;
    tracing::debug!(
        event = "forget_requested",
        outcome = "confirm",
        "forget confirmation started"
    );
    Ok(Started::Dialog { dialog, records })
}

/// Text and keyboard of the request: "nothing to delete" or the
/// confirmation.
fn screen(lang: Lang, started: &Started) -> (Html, Option<InlineKeyboard>) {
    match started {
        Started::NothingToForget => (Html::text(&i18n::t(lang, Key::ForgetNothing, &[])), None),
        Started::Dialog { dialog, records } => (
            confirmation_text(lang, *records),
            Some(confirmation_keyboard(lang, &dialog.nonce, *records)),
        ),
    }
}

/// The confirmation text. The export hint is added only when the chat has
/// records, i.e. when the keyboard offers the export buttons.
fn confirmation_text(lang: Lang, records: u64) -> Html {
    let count = records.to_string();
    let mut text = i18n::t(lang, Key::ForgetPrompt, &[("count", &count)]);
    if records > 0 {
        text.push_str("\n\n");
        text.push_str(&i18n::t(lang, Key::ForgetPromptExportHint, &[]));
    }
    Html::text(&text)
}

/// The confirmation keyboard: export buttons when there is something to
/// export, "Yes, delete everything" with the nonce, and "Cancel".
fn confirmation_keyboard(lang: Lang, nonce: &Nonce, records: u64) -> InlineKeyboard {
    let button = |key: Key, data: CallbackData| InlineButton::new(i18n::t(lang, key, &[]), data);
    let keyboard = if records > 0 {
        InlineKeyboard::new().row([
            button(
                Key::ForgetButtonExportCsv,
                CallbackData::Export(ExportFormat::Csv),
            ),
            button(
                Key::ForgetButtonExportJson,
                CallbackData::Export(ExportFormat::Json),
            ),
        ])
    } else {
        InlineKeyboard::new()
    };
    keyboard
        .row([button(
            Key::ForgetButtonConfirm,
            CallbackData::ForgetConfirm { nonce: *nonce },
        )])
        .row([button(Key::ButtonCancel, CallbackData::Cancel)])
}

#[cfg(test)]
mod tests {
    use teloxide::types::{ChatId, UserId};

    use super::*;
    use crate::dialog::{DialogKey, DialogKind, GROUP_ANONYMOUS_BOT_ID};
    use crate::handlers::testkit::*;
    use crate::logging::LogFormat;
    use crate::storage::change_log::ChangeAction;
    use crate::storage::{ChangeLogRepository, ChatRepository, Storage, Transaction};
    use crate::telegram::api::Markup;
    use crate::telegram::fake::{EditedMessage, SentMessage};
    use crate::telegram::MemberStatus;

    const OWNER: u64 = 42;
    const GROUP: i64 = -100_900;
    const ADMIN: u64 = 1_001;
    const ADMIN2: u64 = 1_003;
    const MEMBER: u64 = 1_002;
    const OTHER_GROUP: i64 = -100_901;

    fn roles(h: &Harness) {
        h.fake
            .set_member_status(ChatId(GROUP), UserId(ADMIN), MemberStatus::Administrator);
        h.fake
            .set_member_status(ChatId(GROUP), UserId(ADMIN2), MemberStatus::Owner);
        h.fake
            .set_member_status(ChatId(GROUP), UserId(MEMBER), MemberStatus::Member);
    }

    /// Fills every table of `chat` except the v1 rows, which the storage test
    /// of `forget_chat` covers.
    async fn seed(h: &Harness, chat: i64) {
        h.ensure_chat(chat).await;
        let mut tx = h.deps.db.pool().begin().await.unwrap();
        let birthday: i64 = sqlx::query_scalar(
            "INSERT INTO birthdays (chat_id, name, name_key, day, month, source, date_set_at, \
             created_at, updated_at) VALUES (?, 'Qwzxv', 'qwzxv', 1, 2, 'input', 0, 0, 0) \
             RETURNING id",
        )
        .bind(chat)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        let delivery: i64 = sqlx::query_scalar(
            "INSERT INTO deliveries (chat_id, slot_date, due_at, status, created_at, updated_at) \
             VALUES (?, '2026-02-01', 0, 'sent', 0, 0) RETURNING id",
        )
        .bind(chat)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO delivery_items (delivery_id, chat_id, birthday_id, occurrence_date, \
             days_before) VALUES (?, ?, ?, '2026-02-01', 0)",
        )
        .bind(delivery)
        .bind(chat)
        .bind(birthday)
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        let mut tx = h.deps.db.begin().await.unwrap();
        tx.record_change(chat, Some(7), ChangeAction::Add, Some(birthday), h.now())
            .await
            .unwrap();
        tx.set_chat_notify_offset(chat, 3, true, h.now())
            .await
            .unwrap();
        tx.commit().await.unwrap();
        h.start_dialog(DialogKey::user(chat, 7), Dialog::SettingsTz)
            .await;
    }

    async fn rows_of(h: &Harness, chat: i64) -> i64 {
        let mut total = 0;
        for table in [
            "chats",
            "notify_offsets",
            "birthdays",
            "dialogs",
            "deliveries",
            "delivery_items",
            "change_log",
        ] {
            total += h.count(&format!("{table} WHERE chat_id = {chat}")).await;
        }
        total
    }

    /// The nonce of the confirmation button in `keyboard`.
    fn confirm_data(keyboard: &InlineKeyboard) -> String {
        keyboard
            .buttons()
            .find(|b| matches!(b.data(), CallbackData::ForgetConfirm { .. }))
            .map(|b| b.data().encode())
            .unwrap()
    }

    fn keyboard_of(sent: &SentMessage) -> Option<InlineKeyboard> {
        match &sent.options.markup {
            Markup::Inline(keyboard) => Some(keyboard.clone()),
            Markup::None | Markup::ForceReply => None,
        }
    }

    fn last_sent(h: &Harness, chat: i64) -> SentMessage {
        h.fake.sent_to(ChatId(chat)).last().cloned().unwrap()
    }

    fn last_edit(h: &Harness) -> EditedMessage {
        h.fake.edits().last().cloned().unwrap()
    }

    fn answers(h: &Harness, update_id: u32) -> Vec<crate::telegram::fake::CallbackAnswer> {
        h.fake
            .callback_answers_for(&teloxide::types::CallbackQueryId(format!("cbq{update_id}")))
    }

    #[test]
    fn confirmation_offers_export_then_delete_and_cancel() {
        let nonce = Nonce::random();
        let keyboard = confirmation_keyboard(Lang::Ru, &nonce, 3);
        let data: Vec<CallbackData> = keyboard.buttons().map(|b| b.data().clone()).collect();
        assert_eq!(
            data,
            vec![
                CallbackData::Export(ExportFormat::Csv),
                CallbackData::Export(ExportFormat::Json),
                CallbackData::ForgetConfirm { nonce },
                CallbackData::Cancel,
            ]
        );
        let empty = confirmation_keyboard(Lang::En, &nonce, 0);
        assert_eq!(empty.buttons().count(), 2);
        for lang in Lang::ALL {
            let text = confirmation_text(lang, 3).plain_text();
            assert!(text.contains('3'), "{lang}: count shown");
            assert!(text.contains("14"), "{lang}: backup retention shown");
            assert!(
                text.contains("30"),
                "{lang}: switch archive retention shown"
            );
        }
    }

    #[test]
    fn export_hint_only_when_export_buttons_are_offered() {
        let nonce = Nonce::from_bits(7);
        for lang in Lang::ALL {
            let hint = i18n::t(lang, Key::ForgetPromptExportHint, &[]);
            let with = confirmation_text(lang, 2).plain_text();
            assert!(with.contains(&hint), "{lang}: {with}");
            assert!(confirmation_keyboard(lang, &nonce, 2).buttons().count() > 2);
            let without = confirmation_text(lang, 0).plain_text();
            assert!(!without.contains(&hint), "{lang}: {without}");
            assert_eq!(confirmation_keyboard(lang, &nonce, 0).buttons().count(), 2);
        }
    }

    #[tokio::test]
    async fn private_forget_confirmed_deletes_every_row() {
        let h = Harness::new().await;
        let chat = OWNER as i64;
        seed(&h, chat).await;
        seed(&h, OTHER_GROUP).await;
        let other_before = rows_of(&h, OTHER_GROUP).await;

        h.run(message(1, private(OWNER), user(OWNER), "/forget"))
            .await;
        let prompt = last_sent(&h, chat);
        assert_eq!(prompt.text, confirmation_text(Lang::Ru, 1).plain_text());
        let keyboard = keyboard_of(&prompt).unwrap();
        // Nothing is deleted before the confirmation.
        assert!(h.chat_row(chat).await.is_some());

        let (logs, _guard) = capture_logs(LogFormat::Json);
        h.run(callback(2, private(OWNER), OWNER, &confirm_data(&keyboard)))
            .await;

        assert_eq!(rows_of(&h, chat).await, 0, "no rows of the chat");
        assert_eq!(rows_of(&h, OTHER_GROUP).await, other_before);
        let edit = last_edit(&h);
        assert_eq!(edit.text, h.text(Lang::Ru, Key::ForgetDone));
        assert!(edit.keyboard.is_none_or(|k| k.is_empty()));
        assert!(answers(&h, 2).iter().all(|a| !a.alert));
        let out = logs.contents();
        assert!(out.contains("chat_forgotten"));
        assert!(!out.contains("Qwzxv"), "no names in logs");
    }

    #[tokio::test]
    async fn without_chat_row_nothing_to_forget_and_nothing_written() {
        let h = Harness::new().await;
        h.run(message(1, private(OWNER), user(OWNER), "/forget"))
            .await;
        let sent = last_sent(&h, OWNER as i64);
        assert_eq!(sent.text, h.text(Lang::Ru, Key::ForgetNothing));
        assert!(keyboard_of(&sent).is_none());
        assert_eq!(h.count("chats").await, 0);
        assert_eq!(h.count("dialogs").await, 0);
    }

    #[tokio::test]
    async fn second_confirmation_press_does_nothing() {
        let h = Harness::new().await;
        let chat = OWNER as i64;
        seed(&h, chat).await;
        h.run(message(1, private(OWNER), user(OWNER), "/forget"))
            .await;
        let data = confirm_data(&keyboard_of(&last_sent(&h, chat)).unwrap());
        h.run(callback(2, private(OWNER), OWNER, &data)).await;
        assert_eq!(rows_of(&h, chat).await, 0);
        // The chat starts over (a new record), the old button stays dead.
        seed(&h, chat).await;
        h.run(callback(3, private(OWNER), OWNER, &data)).await;
        assert!(answers(&h, 3).iter().any(|a| a.alert));
        assert!(h.chat_row(chat).await.is_some());
        assert_eq!(
            h.count(&format!("birthdays WHERE chat_id = {chat}")).await,
            1
        );
    }

    #[tokio::test]
    async fn wrong_nonce_is_rejected() {
        let h = Harness::new().await;
        let chat = OWNER as i64;
        seed(&h, chat).await;
        h.run(message(1, private(OWNER), user(OWNER), "/forget"))
            .await;
        let forged = CallbackData::ForgetConfirm {
            nonce: Nonce::random(),
        }
        .encode();
        h.run(callback(2, private(OWNER), OWNER, &forged)).await;
        assert_eq!(
            answers(&h, 2),
            vec![crate::telegram::fake::CallbackAnswer {
                query: teloxide::types::CallbackQueryId("cbq2".into()),
                text: Some(h.text(Lang::Ru, Key::ButtonExpired)),
                alert: true,
            }]
        );
        assert!(h.chat_row(chat).await.is_some());
    }

    #[tokio::test]
    async fn group_admin_forgets_group_member_cannot() {
        let h = Harness::new().await;
        roles(&h);
        seed(&h, GROUP).await;

        h.run(message(1, group(GROUP), user(MEMBER), "/forget"))
            .await;
        assert_eq!(
            last_sent(&h, GROUP).text,
            h.text(Lang::Ru, Key::AccessDenied)
        );
        assert!(h
            .dialog(DialogKey::user(GROUP, MEMBER as i64))
            .await
            .into_active()
            .is_none());

        h.run(message(2, group(GROUP), user(ADMIN), "/forget"))
            .await;
        let prompt = last_sent(&h, GROUP);
        assert_eq!(
            prompt.options.reply_to,
            Some(teloxide::types::MessageId(102))
        );
        let data = confirm_data(&keyboard_of(&prompt).unwrap());

        h.run(callback(3, group(GROUP), MEMBER, &data)).await;
        assert!(answers(&h, 3).iter().any(|a| a.alert));
        assert!(h.chat_row(GROUP).await.is_some());

        // Another admin is not the initiator: the button is not theirs.
        h.run(callback(4, group(GROUP), ADMIN2, &data)).await;
        assert!(answers(&h, 4).iter().any(|a| a.alert));
        assert!(h.chat_row(GROUP).await.is_some());

        h.run(callback(5, group(GROUP), ADMIN, &data)).await;
        assert_eq!(rows_of(&h, GROUP).await, 0);
    }

    #[tokio::test]
    async fn anonymous_admin_forget_confirmed_by_real_admin() {
        let h = Harness::new().await;
        roles(&h);
        seed(&h, GROUP).await;
        h.run(anonymous_admin_message(1, GROUP, "/forget")).await;
        let anon = DialogKey::user(GROUP, GROUP_ANONYMOUS_BOT_ID);
        let active = h.dialog(anon).await.into_active().unwrap();
        assert_eq!(active.dialog.kind(), DialogKind::ForgetConfirm);
        let data = confirm_data(&keyboard_of(&last_sent(&h, GROUP)).unwrap());

        h.run(callback(2, group(GROUP), MEMBER, &data)).await;
        assert!(answers(&h, 2).iter().any(|a| a.alert));
        assert!(h.chat_row(GROUP).await.is_some());

        h.run(callback(3, group(GROUP), ADMIN2, &data)).await;
        assert_eq!(rows_of(&h, GROUP).await, 0);
    }

    #[tokio::test]
    async fn button_shows_confirmation_and_cancel_keeps_data() {
        let h = Harness::new().await;
        let chat = OWNER as i64;
        seed(&h, chat).await;
        h.run(callback(1, private(OWNER), OWNER, "v1:fgt")).await;
        let edit = last_edit(&h);
        assert_eq!(edit.text, confirmation_text(Lang::Ru, 1).plain_text());
        let keyboard = edit.keyboard.unwrap();
        assert!(keyboard
            .buttons()
            .any(|b| matches!(b.data(), CallbackData::Export(ExportFormat::Csv))));
        let key = DialogKey::user(chat, OWNER as i64);
        assert!(h.dialog(key).await.into_active().is_some());

        h.run(callback(2, private(OWNER), OWNER, "v1:cancel")).await;
        assert!(h.dialog(key).await.into_active().is_none());
        assert!(h.chat_row(chat).await.is_some());
        assert_eq!(
            h.count(&format!("birthdays WHERE chat_id = {chat}")).await,
            1
        );
        h.run(callback(3, private(OWNER), OWNER, &confirm_data(&keyboard)))
            .await;
        assert!(answers(&h, 3).iter().any(|a| a.alert));
        assert!(h.chat_row(chat).await.is_some());
    }

    #[tokio::test]
    async fn expired_confirmation_deletes_nothing() {
        let h = Harness::new().await;
        let chat = OWNER as i64;
        seed(&h, chat).await;
        h.run(message(1, private(OWNER), user(OWNER), "/forget"))
            .await;
        let data = confirm_data(&keyboard_of(&last_sent(&h, chat)).unwrap());
        h.clock.advance(std::time::Duration::from_secs(2 * 3600));
        h.run(callback(2, private(OWNER), OWNER, &data)).await;
        assert!(answers(&h, 2).iter().any(|a| a.alert));
        assert!(h.chat_row(chat).await.is_some());
    }

    #[tokio::test]
    async fn done_text_uses_language_of_deleted_chat() {
        let h = Harness::new().await;
        let chat = OWNER as i64;
        seed(&h, chat).await;
        {
            let mut tx = h.deps.db.begin().await.unwrap();
            tx.set_chat_language(chat, Lang::En, h.now()).await.unwrap();
            tx.commit().await.unwrap();
        }
        h.run(message(1, private(OWNER), user(OWNER), "/forget"))
            .await;
        let prompt = last_sent(&h, chat);
        assert_eq!(prompt.text, confirmation_text(Lang::En, 1).plain_text());
        let data = confirm_data(&keyboard_of(&prompt).unwrap());
        h.run(callback(2, private(OWNER), OWNER, &data)).await;
        assert_eq!(last_edit(&h).text, h.text(Lang::En, Key::ForgetDone));
    }
}
