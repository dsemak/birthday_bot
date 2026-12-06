//! The card of a record: view, field edits and deletion.
//!
//! Buttons address records by stable id, never by list position, so two
//! admins on one page change exactly the records they chose. Deletion
//! consumes the confirmation dialog and deletes the record in one
//! transaction, so of two presses only one deletes. Nothing here logs
//! names, dates, usernames, nonces or record ids.

use unicode_segmentation::UnicodeSegmentation;

use super::list;
use crate::auth::actor::chat_kind;
use crate::auth::{Actor, ChatKind};
use crate::dialog::{self, ActiveDialog, Dialog, DialogError};
use crate::domain::PersonName;
use crate::error::{AppError, InternalError, UserError};
use crate::handlers::callbacks::{self, show_screen, Checked, Press};
use crate::handlers::messages::{Content, DialogInput};
use crate::handlers::{user_error_text, Ctx};
use crate::i18n::{self, Key, Lang};
use crate::services::birthdays::EditInput;
use crate::storage::birthdays::{Birthday, BirthdayStatus};
use crate::storage::{BirthdayRepository, Storage, Transaction};
use crate::telegram::callback::{ClearField, EditField};
use crate::telegram::{CallbackData, Html, InlineButton, InlineKeyboard, SendOptions};

/// Longest name on the card and in the delete question, in graphemes.
const CARD_NAME_GRAPHEMES: usize = 256;

/// Longest name on the card, in UTF-16 units; keeps the card far below the
/// message limit even for legacy names.
const CARD_NAME_MAX_UTF16: usize = 1024;

/// Longest name in a prompt or in the delete question, in graphemes.
const PROMPT_NAME_GRAPHEMES: usize = 64;

/// Longest name in a prompt or in the delete question, in UTF-16 units.
const PROMPT_NAME_MAX_UTF16: usize = 256;

/// Shown instead of a missing day and month.
const NO_DATE: &str = "—";

/// Handles a card button after the router's checks.
///
/// # Errors
///
/// Storage and Telegram failures; [`UserError::NotFound`] if the record
/// disappeared; [`UserError::StaleButton`] for a consumed or replaced
/// confirmation and for a button of another flow.
pub async fn on_callback<S: Storage>(
    ctx: &Ctx<S>,
    press: &Press<'_>,
    data: CallbackData,
    checked: Checked,
) -> Result<(), AppError> {
    tracing::debug!(
        event = "card_button",
        op = callbacks::op_code(&data),
        "card button pressed"
    );
    let Checked { record, dialog } = checked;
    let record = record.ok_or(AppError::User(UserError::NotFound))?;
    match data {
        CallbackData::Card { page, .. } => show_card(ctx, press, &record, page).await,
        CallbackData::Edit { field, .. } => start_edit(ctx, press, &record, field).await,
        CallbackData::Clear { field, .. } => clear_field(ctx, press, &record, field).await,
        CallbackData::Delete { .. } => ask_delete(ctx, press, &record).await,
        CallbackData::DeleteConfirm { .. } => {
            let dialog = dialog.ok_or_else(|| {
                AppError::Internal(InternalError::message("flows.card.confirm_without_dialog"))
            })?;
            confirm_delete(ctx, press, &record, &dialog).await
        }
        _ => Err(AppError::User(UserError::StaleButton)),
    }
}

/// `v1:card:<id>:<page>`: the card in place of the message.
async fn show_card<S: Storage>(
    ctx: &Ctx<S>,
    press: &Press<'_>,
    record: &Birthday,
    page: u16,
) -> Result<(), AppError> {
    let lang = ctx.lang().await;
    show_screen(
        ctx,
        press,
        &card_text(lang, record),
        card_keyboard(lang, record, page),
    )
    .await
}

/// `v1:edit:<id>:<field>`: starts the `Edit` dialog and sends the prompt.
async fn start_edit<S: Storage>(
    ctx: &Ctx<S>,
    press: &Press<'_>,
    record: &Birthday,
    field: EditField,
) -> Result<(), AppError> {
    let lang = ctx.lang().await;
    let name = short_name(&record.name, PROMPT_NAME_GRAPHEMES, PROMPT_NAME_MAX_UTF16);
    let prompt = Html::text(&i18n::t(lang, prompt_key(field), &[("name", &name)]));
    callbacks::start_button_dialog(
        ctx,
        press,
        Dialog::Edit {
            birthday_id: record.id,
            field,
        },
        &prompt,
    )
    .await?;
    Ok(())
}

/// `v1:clr:<id>:<field>`: removes the year or the username and shows the
/// card again.
async fn clear_field<S: Storage>(
    ctx: &Ctx<S>,
    press: &Press<'_>,
    record: &Birthday,
    field: ClearField,
) -> Result<(), AppError> {
    let input = match field {
        ClearField::Year => EditInput::Year(None),
        ClearField::Username => EditInput::Username(None),
    };
    let edited = ctx
        .deps
        .birthdays
        .edit(
            press.chat.0,
            record.id,
            &input,
            press.presser_id(),
            ctx.deps.clock.now_utc(),
        )
        .await?;
    let page = list::find_record_page(&ctx.deps, press.chat, &edited.record).await?;
    let lang = ctx.lang().await;
    show_screen(
        ctx,
        press,
        &card_text(lang, &edited.record),
        card_keyboard(lang, &edited.record, page),
    )
    .await?;
    set_notice(ctx, lang, Key::EditSaved);
    Ok(())
}

/// `v1:del:<id>`: starts the `DeleteConfirm` dialog and asks for
/// confirmation in place of the card.
async fn ask_delete<S: Storage>(
    ctx: &Ctx<S>,
    press: &Press<'_>,
    record: &Birthday,
) -> Result<(), AppError> {
    let key = crate::handlers::dialog_key(press.chat, &press.actor).ok_or_else(|| {
        AppError::Internal(InternalError::message("flows.card.dialog_without_key"))
    })?;
    let active = {
        let mut tx = ctx.deps.db.begin().await.map_err(AppError::from_storage)?;
        // The record exists, so does its chat row (the dialog's foreign key).
        let active = dialog::start(
            &mut tx,
            key,
            Dialog::DeleteConfirm {
                birthday_id: record.id,
            },
            ctx.deps.dialog_ttl,
            ctx.deps.clock.now_utc(),
        )
        .await
        .map_err(AppError::from_dialog)?;
        Transaction::commit(tx)
            .await
            .map_err(AppError::from_storage)?;
        active
    };
    let page = list::find_record_page(&ctx.deps, press.chat, record).await?;
    let lang = ctx.lang().await;
    let (text, keyboard) = delete_screen(lang, record, &active, page);
    tracing::debug!(event = "delete_asked", "delete confirmation asked");
    show_screen(ctx, press, &text, keyboard).await
}

/// `v1:dely:<id>:<nonce>`: consumes the dialog and deletes the record in one
/// transaction, truncates the WAL so the deleted data does not linger on
/// disk, then shows the list page the record was on.
async fn confirm_delete<S: Storage>(
    ctx: &Ctx<S>,
    press: &Press<'_>,
    record: &Birthday,
    dialog: &ActiveDialog,
) -> Result<(), AppError> {
    let page = list::find_record_page(&ctx.deps, press.chat, record).await?;
    let now = ctx.deps.clock.now_utc();
    {
        let mut tx = ctx.deps.db.begin().await.map_err(AppError::from_storage)?;
        match dialog::consume(&mut tx, dialog, now).await {
            Ok(()) => {}
            Err(DialogError::Gone) => {
                // Consumed by a parallel press, replaced or expired: nothing
                // is deleted, so a double press cannot delete twice.
                tracing::debug!(
                    event = "callback_rejected",
                    reason = "dialog_gone",
                    "delete confirmation rejected: dialog is gone"
                );
                return Err(AppError::User(UserError::StaleButton));
            }
            Err(error) => return Err(AppError::from_dialog(error)),
        }
        tx.delete_birthday(press.chat.0, record.id, press.presser_id(), now)
            .await
            .map_err(AppError::from_storage)?;
        Transaction::commit(tx)
            .await
            .map_err(AppError::from_storage)?;
    }
    // The WAL still holds the deleted record; truncate it.
    ctx.deps.db.scrub_deleted().await;
    tracing::info!(
        event = "birthday_deleted",
        "birthday deleted by confirmation"
    );
    list::show_list(ctx, press, page).await?;
    let lang = ctx.lang().await;
    set_notice(ctx, lang, Key::RecordDeleted);
    Ok(())
}

/// Text input for an `Edit` dialog. An invalid value keeps the dialog open
/// for another try.
///
/// # Errors
///
/// Storage and Telegram failures; [`UserError::NotFound`] if the record was
/// deleted meanwhile (the dialog is ended).
pub async fn edit_input<S: Storage>(ctx: &Ctx<S>, input: DialogInput<'_>) -> Result<(), AppError> {
    let Dialog::Edit { birthday_id, field } = input.dialog.dialog else {
        return Err(AppError::Internal(InternalError::message(
            "flows.card.not_an_edit_dialog",
        )));
    };
    let Content::Text(value) = input.content else {
        tracing::debug!(
            event = "dialog_input_ignored",
            kind = "edit",
            "non-text edit input ignored"
        );
        return Ok(());
    };
    let edit = match field {
        EditField::Name => EditInput::Name(value),
        EditField::Date => EditInput::Date(value),
        EditField::Year => EditInput::Year(Some(value)),
        EditField::Username => EditInput::Username(Some(value)),
    };
    let chat = input.message.chat.id;
    let now = ctx.deps.clock.now_utc();
    let result = ctx
        .deps
        .birthdays
        .edit(chat.0, birthday_id, &edit, actor_user_id(&input.actor), now)
        .await;
    let lang = ctx.lang().await;
    match result {
        Ok(edited) => {
            end_dialog(ctx, &input.dialog).await?;
            let page = list::find_record_page(&ctx.deps, chat, &edited.record).await?;
            let mut text = Html::text(&i18n::t(lang, Key::EditSaved, &[]));
            if edited.year_cleared {
                text = text.line(Html::text(&i18n::t(lang, Key::EditYearCleared, &[])));
            }
            let text = text.line(Html::new()).line(card_text(lang, &edited.record));
            let keyboard = card_keyboard(lang, &edited.record, page);
            send_reply(ctx, &input, &text, SendOptions::new().keyboard(keyboard)).await
        }
        Err(AppError::User(UserError::InvalidInput(error))) => {
            // The old value stays and the dialog stays open for another try.
            tracing::debug!(
                event = "edit_rejected",
                error_code = error.code(),
                "edit value rejected"
            );
            let reason = user_error_text(lang, UserError::InvalidInput(error));
            let hint = Html::text(&i18n::t(lang, Key::EditRejected, &[]));
            let text = match reason {
                Some(reason) => Html::text(&reason).line(hint),
                None => hint,
            };
            send_reply(ctx, &input, &text, SendOptions::new()).await
        }
        Err(AppError::User(UserError::NotFound)) => {
            end_dialog(ctx, &input.dialog).await?;
            Err(AppError::User(UserError::NotFound))
        }
        Err(error) => Err(error),
    }
}

/// Removes the finished `Edit` dialog; a dialog replaced meanwhile is left
/// to its new owner.
async fn end_dialog<S: Storage>(ctx: &Ctx<S>, active: &ActiveDialog) -> Result<(), AppError> {
    let mut tx = ctx.deps.db.begin().await.map_err(AppError::from_storage)?;
    match dialog::consume(&mut tx, active, ctx.deps.clock.now_utc()).await {
        Ok(()) | Err(DialogError::Gone) => {}
        Err(error) => return Err(AppError::from_dialog(error)),
    }
    Transaction::commit(tx)
        .await
        .map_err(AppError::from_storage)?;
    Ok(())
}

/// Sends `text` in answer to the input; in a group as a reply to it.
async fn send_reply<S: Storage>(
    ctx: &Ctx<S>,
    input: &DialogInput<'_>,
    text: &Html,
    options: SendOptions,
) -> Result<(), AppError> {
    let message = input.message;
    let options = match chat_kind(&message.chat) {
        ChatKind::Private => options,
        ChatKind::Group | ChatKind::Supergroup | ChatKind::Channel => options.reply_to(message.id),
    };
    ctx.deps
        .telegram
        .send_text(message.chat.id, text, options)
        .await
        .map(|_| ())
        .map_err(|error| AppError::internal("flows.card.send", error))
}

/// Sets the callback notice.
fn set_notice<S: Storage>(ctx: &Ctx<S>, lang: Lang, key: Key) {
    if let Some(answer) = &ctx.callback {
        answer.notice(i18n::t(lang, key, &[]));
    }
}

/// `change_log.actor_user_id` of a dialog's author; `None` for an anonymous
/// admin.
fn actor_user_id(actor: &Actor) -> Option<i64> {
    match actor {
        Actor::User(user) => i64::try_from(user.0).ok(),
        Actor::AnonymousAdmin | Actor::ForeignChannel | Actor::Unknown => None,
    }
}

/// The prompt of an edit.
const fn prompt_key(field: EditField) -> Key {
    match field {
        EditField::Name => Key::EditPromptName,
        EditField::Date => Key::EditPromptDate,
        EditField::Year => Key::EditPromptYear,
        EditField::Username => Key::EditPromptUsername,
    }
}

/// Text of the card. The username is shown as code, so the card does not
/// mention the person.
fn card_text(lang: Lang, record: &Birthday) -> Html {
    let name = short_name(&record.name, CARD_NAME_GRAPHEMES, CARD_NAME_MAX_UTF16);
    let mut text = Html::bold(&name);
    let date = match (record.day, record.month) {
        (Some(day), Some(month)) => {
            let formatted = match record.year {
                Some(year) => format!("{day:02}.{month:02}.{year}"),
                None => format!("{day:02}.{month:02}"),
            };
            i18n::t(lang, Key::CardDate, &[("date", &formatted)])
        }
        _ => i18n::t(lang, Key::CardNoDate, &[]),
    };
    text = text.line(Html::text(&date));
    if let Some(username) = &record.username {
        text = text.line(
            Html::text(&i18n::t(lang, Key::CardUsername, &[]))
                .and(Html::text(" "))
                .and(Html::code(&username.mention())),
        );
    }
    if let Some(notes) = &record.notes {
        text = text.line(Html::text(&i18n::t(
            lang,
            Key::CardNotes,
            &[("notes", notes.as_str())],
        )));
    }
    if record.status == BirthdayStatus::NeedsReview {
        text = text.line(Html::text(&i18n::t(lang, Key::CardNeedsReview, &[])));
    }
    text
}

/// Keyboard of the card. The year needs a date, so a record without one
/// gets no year button.
pub fn card_keyboard(lang: Lang, record: &Birthday, page: u16) -> InlineKeyboard {
    let id = record.id;
    let button = |key: Key, data: CallbackData| InlineButton::new(i18n::t(lang, key, &[]), data);
    let edit = |key: Key, field: EditField| button(key, CallbackData::Edit { id, field });
    let mut second = Vec::new();
    if record.day_month().is_some() {
        second.push(edit(Key::CardEditYear, EditField::Year));
    }
    second.push(edit(Key::CardEditUsername, EditField::Username));
    let mut clear = Vec::new();
    if record.year.is_some() {
        clear.push(button(
            Key::CardClearYear,
            CallbackData::Clear {
                id,
                field: ClearField::Year,
            },
        ));
    }
    if record.username.is_some() {
        clear.push(button(
            Key::CardClearUsername,
            CallbackData::Clear {
                id,
                field: ClearField::Username,
            },
        ));
    }
    InlineKeyboard::new()
        .row([
            edit(Key::CardEditName, EditField::Name),
            edit(Key::CardEditDate, EditField::Date),
        ])
        .row(second)
        .row(clear)
        .row([button(Key::CardDelete, CallbackData::Delete { id })])
        .row([button(Key::CardBackToList, CallbackData::List { page })])
}

/// The delete question: «Да» carries the id and nonce of `dialog`, «Нет»
/// returns to the card.
fn delete_screen(
    lang: Lang,
    record: &Birthday,
    dialog: &ActiveDialog,
    page: u16,
) -> (Html, InlineKeyboard) {
    let name = short_name(&record.name, PROMPT_NAME_GRAPHEMES, PROMPT_NAME_MAX_UTF16);
    let date = day_month_label(record);
    let text = Html::text(&i18n::t(
        lang,
        Key::DeleteQuestion,
        &[("name", &name), ("date", &date)],
    ));
    let keyboard = InlineKeyboard::new().row([
        InlineButton::new(
            i18n::t(lang, Key::DeleteYes, &[]),
            CallbackData::DeleteConfirm {
                id: record.id,
                nonce: dialog.nonce,
            },
        ),
        InlineButton::new(
            i18n::t(lang, Key::DeleteNo, &[]),
            CallbackData::Card {
                id: record.id,
                page,
            },
        ),
    ]);
    (text, keyboard)
}

/// `DD.MM` of a record, or `—` without a date.
pub fn day_month_label(record: &Birthday) -> String {
    match (record.day, record.month) {
        (Some(day), Some(month)) => format!("{day:02}.{month:02}"),
        _ => NO_DATE.to_owned(),
    }
}

/// `name` cut to `max_graphemes` graphemes and `max_utf16` UTF-16 units with
/// `…`: legacy names may be arbitrarily long and must not push a screen past
/// the Telegram message limit.
pub fn short_name(name: &PersonName, max_graphemes: usize, max_utf16: usize) -> String {
    let budget = max_utf16.saturating_sub(1);
    let mut out = String::new();
    let mut used = 0usize;
    for (count, grapheme) in name.as_str().graphemes(true).enumerate() {
        let len = grapheme.encode_utf16().count();
        let is_over_limit = count >= max_graphemes || used.saturating_add(len) > budget;
        if is_over_limit {
            out.push('…');
            return out;
        }
        out.push_str(grapheme);
        used = used.saturating_add(len);
    }
    out
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use teloxide::types::{CallbackQueryId, ChatId, MessageId, UserId};

    use super::*;
    use crate::dialog::{DialogKey, Lookup};
    use crate::domain::{BirthDate, BirthdaySource, DateError, DayMonth, InputError, Username};
    use crate::handlers::testkit::*;
    use crate::logging::LogFormat;
    use crate::storage::birthdays::NewBirthday;
    use crate::telegram::callback::MAX_CALLBACK_DATA_LEN;
    use crate::telegram::{api::Markup, MemberStatus, Nonce};

    const GROUP: i64 = -100_800;
    const ADMIN: u64 = 5_001;
    const ADMIN2: u64 = 5_002;
    const MEMBER: u64 = 5_003;
    const OWNER: u64 = 5_004;
    /// Synthetic name that must never appear in logs.
    const SECRET_NAME: &str = "Зюзякин Фёклыч";

    fn owner_chat() -> i64 {
        i64::try_from(OWNER).unwrap()
    }

    fn roles(h: &Harness) {
        h.fake
            .set_member_status(ChatId(GROUP), UserId(ADMIN), MemberStatus::Administrator);
        h.fake
            .set_member_status(ChatId(GROUP), UserId(ADMIN2), MemberStatus::Owner);
        h.fake
            .set_member_status(ChatId(GROUP), UserId(MEMBER), MemberStatus::Member);
    }

    fn record(name: &str, day: u32, month: u32, year: Option<u32>) -> NewBirthday {
        NewBirthday::from_input(
            PersonName::parse(name).unwrap(),
            BirthDate::new(DayMonth::new(day, month).unwrap(), year, 2026).unwrap(),
            None,
            None,
            BirthdaySource::Input,
            None,
            now(),
        )
    }

    async fn seed(h: &Harness, chat: i64, new: &NewBirthday) -> i64 {
        if h.chat_row(chat).await.is_none() {
            h.ensure_chat(chat).await;
        }
        let mut tx = h.deps.db.begin().await.unwrap();
        let id = tx.insert_birthday(chat, new, h.now()).await.unwrap();
        tx.commit().await.unwrap();
        id
    }

    async fn get(h: &Harness, chat: i64, id: i64) -> Option<Birthday> {
        let mut conn = h.deps.db.session().await.unwrap();
        conn.get_birthday(chat, id).await.unwrap()
    }

    fn answers(h: &Harness, update_id: u32) -> Vec<crate::telegram::fake::CallbackAnswer> {
        h.fake
            .callback_answers_for(&CallbackQueryId(format!("cbq{update_id}")))
    }

    fn single_answer(h: &Harness, update_id: u32) -> (Option<String>, bool) {
        let answers = answers(h, update_id);
        assert_eq!(answers.len(), 1, "exactly one answer");
        (answers[0].text.clone(), answers[0].alert)
    }

    fn t(key: Key) -> String {
        i18n::t(Lang::Ru, key, &[])
    }

    /// Keyboard of the last edit of the message with the button.
    fn last_keyboard(h: &Harness) -> InlineKeyboard {
        h.fake.edits().last().unwrap().keyboard.clone().unwrap()
    }

    fn confirm_data(keyboard: &InlineKeyboard) -> String {
        keyboard
            .buttons()
            .find(|b| matches!(b.data(), CallbackData::DeleteConfirm { .. }))
            .unwrap()
            .data()
            .encode()
    }

    fn data(keyboard: &InlineKeyboard) -> Vec<Vec<String>> {
        keyboard
            .rows()
            .iter()
            .map(|row| row.iter().map(|b| b.data().encode()).collect())
            .collect()
    }

    async fn change_log_actions(h: &Harness) -> Vec<String> {
        let mut conn = h.deps.db.pool().acquire().await.unwrap();
        sqlx::query_scalar("SELECT action FROM change_log ORDER BY id")
            .fetch_all(&mut *conn)
            .await
            .unwrap()
    }

    // --- Screens ------------------------------------------------------------------

    #[tokio::test]
    async fn card_shows_fields_and_every_button() {
        let h = Harness::new().await;
        let mut new = record("Анна Каренина", 15, 3, Some(1990));
        new.username = Some(Username::parse("anna_k").unwrap());
        let id = seed(&h, GROUP, &new).await;
        let card = get(&h, GROUP, id).await.unwrap();
        let text = card_text(Lang::Ru, &card);
        assert_eq!(
            text.plain_text(),
            "Анна Каренина\nДата: 15.03.1990\nНик: @anna_k"
        );
        // The username is code, not a mention.
        assert!(text.render().contains("<code>@anna_k</code>"));
        let keyboard = card_keyboard(Lang::Ru, &card, 3);
        assert_eq!(
            data(&keyboard),
            vec![
                vec![format!("v1:edit:{id}:name"), format!("v1:edit:{id}:date")],
                vec![format!("v1:edit:{id}:year"), format!("v1:edit:{id}:user")],
                vec![format!("v1:clr:{id}:year"), format!("v1:clr:{id}:user")],
                vec![format!("v1:del:{id}")],
                vec!["v1:list:3".to_owned()],
            ]
        );
        for button in keyboard.buttons() {
            assert!(button.data().encode().len() <= MAX_CALLBACK_DATA_LEN);
        }
    }

    #[tokio::test]
    async fn needs_review_card_is_marked_and_has_no_year_button() {
        let h = Harness::new().await;
        let mut new = record("Битая", 1, 1, None);
        new.day_month = None;
        new.review_reason = Some("date_invalid");
        let id = seed(&h, GROUP, &new).await;
        let card = get(&h, GROUP, id).await.unwrap();
        let text = card_text(Lang::Ru, &card).plain_text();
        assert!(text.contains(&t(Key::CardNoDate)), "{text}");
        assert!(text.contains(&t(Key::CardNeedsReview)), "{text}");
        assert_eq!(
            data(&card_keyboard(Lang::Ru, &card, 0))[1],
            vec![format!("v1:edit:{id}:user")]
        );
    }

    #[test]
    fn short_name_cuts_by_graphemes_and_utf16() {
        let name = PersonName::from_stored("Анна-Мария".to_owned());
        assert_eq!(short_name(&name, 64, 256), "Анна-Мария");
        assert_eq!(short_name(&name, 4, 256), "Анна…");
        let family = PersonName::from_stored("👨‍👩‍👧‍👦".repeat(10));
        // 11 UTF-16 units each: two fit into 23 with the ellipsis.
        let cut = short_name(&family, 64, 23);
        assert_eq!(cut, format!("{}…", "👨‍👩‍👧‍👦".repeat(2)));
        assert!(cut.encode_utf16().count() <= 23);
    }

    // --- Delete from the menu in four presses ---------------------------------------

    #[tokio::test]
    async fn delete_from_menu_in_four_presses() {
        let h = Harness::new().await;
        roles(&h);
        let keep = seed(&h, GROUP, &record("Остаётся", 2, 2, None)).await;
        let id = seed(&h, GROUP, &record(SECRET_NAME, 15, 3, None)).await;
        // 1. List.
        h.run(callback(1, group(GROUP), ADMIN, "v1:list:0")).await;
        assert!(last_keyboard(&h)
            .buttons()
            .any(|b| b.data() == &CallbackData::Card { id, page: 0 }));
        // 2. The record.
        h.run(callback(2, group(GROUP), ADMIN, &format!("v1:card:{id}:0")))
            .await;
        assert!(h.fake.edits().last().unwrap().text.starts_with(SECRET_NAME));
        // 3. Delete.
        h.run(callback(3, group(GROUP), ADMIN, &format!("v1:del:{id}")))
            .await;
        let question = h.fake.edits().last().unwrap().text.clone();
        assert_eq!(
            question,
            i18n::t(
                Lang::Ru,
                Key::DeleteQuestion,
                &[("name", SECRET_NAME), ("date", "15.03")]
            )
        );
        let yes = confirm_data(&last_keyboard(&h));
        assert!(yes.len() <= MAX_CALLBACK_DATA_LEN);
        // 4. Yes.
        h.run(callback(4, group(GROUP), ADMIN, &yes)).await;
        assert!(get(&h, GROUP, id).await.is_none());
        assert!(get(&h, GROUP, keep).await.is_some());
        let after = h.fake.edits().last().unwrap().clone();
        assert!(after.text.starts_with("📋 Дни рождения (стр. 1/1)"));
        assert!(!after.text.contains(SECRET_NAME));
        assert_eq!(after.message_id, MessageId(5));
        assert_eq!(single_answer(&h, 4), (Some(t(Key::RecordDeleted)), false));
        // Exactly one journal row, the dialog is gone.
        assert_eq!(change_log_actions(&h).await, vec!["delete"]);
        assert_eq!(
            h.dialog(DialogKey::user(GROUP, i64::try_from(ADMIN).unwrap()))
                .await,
            Lookup::None
        );
        assert!(h.fake.sent().is_empty());
        for update in 1..=4 {
            assert_eq!(answers(&h, update).len(), 1);
        }
    }

    #[tokio::test]
    async fn after_deletion_the_page_of_the_record_is_shown() {
        let h = Harness::new().await;
        roles(&h);
        let mut ids = Vec::new();
        for i in 0..12u32 {
            ids.push(seed(&h, GROUP, &record(&format!("Имя {i:02}"), i + 2, 4, None)).await);
        }
        let last = ids[11];
        h.run(callback(1, group(GROUP), ADMIN, &format!("v1:del:{last}")))
            .await;
        let keyboard = last_keyboard(&h);
        assert!(keyboard
            .buttons()
            .any(|b| b.data() == &CallbackData::Card { id: last, page: 1 }));
        h.run(callback(2, group(GROUP), ADMIN, &confirm_data(&keyboard)))
            .await;
        // The record was on page 2 of 2; 11 records keep two pages and page 2
        // now shows the remaining one.
        let text = h.fake.edits().last().unwrap().text.clone();
        assert!(text.starts_with("📋 Дни рождения (стр. 2/2)"), "{text}");
        assert!(text.contains("11. Имя 10"), "{text}");
        assert!(!text.contains("Имя 11"), "{text}");
    }

    // --- Two admins, different records, by id -----------------------------------------

    #[tokio::test]
    async fn two_admins_delete_different_records_by_id() {
        let h = Harness::new().await;
        roles(&h);
        let a = seed(&h, GROUP, &record("Первая", 1, 5, None)).await;
        let b = seed(&h, GROUP, &record("Вторая", 2, 5, None)).await;
        let c = seed(&h, GROUP, &record("Третья", 3, 5, None)).await;
        h.run(callback(1, group(GROUP), ADMIN, &format!("v1:del:{a}")))
            .await;
        let yes_a = confirm_data(&last_keyboard(&h));
        h.run(callback(2, group(GROUP), ADMIN2, &format!("v1:del:{c}")))
            .await;
        let yes_c = confirm_data(&last_keyboard(&h));
        // Admin 2 deletes first; the page shifts, admin 1 still deletes `a`.
        h.run(callback(3, group(GROUP), ADMIN2, &yes_c)).await;
        h.run(callback(4, group(GROUP), ADMIN, &yes_a)).await;
        assert!(get(&h, GROUP, a).await.is_none());
        assert!(get(&h, GROUP, b).await.is_some());
        assert!(get(&h, GROUP, c).await.is_none());
        assert_eq!(change_log_actions(&h).await, vec!["delete", "delete"]);
    }

    // --- Another admin, after the TTL, twice ------------------------------------------

    #[tokio::test]
    async fn other_admin_confirm_deletes_nothing() {
        let h = Harness::new().await;
        roles(&h);
        let id = seed(&h, GROUP, &record("Цель", 1, 6, None)).await;
        h.run(callback(1, group(GROUP), ADMIN, &format!("v1:del:{id}")))
            .await;
        let yes = confirm_data(&last_keyboard(&h));
        let edits = h.fake.edits().len();
        h.run(callback(2, group(GROUP), ADMIN2, &yes)).await;
        assert!(get(&h, GROUP, id).await.is_some());
        assert_eq!(single_answer(&h, 2), (Some(t(Key::ButtonExpired)), true));
        assert_eq!(h.fake.edits().len(), edits);
        assert!(change_log_actions(&h).await.is_empty());
        // The initiator's dialog is untouched and still works.
        h.run(callback(3, group(GROUP), ADMIN, &yes)).await;
        assert!(get(&h, GROUP, id).await.is_none());
    }

    #[tokio::test]
    async fn confirm_after_ttl_deletes_nothing() {
        let h = Harness::new().await;
        roles(&h);
        let id = seed(&h, GROUP, &record("Цель", 1, 6, None)).await;
        h.run(callback(1, group(GROUP), ADMIN, &format!("v1:del:{id}")))
            .await;
        let yes = confirm_data(&last_keyboard(&h));
        h.clock.advance(Duration::from_secs(601));
        h.run(callback(2, group(GROUP), ADMIN, &yes)).await;
        assert!(get(&h, GROUP, id).await.is_some());
        assert_eq!(single_answer(&h, 2), (Some(t(Key::DialogExpired)), true));
    }

    #[tokio::test]
    async fn second_press_of_yes_does_nothing() {
        let h = Harness::new().await;
        roles(&h);
        let id = seed(&h, GROUP, &record("Цель", 1, 6, None)).await;
        h.run(callback(1, group(GROUP), ADMIN, &format!("v1:del:{id}")))
            .await;
        let yes = confirm_data(&last_keyboard(&h));
        h.run(callback(2, group(GROUP), ADMIN, &yes)).await;
        h.run(callback(3, group(GROUP), ADMIN, &yes)).await;
        // The record is gone: the second press is a stale record button.
        assert_eq!(single_answer(&h, 3), (Some(t(Key::RecordNotFound)), true));
        assert_eq!(change_log_actions(&h).await, vec!["delete"]);
    }

    #[tokio::test]
    async fn forged_nonce_deletes_nothing() {
        let h = Harness::new().await;
        roles(&h);
        let id = seed(&h, GROUP, &record("Цель", 1, 6, None)).await;
        h.run(callback(1, group(GROUP), ADMIN, &format!("v1:del:{id}")))
            .await;
        let forged = CallbackData::DeleteConfirm {
            id,
            nonce: Nonce::from_bits(12_345),
        }
        .encode();
        h.run(callback(2, group(GROUP), ADMIN, &forged)).await;
        assert!(get(&h, GROUP, id).await.is_some());
        assert_eq!(single_answer(&h, 2), (Some(t(Key::ButtonExpired)), true));
    }

    #[tokio::test]
    async fn stale_record_buttons_say_record_already_deleted() {
        let h = Harness::new().await;
        roles(&h);
        let id = seed(&h, GROUP, &record("Цель", 1, 6, None)).await;
        let mut tx = h.deps.db.begin().await.unwrap();
        tx.delete_birthday(GROUP, id, None, h.now()).await.unwrap();
        tx.commit().await.unwrap();
        for (update, data) in [
            (1, format!("v1:card:{id}:0")),
            (2, format!("v1:edit:{id}:name")),
            (3, format!("v1:clr:{id}:year")),
            (4, format!("v1:del:{id}")),
        ] {
            h.run(callback(update, group(GROUP), ADMIN, &data)).await;
            assert_eq!(
                single_answer(&h, update),
                (Some(t(Key::RecordNotFound)), true)
            );
        }
        assert!(h.fake.edits().is_empty());
    }

    #[tokio::test]
    async fn record_of_another_chat_is_not_shown() {
        let h = Harness::new().await;
        roles(&h);
        let foreign = seed(&h, owner_chat(), &record("Чужая", 1, 6, None)).await;
        h.run(callback(
            1,
            group(GROUP),
            ADMIN,
            &format!("v1:card:{foreign}:0"),
        ))
        .await;
        assert_eq!(single_answer(&h, 1), (Some(t(Key::RecordNotFound)), true));
        h.run(callback(
            2,
            group(GROUP),
            ADMIN,
            &format!("v1:del:{foreign}"),
        ))
        .await;
        assert!(get(&h, owner_chat(), foreign).await.is_some());
    }

    #[tokio::test]
    async fn member_cannot_open_card_or_delete() {
        let h = Harness::new().await;
        roles(&h);
        let id = seed(&h, GROUP, &record("Цель", 1, 6, None)).await;
        h.run(callback(
            1,
            group(GROUP),
            MEMBER,
            &format!("v1:card:{id}:0"),
        ))
        .await;
        h.run(callback(2, group(GROUP), MEMBER, &format!("v1:del:{id}")))
            .await;
        assert_eq!(single_answer(&h, 1), (Some(t(Key::AccessDenied)), true));
        assert_eq!(single_answer(&h, 2), (Some(t(Key::AccessDenied)), true));
        assert!(h.fake.edits().is_empty());
        assert_eq!(h.count("dialogs").await, 0);
    }

    #[tokio::test]
    async fn no_returns_to_the_card() {
        let h = Harness::new().await;
        roles(&h);
        let id = seed(&h, GROUP, &record("Цель", 1, 6, None)).await;
        h.run(callback(1, group(GROUP), ADMIN, &format!("v1:del:{id}")))
            .await;
        let no = last_keyboard(&h)
            .buttons()
            .find(|b| matches!(b.data(), CallbackData::Card { .. }))
            .unwrap()
            .data()
            .encode();
        h.run(callback(2, group(GROUP), ADMIN, &no)).await;
        assert!(h.fake.edits().last().unwrap().text.starts_with("Цель"));
        assert!(get(&h, GROUP, id).await.is_some());
    }

    // --- Edits ----------------------------------------------------------------------

    #[tokio::test]
    async fn edit_name_in_private_chat() {
        let h = Harness::new().await;
        let chat = owner_chat();
        let id = seed(&h, chat, &record("Старое", 1, 6, None)).await;
        h.run(callback(
            1,
            private(OWNER),
            OWNER,
            &format!("v1:edit:{id}:name"),
        ))
        .await;
        let prompt = h.fake.sent_to(ChatId(chat));
        assert_eq!(prompt.len(), 1);
        assert_eq!(
            prompt[0].text,
            i18n::t(Lang::Ru, Key::EditPromptName, &[("name", "Старое")])
        );
        assert!(matches!(
            h.dialog(DialogKey::user(chat, chat)).await,
            Lookup::Active(_)
        ));
        h.run(message(2, private(OWNER), user(OWNER), "Новое Имя"))
            .await;
        let record = get(&h, chat, id).await.unwrap();
        assert_eq!(record.name.as_str(), "Новое Имя");
        let sent = h.fake.sent_to(ChatId(chat));
        assert_eq!(sent.len(), 2);
        assert!(sent[1].text.starts_with(&t(Key::EditSaved)));
        assert!(sent[1].text.contains("Новое Имя"));
        assert!(matches!(sent[1].options.markup, Markup::Inline(_)));
        assert_eq!(h.dialog(DialogKey::user(chat, chat)).await, Lookup::None);
        assert_eq!(change_log_actions(&h).await, vec!["edit"]);
    }

    #[tokio::test]
    async fn invalid_date_is_rejected_with_reason_and_old_value_kept() {
        let h = Harness::new().await;
        let chat = owner_chat();
        let id = seed(&h, chat, &record("Цель", 14, 3, None)).await;
        h.run(callback(
            1,
            private(OWNER),
            OWNER,
            &format!("v1:edit:{id}:date"),
        ))
        .await;
        h.run(message(2, private(OWNER), user(OWNER), "31.02"))
            .await;
        let record = get(&h, chat, id).await.unwrap();
        assert_eq!((record.day, record.month), (Some(14), Some(3)));
        let sent = h.fake.sent_to(ChatId(chat));
        let reply = &sent.last().unwrap().text;
        assert!(reply.contains(&t(Key::EditRejected)), "{reply}");
        if let Some(reason) = user_error_text(
            Lang::Ru,
            UserError::InvalidInput(InputError::Date(DateError::DayOutOfRange {
                day: 31,
                month: 2,
            })),
        ) {
            assert!(reply.starts_with(&reason), "{reply}");
        }
        assert!(change_log_actions(&h).await.is_empty());
        // The dialog stays for another try, which then succeeds.
        assert!(matches!(
            h.dialog(DialogKey::user(chat, chat)).await,
            Lookup::Active(_)
        ));
        h.run(message(3, private(OWNER), user(OWNER), "28.02"))
            .await;
        let record = get(&h, chat, id).await.unwrap();
        assert_eq!((record.day, record.month), (Some(28), Some(2)));
    }

    #[tokio::test]
    async fn edit_in_group_takes_only_a_reply_to_the_prompt() {
        let h = Harness::new().await;
        roles(&h);
        let id = seed(&h, GROUP, &record("Цель", 1, 6, None)).await;
        h.run(callback(
            1,
            group(GROUP),
            ADMIN,
            &format!("v1:edit:{id}:user"),
        ))
        .await;
        let prompt = h.fake.sent_to(ChatId(GROUP));
        assert_eq!(prompt.len(), 1);
        assert_eq!(prompt[0].options.markup, Markup::ForceReply);
        let prompt_id = prompt[0].message_id.0;
        // Another admin's reply is not input for this dialog.
        h.run(reply(
            2,
            group(GROUP),
            user(ADMIN2),
            "@intruder",
            prompt_id,
            bot_user(),
        ))
        .await;
        assert!(get(&h, GROUP, id).await.unwrap().username.is_none());
        h.run(reply(
            3,
            group(GROUP),
            user(ADMIN),
            "@valid_name",
            prompt_id,
            bot_user(),
        ))
        .await;
        let record = get(&h, GROUP, id).await.unwrap();
        assert_eq!(
            record.username.map(Username::into_string).as_deref(),
            Some("valid_name")
        );
        let sent = h.fake.sent_to(ChatId(GROUP));
        assert_eq!(sent.last().unwrap().options.reply_to, Some(MessageId(103)));
    }

    #[tokio::test]
    async fn fixing_the_date_of_a_needs_review_record_makes_it_ok() {
        let h = Harness::new().await;
        let chat = owner_chat();
        let mut new = record("Битая", 1, 1, None);
        new.day_month = None;
        new.review_reason = Some("date_invalid");
        let id = seed(&h, chat, &new).await;
        h.run(callback(
            1,
            private(OWNER),
            OWNER,
            &format!("v1:edit:{id}:date"),
        ))
        .await;
        h.run(message(2, private(OWNER), user(OWNER), "05.07"))
            .await;
        let record = get(&h, chat, id).await.unwrap();
        assert_eq!(record.status, BirthdayStatus::Ok);
        assert!(!h
            .fake
            .sent_to(ChatId(chat))
            .last()
            .unwrap()
            .text
            .contains(&t(Key::CardNeedsReview)));
    }

    #[tokio::test]
    async fn clear_year_and_username() {
        let h = Harness::new().await;
        roles(&h);
        let mut new = record("Цель", 1, 6, Some(1990));
        new.username = Some(Username::parse("someone").unwrap());
        let id = seed(&h, GROUP, &new).await;
        h.run(callback(
            1,
            group(GROUP),
            ADMIN,
            &format!("v1:clr:{id}:year"),
        ))
        .await;
        h.run(callback(
            2,
            group(GROUP),
            ADMIN,
            &format!("v1:clr:{id}:user"),
        ))
        .await;
        let record = get(&h, GROUP, id).await.unwrap();
        assert_eq!((record.year, record.username), (None, None));
        assert_eq!(single_answer(&h, 2), (Some(t(Key::EditSaved)), false));
        let edit = h.fake.edits().last().unwrap().clone();
        assert_eq!(edit.text, "Цель\nДата: 01.06");
        assert_eq!(change_log_actions(&h).await, vec!["edit", "edit"]);
    }

    #[tokio::test]
    async fn edit_of_a_record_deleted_meanwhile_ends_the_dialog() {
        let h = Harness::new().await;
        let chat = owner_chat();
        let id = seed(&h, chat, &record("Цель", 1, 6, None)).await;
        h.run(callback(
            1,
            private(OWNER),
            OWNER,
            &format!("v1:edit:{id}:name"),
        ))
        .await;
        let mut tx = h.deps.db.begin().await.unwrap();
        tx.delete_birthday(chat, id, None, h.now()).await.unwrap();
        tx.commit().await.unwrap();
        h.run(message(2, private(OWNER), user(OWNER), "Новое"))
            .await;
        assert_eq!(
            h.fake.sent_to(ChatId(chat)).last().unwrap().text,
            t(Key::RecordNotFound)
        );
        assert_eq!(h.dialog(DialogKey::user(chat, chat)).await, Lookup::None);
    }

    // --- No personal data in logs ------------------------------------------------------

    #[tokio::test]
    async fn card_and_delete_log_no_names_ids_or_nonces() {
        let h = Harness::new().await;
        roles(&h);
        let id = seed(&h, GROUP, &record(SECRET_NAME, 15, 3, None)).await;
        let (capture, _guard) = capture_logs(LogFormat::Json);
        h.run(callback(1, group(GROUP), ADMIN, &format!("v1:card:{id}:0")))
            .await;
        h.run(callback(2, group(GROUP), ADMIN, &format!("v1:del:{id}")))
            .await;
        let yes = confirm_data(&last_keyboard(&h));
        h.run(callback(3, group(GROUP), ADMIN, &yes)).await;
        let logs = capture.contents();
        assert!(logs.contains("birthday_deleted"), "{logs}");
        assert!(!logs.contains(SECRET_NAME));
        assert!(!logs.contains("15.03"));
        let nonce = yes.rsplit(':').next().unwrap();
        assert!(!logs.contains(nonce));
    }
}
