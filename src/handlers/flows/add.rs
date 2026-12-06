//! Adding a record: `/add <line>` and the add wizard.
//!
//! Invalid input writes nothing, not even the chat row. Only buttons
//! confirm; a probable duplicate is never saved without "Add anyway". The
//! save consumes the dialog in the writing transaction, so of two presses
//! only one saves. Nothing here logs names, dates, usernames or typed text.

use chrono::Datelike;
use teloxide::types::{ChatId, Message, MessageId};

use crate::auth::actor::chat_kind;
use crate::auth::{Actor, ChatKind};
use crate::dialog::{self, ActiveDialog, AddDraft, AddStep, Dialog, DialogError};
use crate::domain::limits::{NAME_MAX_GRAPHEMES, USERNAME_MAX_LEN, USERNAME_MIN_LEN, YEAR_MIN};
use crate::domain::name::ForbiddenChar;
use crate::domain::{
    parse_date, parse_year, BirthDate, DateError, DayMonth, InputError, NameError, PersonName,
    Username, UsernameError,
};
use crate::error::{AppError, InternalError, UserError};
use crate::handlers::callbacks::{self, Checked, Press};
use crate::handlers::messages::{self, Content, DialogInput};
use crate::handlers::{dialog_key, Ctx};
use crate::i18n::{self, Key, Lang};
use crate::services::birthdays::{
    AddOutcome, Added, AutoEnabled, ChatTarget, DuplicatePolicy, NewRecord,
};
use crate::services::settings::{format_minute, timezone_label};
use crate::storage::birthdays::Birthday;
use crate::storage::{ChatRepository, Storage, Transaction};
use crate::telegram::errors::codes;
use crate::telegram::{CallbackData, Html, InlineButton, InlineKeyboard, SendOptions};

/// Most existing records listed in a duplicate warning; duplicates share
/// name and date, so more add nothing.
const DUPLICATES_SHOWN: usize = 5;

/// `/add [line]`: the wizard without arguments, otherwise saves at once.
///
/// # Errors
///
/// Storage and Telegram failures. Validation errors and a reached quota are
/// answered here, not returned.
pub async fn handle_command<S: Storage>(
    ctx: &Ctx<S>,
    message: &Message,
    actor: &Actor,
    args: &str,
) -> Result<(), AppError> {
    if args.trim().is_empty() {
        let lang = ctx.lang().await;
        let draft = Dialog::Add(AddStep::Name, AddDraft::default());
        messages::start_dialog(ctx, message, actor, draft, &name_prompt(lang)).await?;
        tracing::debug!(event = "add_wizard_started", from = "command");
        return Ok(());
    }
    let place = Place::reply_to(message);
    let lang = ctx.lang().await;
    let now = ctx.deps.clock.now_utc();
    let chat = message.chat.id;
    let current_year = ctx.deps.birthdays.local_today(chat.0, now).await?.year();
    let record = match NewRecord::parse_line(args, current_year) {
        Ok(record) => record,
        Err(UserError::InvalidInput(error)) => {
            tracing::debug!(event = "add_rejected", error_code = error.code());
            return place
                .send(ctx, &Html::text(&input_error_text(lang, error)), None)
                .await
                .map(|_| ());
        }
        Err(other) => return Err(AppError::User(other)),
    };
    let language_code = message
        .from
        .as_ref()
        .and_then(|user| user.language_code.as_deref());
    let target = ChatTarget {
        chat_id: chat.0,
        kind: chat_kind(&message.chat).into(),
        language_code,
    };
    let created_by = actor_user_id(actor);
    let outcome = ctx
        .deps
        .birthdays
        .add(&target, created_by, &record, DuplicatePolicy::Warn, now)
        .await;
    match outcome {
        Ok(AddOutcome::Added(added)) => {
            tracing::debug!(event = "add_saved", from = "line");
            let (text, keyboard) = saved_card(lang, &added);
            place.send(ctx, &text, Some(keyboard)).await.map(|_| ())
        }
        Ok(AddOutcome::ProbableDuplicates(found)) => {
            let key = dialog_key(chat, actor).ok_or_else(|| {
                AppError::Internal(InternalError::message("flows.add.dialog_without_key"))
            })?;
            let draft = draft_from_record(&record);
            let mut active = start_confirmation(ctx, &target, key, draft.clone()).await?;
            let text = duplicate_text(lang, None, &found);
            let keyboard = duplicate_keyboard(lang);
            let sent = place.send(ctx, &text, Some(keyboard)).await?;
            store_prompt(ctx, &mut active, sent).await?;
            tracing::debug!(event = "add_duplicate_warning", from = "line");
            Ok(())
        }
        Err(AppError::User(error)) => match user_error_text(lang, error) {
            Some(text) => place.send(ctx, &Html::text(&text), None).await.map(|_| ()),
            None => Err(AppError::User(error)),
        },
        Err(error) => Err(error),
    }
}

/// Text input for the add wizard at a text step.
///
/// # Errors
///
/// Storage and Telegram failures; a dialog of another kind is an internal
/// error.
pub async fn handle_input<S: Storage>(
    ctx: &Ctx<S>,
    input: DialogInput<'_>,
) -> Result<(), AppError> {
    let Dialog::Add(step, draft) = &input.dialog.dialog else {
        return Err(AppError::Internal(InternalError::message(
            "flows.add.wrong_dialog_kind",
        )));
    };
    let (step, mut draft) = (*step, draft.clone());
    let lang = ctx.lang().await;
    let place = Place::reply_to(input.message);
    let Content::Text(text) = input.content else {
        tracing::debug!(
            event = "add_input_rejected",
            step = step.as_str(),
            error_code = "not_text"
        );
        let reason = i18n::t(lang, Key::AddInputNotText, &[]);
        return repeat_prompt(ctx, &place, &input.dialog, step, &draft, lang, &reason).await;
    };
    let current_year = ctx
        .deps
        .birthdays
        .local_today(input.message.chat.id.0, ctx.deps.clock.now_utc())
        .await?
        .year();
    let next = match apply_answer(step, &mut draft, text, current_year) {
        Ok(Some(next)) => next,
        // The confirmation step takes only buttons (filtered by the router).
        Ok(None) => return Ok(()),
        Err(error) => {
            tracing::debug!(
                event = "add_input_rejected",
                step = step.as_str(),
                error_code = error.code()
            );
            let reason = input_error_text(lang, error);
            return repeat_prompt(ctx, &place, &input.dialog, step, &draft, lang, &reason).await;
        }
    };
    go_to_step(ctx, &place, &input.dialog, next, draft, lang).await
}

/// Buttons of the add flow after the router's checks.
///
/// # Errors
///
/// Storage and Telegram failures; [`UserError::StaleButton`] for a button
/// of another flow or without the matched dialog.
pub async fn handle_button<S: Storage>(
    ctx: &Ctx<S>,
    press: &Press<'_>,
    data: CallbackData,
    checked: Checked,
) -> Result<(), AppError> {
    let lang = ctx.lang().await;
    match data {
        CallbackData::Add => {
            let draft = Dialog::Add(AddStep::Name, AddDraft::default());
            callbacks::start_button_dialog(ctx, press, draft, &name_prompt(lang)).await?;
            tracing::debug!(event = "add_wizard_started", from = "button");
            Ok(())
        }
        CallbackData::AddSkip => {
            let active = matched_dialog(checked)?;
            let Dialog::Add(step, draft) = &active.dialog else {
                return Err(AppError::User(UserError::StaleButton));
            };
            if !step.is_optional() {
                return Err(AppError::User(UserError::StaleButton));
            }
            tracing::debug!(event = "add_step_skipped", step = step.as_str());
            let place = Place::Edit(press);
            go_to_step(ctx, &place, &active, step.next(), draft.clone(), lang).await
        }
        CallbackData::AddSave => {
            confirm_record(ctx, press, matched_dialog(checked)?, DuplicatePolicy::Warn).await
        }
        CallbackData::AddDuplicate => {
            confirm_record(ctx, press, matched_dialog(checked)?, DuplicatePolicy::Allow).await
        }
        _ => Err(AppError::User(UserError::StaleButton)),
    }
}

/// Prompt of the name step.
fn name_prompt(lang: Lang) -> Html {
    Html::text(&i18n::t(lang, Key::AddPromptName, &[]))
}

/// The line shown when a record or an import switched reminders on.
pub fn auto_enabled_text(lang: Lang, enabled: AutoEnabled) -> String {
    auto_enabled_message(lang, Key::SettingsEnabledNotice, enabled)
}

/// The "reminders enabled" message under `key`, with the time and zone as
/// the settings screen shows them.
fn auto_enabled_message(lang: Lang, key: Key, enabled: AutoEnabled) -> String {
    let time = format_minute(enabled.notify_minute);
    let timezone = timezone_label(enabled.timezone);
    i18n::t(lang, key, &[("time", &time), ("timezone", &timezone)])
}

/// Text of the user errors this flow answers itself; `None` for the others.
pub fn user_error_text(lang: Lang, error: UserError) -> Option<String> {
    match error {
        UserError::InvalidInput(error) => Some(input_error_text(lang, error)),
        UserError::LimitReached { limit } => Some(i18n::t(
            lang,
            Key::AddLimitReached,
            &[("limit", &limit.to_string())],
        )),
        _ => None,
    }
}

/// Concrete reason of a validation error.
fn input_error_text(lang: Lang, error: InputError) -> String {
    let t = |key: Key| i18n::t(lang, key, &[]);
    match error {
        InputError::Empty => t(Key::InputEmpty),
        InputError::TooLong => t(Key::InputTooLong),
        InputError::MissingSeparator => t(Key::InputMissingSeparator),
        InputError::TooManyFields => t(Key::InputTooManyFields),
        InputError::Name(error) => name_error_text(lang, error),
        InputError::Date(error) => date_error_text(lang, error),
        InputError::Username(error) => username_error_text(lang, error),
    }
}

/// The dialog the router matched; its absence means a misrouted button.
fn matched_dialog(checked: Checked) -> Result<ActiveDialog, AppError> {
    checked
        .dialog
        .ok_or_else(|| AppError::User(UserError::StaleButton))
}

/// Applies a typed answer to `draft`: the next step, `None` at the
/// confirmation step, or the validation error.
fn apply_answer(
    step: AddStep,
    draft: &mut AddDraft,
    text: &str,
    current_year: i32,
) -> Result<Option<AddStep>, InputError> {
    match step {
        AddStep::Name => {
            let name = PersonName::parse(text).map_err(InputError::Name)?;
            draft.name = Some(name.into_string());
            Ok(Some(AddStep::Date))
        }
        AddStep::Date => {
            let date = parse_date(text, current_year).map_err(InputError::Date)?;
            let day_month = date.day_month();
            draft.day = Some(day_month.day());
            draft.month = Some(day_month.month());
            draft.year = date.year().map(i32::from);
            // A date typed with the year makes the year step pointless.
            Ok(Some(if draft.year.is_some() {
                AddStep::Username
            } else {
                AddStep::Year
            }))
        }
        AddStep::Year => {
            let day_month = draft_day_month(draft).ok_or(InputError::Date(DateError::Empty))?;
            let year = parse_year(text, day_month, current_year).map_err(InputError::Date)?;
            draft.year = Some(i32::from(year));
            Ok(Some(AddStep::Username))
        }
        AddStep::Username => {
            let username = Username::parse(text).map_err(InputError::Username)?;
            draft.username = Some(username.into_string());
            Ok(Some(AddStep::Confirm))
        }
        AddStep::Confirm => Ok(None),
    }
}

/// Moves the dialog to `next` and shows the next prompt or the confirmation
/// card.
async fn go_to_step<S: Storage>(
    ctx: &Ctx<S>,
    place: &Place<'_>,
    current: &ActiveDialog,
    next: AddStep,
    draft: AddDraft,
    lang: Lang,
) -> Result<(), AppError> {
    let (text, markup) = if next == AddStep::Confirm {
        let record = build_checked_record(&draft, ctx, current.key.chat_id).await?;
        let found = ctx
            .deps
            .birthdays
            .find_duplicates(current.key.chat_id, &record.name, record.date.day_month())
            .await?;
        let text = if found.is_empty() {
            Html::text(&i18n::t(lang, Key::AddConfirmTitle, &[])).line(record_line(&record))
        } else {
            duplicate_text(lang, Some(&record), &found)
        };
        (
            text,
            Markup::Keyboard(card_keyboard(lang, !found.is_empty())),
        )
    } else {
        step_prompt(lang, next, place.is_group())
    };
    let sent = place.show(ctx, &text, markup).await?;
    store_next_step(ctx, current, Dialog::Add(next, draft), sent).await?;
    tracing::debug!(event = "add_step", step = next.as_str());
    Ok(())
}

/// Repeats the prompt of `step` with the reason on top and remembers the
/// new prompt (group input must reply to it).
async fn repeat_prompt<S: Storage>(
    ctx: &Ctx<S>,
    place: &Place<'_>,
    current: &ActiveDialog,
    step: AddStep,
    draft: &AddDraft,
    lang: Lang,
    reason: &str,
) -> Result<(), AppError> {
    let (prompt, markup) = step_prompt(lang, step, place.is_group());
    let text = Html::text(reason).line(prompt);
    let sent = place.show(ctx, &text, markup).await?;
    store_next_step(ctx, current, Dialog::Add(step, draft.clone()), sent).await
}

/// Stores the next state with its prompt. A dialog replaced or cancelled
/// meanwhile is left alone: the newer state wins.
async fn store_next_step<S: Storage>(
    ctx: &Ctx<S>,
    current: &ActiveDialog,
    next: Dialog,
    prompt: MessageId,
) -> Result<(), AppError> {
    let deps = &ctx.deps;
    let mut tx = deps.db.begin().await.map_err(AppError::from_storage)?;
    match dialog::advance(
        &mut tx,
        current,
        next,
        Some(prompt),
        deps.dialog_ttl,
        deps.clock.now_utc(),
    )
    .await
    {
        Ok(_) => {}
        Err(DialogError::Gone) => {
            tracing::debug!(event = "add_dialog_gone");
            return Ok(());
        }
        Err(error) => return Err(AppError::from_dialog(error)),
    }
    Transaction::commit(tx)
        .await
        .map_err(AppError::from_storage)?;
    Ok(())
}

/// `v1:add:save` / `v1:add:dup`: saves the draft, consuming the dialog in
/// the same transaction so that only one press saves.
async fn confirm_record<S: Storage>(
    ctx: &Ctx<S>,
    press: &Press<'_>,
    active: ActiveDialog,
    policy: DuplicatePolicy,
) -> Result<(), AppError> {
    let Dialog::Add(AddStep::Confirm, draft) = &active.dialog else {
        return Err(AppError::User(UserError::StaleButton));
    };
    let draft = draft.clone();
    let lang = ctx.lang().await;
    let chat = press.chat.0;
    let record = build_checked_record(&draft, ctx, chat).await?;
    let place = Place::Edit(press);
    if policy == DuplicatePolicy::Warn {
        let found = ctx
            .deps
            .birthdays
            .find_duplicates(chat, &record.name, record.date.day_month())
            .await?;
        if !found.is_empty() {
            // Appeared since the card was shown: warn, keep the dialog.
            let text = duplicate_text(lang, Some(&record), &found);
            place
                .show(ctx, &text, Markup::Keyboard(card_keyboard(lang, true)))
                .await?;
            tracing::debug!(event = "add_duplicate_warning", from = "wizard");
            return Ok(());
        }
    }
    let now = ctx.deps.clock.now_utc();
    let presser = press.presser();
    let target = ChatTarget {
        chat_id: chat,
        kind: press.kind.into(),
        language_code: presser.language_code.as_deref(),
    };
    // Nothing written means the dialog stays at Confirm: it is consumed in
    // the insert's transaction.
    let outcome = ctx
        .deps
        .birthdays
        .add_confirmed(&target, press.presser_id(), &record, policy, &active, now)
        .await;
    match outcome {
        Ok(AddOutcome::Added(added)) => {
            tracing::debug!(event = "add_saved", from = "wizard");
            let (text, keyboard) = saved_card(lang, &added);
            callbacks::show_screen(ctx, press, &text, keyboard).await
        }
        Ok(AddOutcome::ProbableDuplicates(found)) => {
            // Lost a race with another add: the dialog is still at Confirm.
            let text = duplicate_text(lang, Some(&record), &found);
            place
                .show(ctx, &text, Markup::Keyboard(card_keyboard(lang, true)))
                .await?;
            tracing::debug!(event = "add_duplicate_warning", from = "wizard_race");
            Ok(())
        }
        Err(AppError::User(UserError::DialogExpired)) => {
            // Another press consumed it first.
            tracing::debug!(event = "callback_rejected", reason = "dialog_consumed");
            ctx.refuse(Key::ButtonExpired, &[]).await;
            Ok(())
        }
        Err(AppError::User(error)) => match user_error_text(lang, error) {
            Some(text) => {
                let keyboard = InlineKeyboard::new().row([InlineButton::new(
                    i18n::t(lang, Key::MenuTitle, &[]),
                    CallbackData::Menu,
                )]);
                callbacks::show_screen(ctx, press, &Html::text(&text), keyboard).await
            }
            None => Err(AppError::User(error)),
        },
        Err(error) => Err(error),
    }
}

/// Starts (or restores) the dialog at the confirmation step without a
/// prompt, creating the chat row first because `dialogs` references it.
async fn start_confirmation<S: Storage>(
    ctx: &Ctx<S>,
    target: &ChatTarget<'_>,
    key: dialog::DialogKey,
    draft: AddDraft,
) -> Result<ActiveDialog, AppError> {
    let deps = &ctx.deps;
    let now = deps.clock.now_utc();
    let mut tx = deps.db.begin().await.map_err(AppError::from_storage)?;
    tx.ensure_chat(
        target.chat_id,
        target.kind,
        target.language_code,
        &deps.chat_defaults,
        now,
    )
    .await
    .map_err(AppError::from_storage)?;
    let active = dialog::start(
        &mut tx,
        key,
        Dialog::Add(AddStep::Confirm, draft),
        deps.dialog_ttl,
        now,
    )
    .await
    .map_err(AppError::from_dialog)?;
    Transaction::commit(tx)
        .await
        .map_err(AppError::from_storage)?;
    Ok(active)
}

/// Remembers the message with the confirmation buttons; a dialog replaced
/// meanwhile is left alone.
async fn store_prompt<S: Storage>(
    ctx: &Ctx<S>,
    active: &mut ActiveDialog,
    sent: MessageId,
) -> Result<(), AppError> {
    let mut tx = ctx.deps.db.begin().await.map_err(AppError::from_storage)?;
    match dialog::set_prompt(&mut tx, active, sent, ctx.deps.clock.now_utc()).await {
        Ok(()) => {}
        Err(DialogError::Gone) => {
            tracing::debug!(event = "add_dialog_gone");
            return Ok(());
        }
        Err(error) => return Err(AppError::from_dialog(error)),
    }
    Transaction::commit(tx)
        .await
        .map_err(AppError::from_storage)?;
    Ok(())
}

/// Telegram user id of an actor for `birthdays.created_by`; an anonymous
/// admin has none.
fn actor_user_id(actor: &Actor) -> Option<i64> {
    match actor {
        Actor::User(user) => i64::try_from(user.0).ok(),
        Actor::AnonymousAdmin | Actor::ForeignChannel | Actor::Unknown => None,
    }
}

/// Wizard draft of a parsed record.
fn draft_from_record(record: &NewRecord) -> AddDraft {
    let day_month = record.date.day_month();
    AddDraft {
        name: Some(record.name.as_str().to_owned()),
        day: Some(day_month.day()),
        month: Some(day_month.month()),
        year: record.date.year().map(i32::from),
        username: record.username.as_ref().map(|u| u.as_str().to_owned()),
    }
}

/// Day and month of a draft, if both are set and form a valid date.
fn draft_day_month(draft: &AddDraft) -> Option<DayMonth> {
    let (day, month) = (draft.day?, draft.month?);
    DayMonth::new(u32::from(day), u32::from(month)).ok()
}

/// The record of a complete draft, validated again with the current year.
/// An invalid draft at the confirmation step is an internal error.
async fn build_checked_record<S: Storage>(
    draft: &AddDraft,
    ctx: &Ctx<S>,
    chat_id: i64,
) -> Result<NewRecord, AppError> {
    let current_year = ctx
        .deps
        .birthdays
        .local_today(chat_id, ctx.deps.clock.now_utc())
        .await?
        .year();
    build_record(draft, current_year)
        .ok_or_else(|| AppError::Internal(InternalError::message("flows.add.incomplete_draft")))
}

/// Validates a complete draft; `None` if a field is missing or invalid.
fn build_record(draft: &AddDraft, current_year: i32) -> Option<NewRecord> {
    let name = PersonName::parse(draft.name.as_deref()?).ok()?;
    let year = match draft.year {
        Some(year) => Some(u32::try_from(year).ok()?),
        None => None,
    };
    let date = BirthDate::new(draft_day_month(draft)?, year, current_year).ok()?;
    let username = match draft.username.as_deref() {
        Some(username) => Some(Username::parse(username).ok()?),
        None => None,
    };
    Some(NewRecord {
        name,
        date,
        username,
        notes: None,
    })
}

/// Where the flow answers.
enum Place<'a> {
    /// A new message in the chat of `message`; in a group as a reply to it.
    Reply {
        /// Chat of the message.
        chat: ChatId,
        /// Its kind.
        kind: ChatKind,
        /// The message.
        message: MessageId,
    },
    /// In place of the message with the pressed button.
    Edit(&'a Press<'a>),
}

/// Markup of a flow message.
enum Markup {
    /// Selective `ForceReply` (mandatory wizard steps in a group).
    ForceReply,
    /// Inline keyboard.
    Keyboard(InlineKeyboard),
}

impl<'a> Place<'a> {
    fn reply_to(message: &Message) -> Place<'a> {
        Place::Reply {
            chat: message.chat.id,
            kind: chat_kind(&message.chat),
            message: message.id,
        }
    }

    const fn is_group(&self) -> bool {
        let kind = match self {
            Self::Reply { kind, .. } => *kind,
            Self::Edit(press) => press.kind,
        };
        is_group_kind(kind)
    }

    /// Sends or edits the flow message; returns the message id.
    async fn send<S: Storage>(
        &self,
        ctx: &Ctx<S>,
        text: &Html,
        keyboard: Option<InlineKeyboard>,
    ) -> Result<MessageId, AppError> {
        let markup = Markup::Keyboard(keyboard.unwrap_or_default());
        self.show(ctx, text, markup).await
    }

    /// Shows `text` with `markup`. An edit cannot set `ForceReply`, so a
    /// pressed message is then answered with a new one.
    async fn show<S: Storage>(
        &self,
        ctx: &Ctx<S>,
        text: &Html,
        markup: Markup,
    ) -> Result<MessageId, AppError> {
        let telegram = &ctx.deps.telegram;
        let (chat, reply_to) = match self {
            Self::Reply {
                chat,
                kind,
                message,
            } => (*chat, is_group_kind(*kind).then_some(*message)),
            Self::Edit(press) => {
                if let (Some(message), Markup::Keyboard(keyboard)) = (press.message, &markup) {
                    match telegram
                        .edit_text(press.chat, message, text, Some(keyboard.clone()))
                        .await
                    {
                        Ok(()) => return Ok(message),
                        Err(error) if error.code() == codes::MESSAGE_NOT_MODIFIED => {
                            return Ok(message)
                        }
                        Err(error) if error.code() == codes::MESSAGE_CANT_BE_EDITED => {
                            tracing::debug!(event = "screen_resent", error_code = error.code());
                        }
                        Err(error) => return Err(AppError::internal("flows.add.edit", error)),
                    }
                }
                (press.chat, None)
            }
        };
        let options = match markup {
            Markup::ForceReply => SendOptions::new().force_reply(),
            Markup::Keyboard(keyboard) => SendOptions::new().keyboard(keyboard),
        };
        let options = match reply_to {
            Some(message) => options.reply_to(message),
            None => options,
        };
        telegram
            .send_text(chat, text, options)
            .await
            .map_err(|error| AppError::internal("flows.add.send", error))
    }
}

/// Inline button with the text of `key` in `lang`.
fn make_button(lang: Lang, key: Key, data: CallbackData) -> InlineButton {
    InlineButton::new(i18n::t(lang, key, &[]), data)
}

/// Prompt of a text step. Telegram allows one markup kind per message, so
/// in a group mandatory steps use a selective `ForceReply` and optional
/// steps an inline «Skip» «Cancel» keyboard that asks for a reply.
fn step_prompt(lang: Lang, step: AddStep, is_group: bool) -> (Html, Markup) {
    let key = match step {
        AddStep::Name => Key::AddPromptName,
        AddStep::Date => Key::AddPromptDate,
        AddStep::Year => Key::AddPromptYear,
        AddStep::Username => Key::AddPromptUsername,
        // Not a text step; never prompted.
        AddStep::Confirm => Key::AddConfirmTitle,
    };
    let mut text = Html::text(&i18n::t(lang, key, &[]));
    let cancel = make_button(lang, Key::ButtonCancel, CallbackData::Cancel);
    let markup = if step.is_optional() {
        if is_group {
            text = text.line(Html::text(&i18n::t(lang, Key::AddReplyHint, &[])));
        }
        Markup::Keyboard(InlineKeyboard::new().row([
            make_button(lang, Key::AddButtonSkip, CallbackData::AddSkip),
            cancel,
        ]))
    } else if is_group {
        Markup::ForceReply
    } else {
        Markup::Keyboard(InlineKeyboard::new().row([cancel]))
    };
    (text, markup)
}

/// Keyboard of the wizard card: «Save» (or «Add anyway» for a probable
/// duplicate), «Edit», «Cancel».
fn card_keyboard(lang: Lang, has_duplicate: bool) -> InlineKeyboard {
    let first = if has_duplicate {
        make_button(lang, Key::AddButtonDuplicate, CallbackData::AddDuplicate)
    } else {
        make_button(lang, Key::AddButtonSave, CallbackData::AddSave)
    };
    InlineKeyboard::new().row([first]).row([
        make_button(lang, Key::AddButtonEdit, CallbackData::Add),
        make_button(lang, Key::ButtonCancel, CallbackData::Cancel),
    ])
}

/// Keyboard of the duplicate warning of `/add`.
fn duplicate_keyboard(lang: Lang) -> InlineKeyboard {
    InlineKeyboard::new().row([
        make_button(lang, Key::AddButtonDuplicate, CallbackData::AddDuplicate),
        make_button(lang, Key::ButtonCancel, CallbackData::Cancel),
    ])
}

/// «Уже есть: …»: the new record and at most [`DUPLICATES_SHOWN`] existing
/// ones.
fn duplicate_text(lang: Lang, record: Option<&NewRecord>, found: &[Birthday]) -> Html {
    let mut text = Html::new();
    if let Some(record) = record {
        text = text
            .and(Html::text(&i18n::t(lang, Key::AddConfirmTitle, &[])))
            .line(record_line(record))
            .line(Html::new());
    }
    text = text.and(Html::text(&i18n::t(lang, Key::AddDuplicateTitle, &[])));
    for existing in found.iter().take(DUPLICATES_SHOWN) {
        text = text.line(stored_line(existing));
    }
    text
}

/// The "Saved" card, with the auto-enable line when this record switched
/// reminders on.
fn saved_card(lang: Lang, added: &Added) -> (Html, InlineKeyboard) {
    let mut text = Html::bold(&i18n::t(lang, Key::AddSaved, &[])).line(stored_line(&added.record));
    if let Some(enabled) = added.auto_enabled {
        text = text.line(Html::text(&auto_enabled_text(lang, enabled)));
    }
    let keyboard = InlineKeyboard::new().row([make_button(
        lang,
        Key::AddButtonEdit,
        CallbackData::Card {
            id: added.record.id,
            page: 0,
        },
    )]);
    (text, keyboard)
}

/// `Имя, ДД.ММ[.ГГГГ][, @username]` of a record about to be saved.
fn record_line(record: &NewRecord) -> Html {
    let day_month = record.date.day_month();
    format_record_line(
        record.name.as_str(),
        Some((day_month.day(), day_month.month())),
        record.date.year(),
        record.username.as_ref(),
    )
}

/// The same line for a stored record (long v1 names are shortened).
fn stored_line(record: &Birthday) -> Html {
    let date = record.day.zip(record.month);
    format_record_line(
        &record.name.truncated(NAME_MAX_GRAPHEMES),
        date,
        record.year,
        record.username.as_ref(),
    )
}

/// `Имя, ДД.ММ[.ГГГГ][, @username]` with the name in bold.
fn format_record_line(
    name: &str,
    date: Option<(u8, u8)>,
    year: Option<u16>,
    username: Option<&Username>,
) -> Html {
    let mut line = Html::bold(name);
    if let Some((day, month)) = date {
        let date_text = match year {
            Some(year) => format!(", {day:02}.{month:02}.{year}"),
            None => format!(", {day:02}.{month:02}"),
        };
        line = line.and(Html::text(&date_text));
    }
    if let Some(username) = username {
        // `<code>` keeps Telegram from pinging the person in the record.
        line = line
            .and(Html::text(", "))
            .and(Html::code(&username.mention()));
    }
    line
}

fn name_error_text(lang: Lang, error: NameError) -> String {
    let t = |key: Key| i18n::t(lang, key, &[]);
    match error {
        NameError::Empty => t(Key::NameEmpty),
        NameError::TooLong => i18n::t(
            lang,
            Key::NameTooLong,
            &[("max", &NAME_MAX_GRAPHEMES.to_string())],
        ),
        NameError::LineBreak => t(Key::NameLineBreak),
        NameError::ControlChar => t(Key::NameControlChar),
        NameError::Forbidden(forbidden) => {
            let symbol = match forbidden {
                ForbiddenChar::Slash => "/",
                ForbiddenChar::At => "@",
                ForbiddenChar::Underscore => "_",
            };
            i18n::t(lang, Key::NameForbiddenChar, &[("char", symbol)])
        }
        NameError::Url => t(Key::NameUrl),
        NameError::Charset => t(Key::NameCharset),
        NameError::TooComplex => t(Key::NameTooComplex),
    }
}

fn date_error_text(lang: Lang, error: DateError) -> String {
    let t = |key: Key| i18n::t(lang, key, &[]);
    match error {
        DateError::Empty => t(Key::DateEmpty),
        DateError::NonAsciiDigit => t(Key::DateNonAsciiDigit),
        DateError::BadFormat => t(Key::DateBadFormat),
        DateError::MonthOutOfRange { month } => i18n::t(
            lang,
            Key::DateMonthOutOfRange,
            &[("month", &month.to_string())],
        ),
        DateError::DayOutOfRange { day, month } => match month_prepositional_key(month) {
            Some(month_key) => i18n::t(
                lang,
                Key::DateDayOutOfRange,
                &[("day", &day.to_string()), ("month_in", &t(month_key))],
            ),
            None => t(Key::DateBadFormat),
        },
        DateError::YearTooEarly { .. } => i18n::t(
            lang,
            Key::DateYearTooEarly,
            &[("min", &YEAR_MIN.to_string())],
        ),
        DateError::YearInFuture { year } => {
            i18n::t(lang, Key::DateYearInFuture, &[("year", &year.to_string())])
        }
        DateError::NotLeapYear { year } => {
            i18n::t(lang, Key::DateNotLeapYear, &[("year", &year.to_string())])
        }
    }
}

/// Month name in the form used after «В …» (prepositional in Russian).
const fn month_prepositional_key(month: u32) -> Option<Key> {
    Some(match month {
        1 => Key::MonthInJan,
        2 => Key::MonthInFeb,
        3 => Key::MonthInMar,
        4 => Key::MonthInApr,
        5 => Key::MonthInMay,
        6 => Key::MonthInJun,
        7 => Key::MonthInJul,
        8 => Key::MonthInAug,
        9 => Key::MonthInSep,
        10 => Key::MonthInOct,
        11 => Key::MonthInNov,
        12 => Key::MonthInDec,
        _ => return None,
    })
}

fn username_error_text(lang: Lang, error: UsernameError) -> String {
    match error {
        UsernameError::Empty => i18n::t(lang, Key::UsernameEmpty, &[]),
        UsernameError::Charset => i18n::t(lang, Key::UsernameCharset, &[]),
        UsernameError::TooShort => i18n::t(
            lang,
            Key::UsernameTooShort,
            &[("min", &USERNAME_MIN_LEN.to_string())],
        ),
        UsernameError::TooLong => i18n::t(
            lang,
            Key::UsernameTooLong,
            &[("max", &USERNAME_MAX_LEN.to_string())],
        ),
    }
}

/// Whether a chat of `kind` is a group or a supergroup.
const fn is_group_kind(kind: ChatKind) -> bool {
    matches!(kind, ChatKind::Group | ChatKind::Supergroup)
}
#[cfg(test)]
mod tests {
    use chrono::{NaiveDate, TimeZone, Utc};
    use teloxide::types::{ChatId, Update, UpdateKind, UserId};

    use super::*;
    use crate::auth::actor::{actor_from_message, callback_chat};
    use crate::auth::{Action, AuthRequest};
    use crate::dialog::{DialogKey, InputContext, InputDecision, Lookup};
    use crate::domain::Limits;
    use crate::handlers::guard;
    use crate::handlers::testkit::*;
    use crate::logging::LogFormat;
    use crate::services::birthdays::BirthdayService;
    use crate::storage::chats::ChatDefaults;
    use crate::telegram::fake::SentMessage;
    use crate::telegram::{api::Markup as SentMarkup, MemberStatus};

    const GROUP: i64 = -100_900;
    const ADMIN: u64 = 3_001;
    const ADMIN2: u64 = 3_002;
    const MEMBER: u64 = 3_003;
    const OWNER: u64 = 5_151;

    async fn harness() -> Harness {
        let h = Harness::new().await;
        for (user, status) in [
            (ADMIN, MemberStatus::Administrator),
            (ADMIN2, MemberStatus::Administrator),
            (MEMBER, MemberStatus::Member),
        ] {
            h.fake
                .set_member_status(ChatId(GROUP), UserId(user), status);
        }
        h
    }

    fn message_of(update: &Update) -> Message {
        let UpdateKind::Message(message) = update.kind.clone() else {
            panic!("not a message update");
        };
        message
    }

    /// `/add …` as the command router calls it.
    async fn command(h: &Harness, update: Update) {
        let message = message_of(&update);
        let text = message.text().unwrap_or_default().to_owned();
        let args = text
            .strip_prefix("/add")
            .unwrap()
            .trim_start_matches(' ')
            .to_owned();
        guard(&update, &h.deps, |ctx| async move {
            let actor = actor_from_message(&message);
            handle_command(&ctx, &message, &actor, &args).await
        })
        .await
        .unwrap();
    }

    /// Dialog input as `messages::handle` routes it; returns the decision.
    async fn input(h: &Harness, update: Update) -> InputDecision {
        input_with(h, update, None).await
    }

    async fn input_with(h: &Harness, update: Update, other: Option<()>) -> InputDecision {
        let message = message_of(&update);
        let actor = actor_from_message(&message);
        let key = dialog_key(message.chat.id, &actor).unwrap();
        let lookup = h.dialog(key).await;
        let context = InputContext {
            private_chat: matches!(chat_kind(&message.chat), ChatKind::Private),
            reply_to_message_id: message.reply_to_message().map(|m| m.id),
        };
        let decision = dialog::classify_input(&lookup, context);
        if decision == InputDecision::Accept {
            let active = lookup.into_active().unwrap();
            guard(&update, &h.deps, |ctx| async move {
                let content = match other {
                    Some(()) => Content::Other,
                    None => Content::of(&message),
                };
                let input = DialogInput {
                    dialog: active,
                    message: &message,
                    content,
                    actor,
                };
                handle_input(&ctx, input).await
            })
            .await
            .unwrap();
        }
        decision
    }

    /// A button press as the router delivers it.
    async fn press(h: &Harness, update: Update) {
        let UpdateKind::CallbackQuery(query) = update.kind.clone() else {
            panic!("not a callback");
        };
        guard(&update, &h.deps, |ctx| async move {
            let data = CallbackData::decode(query.data.as_deref().unwrap()).unwrap();
            let (chat, kind) = callback_chat(&query).unwrap();
            let press = Press::new(&query, chat, kind);
            let request = AuthRequest {
                chat_id: chat,
                kind,
                actor: press.actor,
                action: Action::Mutate,
                is_maintainer: false,
            };
            let decision = ctx.authorize(&request).await;
            if !decision.is_allowed() {
                ctx.refuse_decision(decision).await;
                return Ok(());
            }
            let dialog = match callbacks::confirmation_request(&data) {
                Some(request) => {
                    match callbacks::resolve_confirmation(&ctx, &press, &request).await? {
                        Some(dialog) => Some(dialog),
                        None => return Ok(()),
                    }
                }
                None => None,
            };
            let checked = Checked {
                record: None,
                dialog,
            };
            handle_button(&ctx, &press, data, checked).await
        })
        .await
        .unwrap();
    }

    fn private_chat() -> serde_json::Value {
        private(OWNER)
    }

    async fn birthdays(h: &Harness, chat: i64) -> Vec<Birthday> {
        h.deps
            .birthdays
            .list_page(chat, 0, h.now())
            .await
            .unwrap()
            .records
    }

    fn last(h: &Harness, chat: i64) -> SentMessage {
        h.fake.sent_to(ChatId(chat)).last().cloned().unwrap()
    }

    fn keyboard_data(message: &SentMessage) -> Vec<String> {
        match &message.options.markup {
            SentMarkup::Inline(keyboard) => keyboard.buttons().map(|b| b.data().encode()).collect(),
            SentMarkup::None | SentMarkup::ForceReply => Vec::new(),
        }
    }

    fn t(key: Key) -> String {
        i18n::t(Lang::Ru, key, &[])
    }

    async fn step(h: &Harness, key: DialogKey) -> Option<AddStep> {
        match h.dialog(key).await {
            Lookup::Active(active) => match active.dialog {
                Dialog::Add(step, _) => Some(step),
                _ => None,
            },
            Lookup::None | Lookup::Expired(_) => None,
        }
    }

    fn owner_key() -> DialogKey {
        DialogKey::user(OWNER as i64, OWNER as i64)
    }

    // --- one line -------------------------------------------------

    #[tokio::test]
    async fn line_is_one_message_and_one_saved_card() {
        let h = harness().await;
        command(
            &h,
            message(1, private_chat(), user(OWNER), "/add Анна-Мария, 01.01"),
        )
        .await;
        let records = birthdays(&h, OWNER as i64).await;
        assert_eq!(records.len(), 1);
        let sent = h.fake.sent_to(ChatId(OWNER as i64));
        assert_eq!(sent.len(), 1, "one card in answer to one message");
        assert!(
            sent[0].text.starts_with(&t(Key::AddSaved)),
            "{}",
            sent[0].text
        );
        assert!(
            sent[0].text.contains("Анна-Мария, 01.01"),
            "{}",
            sent[0].text
        );
        let card = CallbackData::Card {
            id: records[0].id,
            page: 0,
        };
        assert_eq!(keyboard_data(&sent[0]), vec![card.encode()]);
        assert_eq!(h.count("change_log").await, 1);
        assert_eq!(h.count("dialogs").await, 0);
    }

    #[tokio::test]
    async fn line_table_accepts_valid_lines() {
        let h = harness().await;
        let lines = [
            ("Анна-Мария, 01.01", "Анна-Мария", 1, 1, None, None),
            (
                "Иван Иванович Петров, 1.1",
                "Иван Иванович Петров",
                1,
                1,
                None,
                None,
            ),
            ("O'Brien;01-01", "O'Brien", 1, 1, None, None),
            (
                "  Мама ❤️ ;  15/03/1990 ; @ivan_petrov",
                "Мама ❤️",
                15,
                3,
                Some(1990),
                Some("ivan_petrov"),
            ),
            ("Саша 2, 29.02", "Саша 2", 29, 2, None, None),
        ];
        for (id, (line, name, day, month, year, username)) in (1..).zip(lines) {
            let text = format!("/add {line}");
            command(&h, message(id, private_chat(), user(OWNER), &text)).await;
            let records = birthdays(&h, OWNER as i64).await;
            let record = records
                .iter()
                .find(|r| r.name.as_str() == name)
                .unwrap_or_else(|| panic!("{line} was not saved"));
            assert_eq!(
                (record.day, record.month),
                (Some(day), Some(month)),
                "{line}"
            );
            assert_eq!(record.year, year, "{line}");
            assert_eq!(
                record.username.as_ref().map(Username::as_str),
                username,
                "{line}"
            );
        }
        assert_eq!(birthdays(&h, OWNER as i64).await.len(), 5);
    }

    #[tokio::test]
    async fn line_rejects_with_concrete_reason_and_writes_nothing() {
        let h = harness().await;
        let cases = [
            ("Иван, 31.02", "В феврале нет 31 числа".to_owned()),
            ("Иван, 31.04", "В апреле нет 31 числа".to_owned()),
            (
                "Иван, 12-25",
                "Месяц 25 не существует. Формат: ДД.ММ".to_owned(),
            ),
            ("Иван, ٠١-٠١", t(Key::DateNonAsciiDigit)),
            ("Иван", t(Key::InputMissingSeparator)),
            ("Иван, 01.01, @ivan_petrov, x", t(Key::InputTooManyFields)),
            (
                "http://x.y, 01.01",
                t(Key::NameForbiddenChar).replace("{char}", "/"),
            ),
            (
                "a_b, 01.01",
                t(Key::NameForbiddenChar).replace("{char}", "_"),
            ),
            ("пример.рф, 01.01", t(Key::NameUrl)),
            (
                "Иван, 01.01, @abc",
                t(Key::UsernameTooShort).replace("{min}", "5"),
            ),
            (
                "Иван, 01.01.2027",
                t(Key::DateYearInFuture).replace("{year}", "2027"),
            ),
            (
                "Иван, 29.02.2023",
                t(Key::DateNotLeapYear).replace("{year}", "2023"),
            ),
        ];
        for (id, (line, expected)) in (1..).zip(cases) {
            let text = format!("/add {line}");
            command(&h, message(id, private_chat(), user(OWNER), &text)).await;
            assert_eq!(last(&h, OWNER as i64).text, expected, "{line}");
        }
        assert_eq!(h.count("birthdays").await, 0);
        // A rejected line creates no chat row.
        assert_eq!(h.count("chats").await, 0);
        assert_eq!(h.count("change_log").await, 0);
    }

    #[tokio::test]
    async fn group_card_replies_to_the_command() {
        let h = harness().await;
        command(
            &h,
            message(7, group(GROUP), user(ADMIN), "/add Иван Иванов, 15.03"),
        )
        .await;
        let card = last(&h, GROUP);
        assert_eq!(card.options.reply_to, Some(MessageId(107)));
        assert_eq!(birthdays(&h, GROUP).await[0].created_by, Some(ADMIN as i64));
    }

    #[tokio::test]
    async fn line_limit_reached_is_explained_and_nothing_saved() {
        let mut h = harness().await;
        let limits = Limits {
            max_birthdays_per_chat: 1,
            ..Limits::default()
        };
        h.deps.birthdays = BirthdayService::new(h.deps.db.clone(), limits, ChatDefaults::default());
        command(
            &h,
            message(1, private_chat(), user(OWNER), "/add Иван, 01.01"),
        )
        .await;
        command(
            &h,
            message(2, private_chat(), user(OWNER), "/add Пётр, 02.02"),
        )
        .await;
        assert_eq!(birthdays(&h, OWNER as i64).await.len(), 1);
        assert_eq!(
            last(&h, OWNER as i64).text,
            i18n::t(Lang::Ru, Key::AddLimitReached, &[("limit", "1")])
        );
    }

    #[tokio::test]
    async fn wizard_limit_reached_keeps_dialog() {
        let mut h = harness().await;
        let limits = Limits {
            max_birthdays_per_chat: 1,
            ..Limits::default()
        };
        h.deps.birthdays = BirthdayService::new(h.deps.db.clone(), limits, ChatDefaults::default());
        command(
            &h,
            message(1, private_chat(), user(OWNER), "/add Иван, 01.01"),
        )
        .await;
        command(&h, message(2, private_chat(), user(OWNER), "/add")).await;
        input(&h, message(3, private_chat(), user(OWNER), "Пётр")).await;
        input(&h, message(4, private_chat(), user(OWNER), "02.02.1990")).await;
        input(&h, message(5, private_chat(), user(OWNER), "@petr_petrov")).await;
        assert_eq!(step(&h, owner_key()).await, Some(AddStep::Confirm));
        press(&h, callback(6, private_chat(), OWNER, "v1:add:save")).await;
        // The quota refusal rolls the consumption back: the draft is kept.
        assert_eq!(birthdays(&h, OWNER as i64).await.len(), 1);
        assert_eq!(step(&h, owner_key()).await, Some(AddStep::Confirm));
        let refusal = h.fake.edits().last().cloned().unwrap();
        assert!(
            refusal
                .text
                .contains(&i18n::t(Lang::Ru, Key::AddLimitReached, &[("limit", "1")])),
            "{}",
            refusal.text
        );
        // With room again, «Save» works once; a second press is stale.
        h.deps.birthdays = BirthdayService::new(
            h.deps.db.clone(),
            Limits::default(),
            ChatDefaults::default(),
        );
        press(&h, callback(7, private_chat(), OWNER, "v1:add:save")).await;
        press(&h, callback(8, private_chat(), OWNER, "v1:add:save")).await;
        assert_eq!(birthdays(&h, OWNER as i64).await.len(), 2);
        assert_eq!(h.dialog(owner_key()).await, Lookup::None);
    }

    #[tokio::test]
    async fn saved_card_does_not_mention_username() {
        let h = harness().await;
        command(
            &h,
            message(
                1,
                private_chat(),
                user(OWNER),
                "/add Иван Петров, 15.03.1990, @ivan_petrov",
            ),
        )
        .await;
        let saved = last(&h, OWNER as i64);
        assert!(
            saved.html.contains("<code>@ivan_petrov</code>"),
            "{}",
            saved.html
        );
        command(
            &h,
            message(
                2,
                private_chat(),
                user(OWNER),
                "/add Иван Петров, 15.03, @ivan_petrov",
            ),
        )
        .await;
        let warning = last(&h, OWNER as i64);
        assert!(warning.text.contains(&t(Key::AddDuplicateTitle)));
        assert_eq!(
            warning.html.matches("<code>@ivan_petrov</code>").count(),
            warning.html.matches("@ivan_petrov").count(),
            "{}",
            warning.html
        );
        assert!(warning.html.contains("<code>@ivan_petrov</code>"));
    }

    // --- auto-enable ----------------------------------------------

    #[tokio::test]
    async fn first_record_enables_reminders_after_slot() {
        let h = harness().await;
        // 12:00 UTC = 15:00 Europe/Moscow: today's 10:00 slot has passed.
        command(
            &h,
            message(1, private_chat(), user(OWNER), "/add Иван, 01.01"),
        )
        .await;
        let chat = h.chat_row(OWNER as i64).await.unwrap();
        assert_eq!(chat.notifications_enabled, Some(true));
        assert_eq!(
            chat.last_processed_date,
            NaiveDate::from_ymd_opt(2026, 1, 1)
        );
        let card = last(&h, OWNER as i64).text;
        assert!(
            card.ends_with(
                "Напоминания включены, время 10:00 (Europe/Moscow). Изменить: Настройки"
            ),
            "{card}"
        );
        // One operation, one journal row, no separate `notifications` row.
        assert_eq!(h.count("change_log").await, 1);
        command(
            &h,
            message(2, private_chat(), user(OWNER), "/add Пётр, 02.02"),
        )
        .await;
        assert!(!last(&h, OWNER as i64).text.contains("Напоминания"));
    }

    #[tokio::test]
    async fn first_record_before_slot_keeps_today_slot() {
        let h = harness().await;
        // 05:00 UTC = 08:00 Europe/Moscow: today's slot is still ahead.
        h.clock
            .set_utc(Utc.with_ymd_and_hms(2026, 1, 1, 5, 0, 0).unwrap());
        command(
            &h,
            message(1, private_chat(), user(OWNER), "/add Иван, 01.01"),
        )
        .await;
        let chat = h.chat_row(OWNER as i64).await.unwrap();
        assert_eq!(chat.notifications_enabled, Some(true));
        assert_eq!(
            chat.last_processed_date,
            NaiveDate::from_ymd_opt(2025, 12, 31)
        );
    }

    #[tokio::test]
    async fn explicit_flag_is_never_changed_by_add() {
        for enabled in [false, true] {
            let h = harness().await;
            h.ensure_chat(OWNER as i64).await;
            {
                let mut tx = h.deps.db.begin().await.unwrap();
                tx.set_chat_notifications_enabled(OWNER as i64, enabled, h.now())
                    .await
                    .unwrap();
                tx.commit().await.unwrap();
            }
            let before = h.chat_row(OWNER as i64).await.unwrap().last_processed_date;
            command(
                &h,
                message(1, private_chat(), user(OWNER), "/add Иван, 01.01"),
            )
            .await;
            command(&h, message(2, private_chat(), user(OWNER), "/add")).await;
            input(&h, message(3, private_chat(), user(OWNER), "Пётр")).await;
            input(&h, message(4, private_chat(), user(OWNER), "02.02.1990")).await;
            input(&h, message(5, private_chat(), user(OWNER), "@petr_petrov")).await;
            press(&h, callback(6, private_chat(), OWNER, "v1:add:save")).await;
            assert_eq!(birthdays(&h, OWNER as i64).await.len(), 2);
            let chat = h.chat_row(OWNER as i64).await.unwrap();
            assert_eq!(chat.notifications_enabled, Some(enabled));
            assert_eq!(chat.last_processed_date, before);
            assert!(h
                .fake
                .sent_to(ChatId(OWNER as i64))
                .iter()
                .all(|m| !m.text.contains("Напоминания")));
            assert!(h
                .fake
                .edits()
                .iter()
                .all(|m| !m.text.contains("Напоминания")));
        }
    }

    // --- wizard ---------------------------------------------------

    #[tokio::test]
    async fn full_wizard_saves_exactly_one_record() {
        let h = harness().await;
        command(&h, message(1, private_chat(), user(OWNER), "/add")).await;
        assert_eq!(last(&h, OWNER as i64).text, t(Key::AddPromptName));
        assert_eq!(step(&h, owner_key()).await, Some(AddStep::Name));
        input(&h, message(2, private_chat(), user(OWNER), "Иван Петров")).await;
        assert_eq!(last(&h, OWNER as i64).text, t(Key::AddPromptDate));
        assert_eq!(keyboard_data(&last(&h, OWNER as i64)), vec!["v1:cancel"]);
        input(&h, message(3, private_chat(), user(OWNER), "15.03")).await;
        assert_eq!(step(&h, owner_key()).await, Some(AddStep::Year));
        assert_eq!(
            keyboard_data(&last(&h, OWNER as i64)),
            vec!["v1:add:skip", "v1:cancel"]
        );
        input(&h, message(4, private_chat(), user(OWNER), "1990")).await;
        assert_eq!(step(&h, owner_key()).await, Some(AddStep::Username));
        input(&h, message(5, private_chat(), user(OWNER), "@ivan_petrov")).await;
        assert_eq!(step(&h, owner_key()).await, Some(AddStep::Confirm));
        let card = last(&h, OWNER as i64);
        assert_eq!(
            card.text,
            format!(
                "{}\nИван Петров, 15.03.1990, @ivan_petrov",
                t(Key::AddConfirmTitle)
            )
        );
        assert_eq!(
            keyboard_data(&card),
            vec!["v1:add:save", "v1:add", "v1:cancel"]
        );
        // Text is not a confirmation: only the button saves.
        assert_eq!(h.count("birthdays").await, 0);
        press(&h, callback(6, private_chat(), OWNER, "v1:add:save")).await;
        let records = birthdays(&h, OWNER as i64).await;
        assert_eq!(records.len(), 1);
        let record = &records[0];
        assert_eq!(record.name.as_str(), "Иван Петров");
        assert_eq!(
            (record.day, record.month, record.year),
            (Some(15), Some(3), Some(1990))
        );
        assert_eq!(
            record.username.as_ref().map(Username::as_str),
            Some("ivan_petrov")
        );
        assert_eq!(record.created_by, Some(OWNER as i64));
        assert_eq!(h.dialog(owner_key()).await, Lookup::None);
        let edit = h.fake.edits().last().cloned().unwrap();
        assert_eq!(edit.message_id, MessageId(5));
        assert!(edit.text.starts_with(&t(Key::AddSaved)), "{}", edit.text);
        assert!(edit.text.contains("Напоминания включены"), "{}", edit.text);
        assert_eq!(h.count("change_log").await, 1);
    }

    #[tokio::test]
    async fn wizard_with_skips_saves_once_on_double_press() {
        let h = harness().await;
        command(&h, message(1, private_chat(), user(OWNER), "/add")).await;
        input(&h, message(2, private_chat(), user(OWNER), "Иван")).await;
        input(&h, message(3, private_chat(), user(OWNER), "1.1")).await;
        press(&h, callback(4, private_chat(), OWNER, "v1:add:skip")).await;
        assert_eq!(step(&h, owner_key()).await, Some(AddStep::Username));
        assert_eq!(
            h.fake.edits().last().unwrap().text,
            t(Key::AddPromptUsername)
        );
        press(&h, callback(5, private_chat(), OWNER, "v1:add:skip")).await;
        assert_eq!(step(&h, owner_key()).await, Some(AddStep::Confirm));
        press(&h, callback(6, private_chat(), OWNER, "v1:add:skip")).await;
        assert_eq!(step(&h, owner_key()).await, Some(AddStep::Confirm));
        press(&h, callback(7, private_chat(), OWNER, "v1:add:save")).await;
        press(&h, callback(8, private_chat(), OWNER, "v1:add:save")).await;
        let records = birthdays(&h, OWNER as i64).await;
        assert_eq!(records.len(), 1);
        assert_eq!(
            (records[0].year, records[0].username.as_ref()),
            (None, None)
        );
        let answers = h
            .fake
            .callback_answers_for(&teloxide::types::CallbackQueryId("cbq8".into()));
        assert_eq!(answers.len(), 1);
        assert_eq!(
            answers[0].text.as_deref(),
            Some(t(Key::ButtonExpired).as_str())
        );
        assert!(answers[0].alert);
    }

    #[tokio::test]
    async fn date_with_year_skips_the_year_step() {
        let h = harness().await;
        command(&h, message(1, private_chat(), user(OWNER), "/add")).await;
        input(&h, message(2, private_chat(), user(OWNER), "Иван")).await;
        input(&h, message(3, private_chat(), user(OWNER), "15.03.1990")).await;
        assert_eq!(step(&h, owner_key()).await, Some(AddStep::Username));
    }

    #[tokio::test]
    async fn invalid_answer_repeats_the_prompt_with_the_reason() {
        let h = harness().await;
        command(&h, message(1, private_chat(), user(OWNER), "/add")).await;
        input(&h, message(2, private_chat(), user(OWNER), "@ivan")).await;
        assert_eq!(
            last(&h, OWNER as i64).text,
            format!(
                "{}\n{}",
                t(Key::NameForbiddenChar).replace("{char}", "@"),
                t(Key::AddPromptName)
            )
        );
        assert_eq!(step(&h, owner_key()).await, Some(AddStep::Name));
        input(&h, message(3, private_chat(), user(OWNER), "Иван")).await;
        input(&h, message(4, private_chat(), user(OWNER), "31.02")).await;
        assert_eq!(
            last(&h, OWNER as i64).text,
            format!("В феврале нет 31 числа\n{}", t(Key::AddPromptDate))
        );
        assert_eq!(step(&h, owner_key()).await, Some(AddStep::Date));
        input(&h, message(5, private_chat(), user(OWNER), "29.02")).await;
        input(&h, message(6, private_chat(), user(OWNER), "2023")).await;
        assert!(last(&h, OWNER as i64)
            .text
            .starts_with(&t(Key::DateNotLeapYear).replace("{year}", "2023")));
        assert_eq!(step(&h, owner_key()).await, Some(AddStep::Year));
        input_with(&h, message(7, private_chat(), user(OWNER), "x"), Some(())).await;
        assert!(last(&h, OWNER as i64)
            .text
            .starts_with(&t(Key::AddInputNotText)));
        assert_eq!(step(&h, owner_key()).await, Some(AddStep::Year));
        assert_eq!(h.count("birthdays").await, 0);
    }

    #[tokio::test]
    async fn cancel_on_any_step_saves_nothing() {
        let answers = ["Иван", "15.03", "1990", "@ivan_petrov"];
        for steps in 0..=answers.len() {
            let h = harness().await;
            command(&h, message(1, private_chat(), user(OWNER), "/add")).await;
            for (id, answer) in (2..).zip(answers.iter().take(steps)) {
                input(&h, message(id, private_chat(), user(OWNER), answer)).await;
            }
            h.run(callback(50, private_chat(), OWNER, "v1:cancel"))
                .await;
            assert_eq!(h.dialog(owner_key()).await, Lookup::None, "step {steps}");
            assert_eq!(h.count("birthdays").await, 0, "step {steps}");
            assert_eq!(h.count("change_log").await, 0, "step {steps}");
            let chat = h.chat_row(OWNER as i64).await.unwrap();
            assert_eq!(chat.notifications_enabled, None, "step {steps}");
        }
    }

    #[tokio::test]
    async fn edit_button_restarts_the_wizard() {
        let h = harness().await;
        command(&h, message(1, private_chat(), user(OWNER), "/add")).await;
        input(&h, message(2, private_chat(), user(OWNER), "Иван")).await;
        input(&h, message(3, private_chat(), user(OWNER), "15.03.1990")).await;
        press(&h, callback(4, private_chat(), OWNER, "v1:add")).await;
        match h.dialog(owner_key()).await {
            Lookup::Active(active) => {
                assert_eq!(
                    active.dialog,
                    Dialog::Add(AddStep::Name, AddDraft::default())
                );
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(last(&h, OWNER as i64).text, t(Key::AddPromptName));
    }

    // --- duplicates -----------------------------------------------

    #[tokio::test]
    async fn line_duplicate_needs_confirmation() {
        let h = harness().await;
        command(
            &h,
            message(1, private_chat(), user(OWNER), "/add Иван Иванов, 15.03"),
        )
        .await;
        command(
            &h,
            message(
                2,
                private_chat(),
                user(OWNER),
                "/add иван  иванов, 15.03.1990",
            ),
        )
        .await;
        assert_eq!(birthdays(&h, OWNER as i64).await.len(), 1);
        let warning = last(&h, OWNER as i64);
        assert_eq!(
            warning.text,
            format!("{}\nИван Иванов, 15.03", t(Key::AddDuplicateTitle))
        );
        assert_eq!(keyboard_data(&warning), vec!["v1:add:dup", "v1:cancel"]);
        assert_eq!(step(&h, owner_key()).await, Some(AddStep::Confirm));
        press(&h, callback(3, private_chat(), OWNER, "v1:add:dup")).await;
        let records = birthdays(&h, OWNER as i64).await;
        assert_eq!(records.len(), 2);
        assert!(records.iter().any(|r| r.year == Some(1990)));
        assert_eq!(h.dialog(owner_key()).await, Lookup::None);
        press(&h, callback(4, private_chat(), OWNER, "v1:add:dup")).await;
        assert_eq!(birthdays(&h, OWNER as i64).await.len(), 2);
    }

    #[tokio::test]
    async fn cancel_of_duplicate_warning_saves_nothing() {
        let h = harness().await;
        command(
            &h,
            message(1, private_chat(), user(OWNER), "/add Иван, 15.03"),
        )
        .await;
        command(
            &h,
            message(2, private_chat(), user(OWNER), "/add Иван, 15.03"),
        )
        .await;
        h.run(callback(3, private_chat(), OWNER, "v1:cancel")).await;
        assert_eq!(birthdays(&h, OWNER as i64).await.len(), 1);
        assert_eq!(h.dialog(owner_key()).await, Lookup::None);
    }

    #[tokio::test]
    async fn wizard_card_warns_and_save_rechecks() {
        let h = harness().await;
        command(
            &h,
            message(1, private_chat(), user(OWNER), "/add Иван, 15.03"),
        )
        .await;
        command(&h, message(2, private_chat(), user(OWNER), "/add")).await;
        input(&h, message(3, private_chat(), user(OWNER), "ИВАН")).await;
        input(&h, message(4, private_chat(), user(OWNER), "15.03.1990")).await;
        input(&h, message(5, private_chat(), user(OWNER), "@ivan_petrov")).await;
        let card = last(&h, OWNER as i64);
        assert!(
            card.text.contains(&t(Key::AddDuplicateTitle)),
            "{}",
            card.text
        );
        assert_eq!(
            keyboard_data(&card),
            vec!["v1:add:dup", "v1:add", "v1:cancel"]
        );
        // A stale "Save" (card shown before the duplicate) only warns.
        press(&h, callback(6, private_chat(), OWNER, "v1:add:save")).await;
        assert_eq!(birthdays(&h, OWNER as i64).await.len(), 1);
        assert_eq!(step(&h, owner_key()).await, Some(AddStep::Confirm));
        let warning = h.fake.edits().last().cloned().unwrap();
        assert!(warning.text.contains(&t(Key::AddDuplicateTitle)));
        press(&h, callback(7, private_chat(), OWNER, "v1:add:dup")).await;
        assert_eq!(birthdays(&h, OWNER as i64).await.len(), 2);
    }

    // --- dialogs in a group --------------------------------------------------

    #[tokio::test]
    async fn group_wizard_uses_prompts_and_accepts_only_the_initiator() {
        let h = harness().await;
        command(&h, message(1, group(GROUP), user(ADMIN), "/add")).await;
        let name_prompt = last(&h, GROUP);
        assert_eq!(name_prompt.options.markup, SentMarkup::ForceReply);
        assert_eq!(name_prompt.options.reply_to, Some(MessageId(101)));
        let key = DialogKey::user(GROUP, ADMIN as i64);
        // Another admin replying to the prompt does not reach the dialog.
        let decision = input(
            &h,
            reply(
                2,
                group(GROUP),
                user(ADMIN2),
                "Пётр",
                name_prompt.message_id.0,
                bot_user(),
            ),
        )
        .await;
        assert_eq!(decision, InputDecision::Ignore);
        // The initiator's text that is not a reply is ignored too.
        let decision = input(&h, message(3, group(GROUP), user(ADMIN), "Иван")).await;
        assert_eq!(decision, InputDecision::Ignore);
        assert_eq!(step(&h, key).await, Some(AddStep::Name));
        input(
            &h,
            reply(
                4,
                group(GROUP),
                user(ADMIN),
                "Иван",
                name_prompt.message_id.0,
                bot_user(),
            ),
        )
        .await;
        let date_prompt = last(&h, GROUP);
        assert_eq!(date_prompt.options.markup, SentMarkup::ForceReply);
        assert_eq!(date_prompt.options.reply_to, Some(MessageId(104)));
        let stale = input(
            &h,
            reply(
                5,
                group(GROUP),
                user(ADMIN),
                "15.03",
                name_prompt.message_id.0,
                bot_user(),
            ),
        )
        .await;
        assert_eq!(stale, InputDecision::Ignore);
        input(
            &h,
            reply(
                6,
                group(GROUP),
                user(ADMIN),
                "15.03",
                date_prompt.message_id.0,
                bot_user(),
            ),
        )
        .await;
        let year_prompt = last(&h, GROUP);
        assert_eq!(
            keyboard_data(&year_prompt),
            vec!["v1:add:skip", "v1:cancel"]
        );
        assert!(year_prompt.text.ends_with(&t(Key::AddReplyHint)));
        input(
            &h,
            reply(
                7,
                group(GROUP),
                user(ADMIN),
                "1990",
                year_prompt.message_id.0,
                bot_user(),
            ),
        )
        .await;
        assert_eq!(step(&h, key).await, Some(AddStep::Username));
        // Another admin's Skip does not touch the initiator's dialog.
        press(&h, callback(8, group(GROUP), ADMIN2, "v1:add:skip")).await;
        assert_eq!(step(&h, key).await, Some(AddStep::Username));
        press(&h, callback(9, group(GROUP), ADMIN, "v1:add:skip")).await;
        press(&h, callback(10, group(GROUP), ADMIN, "v1:add:save")).await;
        let records = birthdays(&h, GROUP).await;
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].name.as_str(), "Иван");
    }

    #[tokio::test]
    async fn member_button_is_refused_without_changes() {
        let h = harness().await;
        command(
            &h,
            message(1, group(GROUP), user(ADMIN), "/add Иван, 15.03"),
        )
        .await;
        command(
            &h,
            message(2, group(GROUP), user(ADMIN), "/add Иван, 15.03"),
        )
        .await;
        press(&h, callback(3, group(GROUP), MEMBER, "v1:add:dup")).await;
        assert_eq!(birthdays(&h, GROUP).await.len(), 1);
        let answers = h
            .fake
            .callback_answers_for(&teloxide::types::CallbackQueryId("cbq3".into()));
        assert_eq!(
            answers[0].text.as_deref(),
            Some(t(Key::AccessDenied).as_str())
        );
    }

    #[tokio::test]
    async fn anonymous_admin_dialog_is_confirmed_by_a_real_admin() {
        let h = harness().await;
        command(
            &h,
            message(1, group(GROUP), user(ADMIN), "/add Иван, 15.03"),
        )
        .await;
        let update = anonymous_admin_message(2, GROUP, "/add Иван, 15.03");
        command(&h, update).await;
        assert_eq!(
            step(&h, DialogKey::anonymous_admin(GROUP)).await,
            Some(AddStep::Confirm)
        );
        press(&h, callback(3, group(GROUP), ADMIN2, "v1:add:dup")).await;
        let records = birthdays(&h, GROUP).await;
        assert_eq!(records.len(), 2);
        // The second record was confirmed by ADMIN2 for the anonymous admin.
        assert!(records.iter().any(|r| r.created_by == Some(ADMIN2 as i64)));
        assert_eq!(
            h.dialog(DialogKey::anonymous_admin(GROUP)).await,
            Lookup::None
        );
    }

    #[tokio::test]
    async fn expired_wizard_button_saves_nothing() {
        let h = harness().await;
        command(
            &h,
            message(1, private_chat(), user(OWNER), "/add Иван, 15.03"),
        )
        .await;
        command(
            &h,
            message(2, private_chat(), user(OWNER), "/add Иван, 15.03"),
        )
        .await;
        h.clock.advance(std::time::Duration::from_secs(601));
        press(&h, callback(3, private_chat(), OWNER, "v1:add:dup")).await;
        assert_eq!(birthdays(&h, OWNER as i64).await.len(), 1);
        let answers = h
            .fake
            .callback_answers_for(&teloxide::types::CallbackQueryId("cbq3".into()));
        assert_eq!(
            answers[0].text.as_deref(),
            Some(t(Key::DialogExpired).as_str())
        );
    }

    // --- texts and logs ----------------------------------------------------

    #[test]
    fn every_validation_error_has_a_text_in_every_language() {
        use crate::domain::name::ForbiddenChar;
        let errors = [
            InputError::Empty,
            InputError::TooLong,
            InputError::MissingSeparator,
            InputError::TooManyFields,
            InputError::Name(NameError::Empty),
            InputError::Name(NameError::TooLong),
            InputError::Name(NameError::LineBreak),
            InputError::Name(NameError::ControlChar),
            InputError::Name(NameError::Forbidden(ForbiddenChar::Slash)),
            InputError::Name(NameError::Forbidden(ForbiddenChar::At)),
            InputError::Name(NameError::Forbidden(ForbiddenChar::Underscore)),
            InputError::Name(NameError::Url),
            InputError::Name(NameError::Charset),
            InputError::Name(NameError::TooComplex),
            InputError::Date(DateError::Empty),
            InputError::Date(DateError::NonAsciiDigit),
            InputError::Date(DateError::BadFormat),
            InputError::Date(DateError::MonthOutOfRange { month: 13 }),
            InputError::Date(DateError::DayOutOfRange { day: 0, month: 1 }),
            InputError::Date(DateError::DayOutOfRange { day: 31, month: 99 }),
            InputError::Date(DateError::YearTooEarly { year: 1800 }),
            InputError::Date(DateError::YearInFuture { year: 2099 }),
            InputError::Date(DateError::NotLeapYear { year: 2023 }),
            InputError::Username(UsernameError::Empty),
            InputError::Username(UsernameError::Charset),
            InputError::Username(UsernameError::TooShort),
            InputError::Username(UsernameError::TooLong),
        ];
        for lang in Lang::ALL {
            for error in errors {
                let text = input_error_text(lang, error);
                assert!(!text.trim().is_empty(), "{lang:?} {error:?}");
                assert!(!text.contains('{'), "{lang:?} {error:?}: {text}");
            }
            for month in 1..=12 {
                let text = input_error_text(
                    lang,
                    InputError::Date(DateError::DayOutOfRange { day: 32, month }),
                );
                assert!(!text.contains('{'), "{text}");
            }
        }
        assert_eq!(
            input_error_text(
                Lang::En,
                InputError::Date(DateError::DayOutOfRange { day: 31, month: 2 })
            ),
            "There is no day 31 in February"
        );
    }

    #[test]
    fn auto_enabled_text_formats_time_and_zone() {
        let enabled = AutoEnabled {
            timezone: chrono_tz::Asia::Novosibirsk,
            notify_minute: 9 * 60 + 5,
        };
        assert_eq!(
            auto_enabled_text(Lang::Ru, enabled),
            "Напоминания включены, время 09:05 (Asia/Novosibirsk). Изменить: Настройки"
        );
    }

    #[test]
    fn auto_enabled_text_shows_utc_offset_label() {
        let enabled = AutoEnabled {
            timezone: chrono_tz::Tz::Etc__GMTMinus3,
            notify_minute: 10 * 60,
        };
        let text = auto_enabled_text(Lang::Ru, enabled);
        assert!(text.contains("(UTC+3)"), "{text}");
        assert!(!text.contains("Etc/GMT"), "{text}");
    }

    #[tokio::test]
    async fn names_are_escaped_in_cards() {
        let h = harness().await;
        command(
            &h,
            message(1, private_chat(), user(OWNER), "/add Анна-Мария, 01.01"),
        )
        .await;
        command(&h, message(2, private_chat(), user(OWNER), "/add")).await;
        input(&h, message(3, private_chat(), user(OWNER), "O'Brien")).await;
        input(&h, message(4, private_chat(), user(OWNER), "02.02.2000")).await;
        input(&h, message(5, private_chat(), user(OWNER), "@obrien_x")).await;
        let card = last(&h, OWNER as i64);
        assert!(card.html.contains("<b>O&#39;Brien</b>") || card.html.contains("<b>O'Brien</b>"));
        assert!(!card.html.contains("<script"));
    }

    #[tokio::test]
    async fn add_flow_logs_no_personal_data() {
        let h = harness().await;
        let (capture, _guard) = capture_logs(LogFormat::Text);
        command(
            &h,
            message(1, private_chat(), user(OWNER), "/add Zyxwvut Qponml, 31.12"),
        )
        .await;
        command(
            &h,
            message(2, private_chat(), user(OWNER), "/add Zyxwvut Qponml, 31.12"),
        )
        .await;
        command(&h, message(3, private_chat(), user(OWNER), "/add")).await;
        input(&h, message(4, private_chat(), user(OWNER), "Qwzxvk Plokij")).await;
        input(&h, message(5, private_chat(), user(OWNER), "30.11.1987")).await;
        input(
            &h,
            message(6, private_chat(), user(OWNER), "@secret_handle"),
        )
        .await;
        press(&h, callback(7, private_chat(), OWNER, "v1:add:save")).await;
        let logs = capture.contents();
        assert!(logs.contains("add_saved"), "{logs}");
        for secret in [
            "Zyxwvut",
            "Qponml",
            "Qwzxvk",
            "Plokij",
            "31.12",
            "30.11",
            "1987",
            "secret_handle",
        ] {
            assert!(!logs.contains(secret), "{secret} leaked: {logs}");
        }
    }
}
