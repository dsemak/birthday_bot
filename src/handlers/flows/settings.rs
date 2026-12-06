//! Settings screen, `/settings` and the v1 aliases `/active`, `/disable`.
//!
//! The time zone, time and greeting text screens start a settings dialog
//! whose prompt is the screen message itself, so no extra prompt is sent.
//! Every change is one transaction writing one `change_log` row; switching
//! reminders on never sends missed ones late. Nothing here logs input.

use chrono::NaiveDate;
use chrono_tz::Tz;
use teloxide::types::{Message, MessageId};

use crate::auth::actor::chat_kind;
use crate::auth::{Actor, ChatKind};
use crate::dialog::{self, ActiveDialog, Dialog, DialogError, DialogKind, Lookup};
use crate::domain::{Feb29Policy, Template, TemplateError};
use crate::error::{AppError, InternalError, UserError};
use crate::handlers::callbacks::Press;
use crate::handlers::flows::help;
use crate::handlers::messages::{Content, DialogInput};
use crate::handlers::{dialog_key, Ctx};
use crate::i18n::{self, Key, Lang};
use crate::schedule::message::{render_reminder_with, ReminderItem};
use crate::services::settings::{
    apply_in, apply_template_in, format_minute, log_applied, log_template, parse_notify_time,
    parse_timezone, timezone_label, validate_notify_minute, Applied, ChatSettings, ChatTarget,
    Operation, SettingChange, SettingsService,
};
use crate::storage::{ChatRepository, Storage, Transaction};
use crate::telegram::callback::{AdvanceDays, HourMinute, TzCode};
use crate::telegram::errors::codes;
use crate::telegram::{
    CallbackData, Html, InlineButton, InlineKeyboard, SendOptions, MAX_MESSAGE_UTF16,
};

/// Marker of the current choice on a button; not a word, so not in the
/// catalog.
const SELECTED: &str = "✅ ";

/// Popular time zones offered as buttons, in button order.
const POPULAR_TIMEZONES: [(Key, Tz); 11] = [
    (Key::TzMoscow, Tz::Europe__Moscow),
    (Key::TzKyiv, Tz::Europe__Kyiv),
    (Key::TzMinsk, Tz::Europe__Minsk),
    (Key::TzAlmaty, Tz::Asia__Almaty),
    (Key::TzTashkent, Tz::Asia__Tashkent),
    (Key::TzYekaterinburg, Tz::Asia__Yekaterinburg),
    (Key::TzNovosibirsk, Tz::Asia__Novosibirsk),
    (Key::TzVladivostok, Tz::Asia__Vladivostok),
    (Key::TzBerlin, Tz::Europe__Berlin),
    (Key::TzLondon, Tz::Europe__London),
    (Key::TzUtc, Tz::UTC),
];

/// Buttons per row on the time zone screen.
const TZ_PER_ROW: usize = 2;

/// Hour buttons per row on the time screen (6 rows of 4).
const HOURS_PER_ROW: usize = 4;

/// Synthetic age of the preview.
const PREVIEW_AGE: u32 = 35;

/// Handles a settings button after the router's checks.
///
/// # Errors
///
/// [`UserError::StaleButton`] for a foreign button, an unknown time zone
/// code or a time off the 5-minute grid; storage and Telegram failures.
pub async fn handle_callback<S: Storage>(
    ctx: &Ctx<S>,
    press: &Press<'_>,
    data: CallbackData,
) -> Result<(), AppError> {
    match data {
        CallbackData::Settings => {
            clear_input_dialog(ctx, press).await;
            show_settings(ctx, press).await
        }
        CallbackData::NotificationsOn => {
            apply_change(ctx, press, Operation::Notifications(true)).await
        }
        CallbackData::NotificationsOff => {
            apply_change(ctx, press, Operation::Notifications(false)).await
        }
        CallbackData::Timezone(None) => timezone_screen(ctx, press).await,
        CallbackData::TimezoneOther => timezone_other_screen(ctx, press).await,
        CallbackData::Timezone(Some(code)) => {
            let tz = tz_from_code(&code)?;
            apply_change(ctx, press, Operation::Change(SettingChange::Timezone(tz))).await
        }
        CallbackData::NotifyTime(None) => time_screen(ctx, press).await,
        CallbackData::NotifyTime(Some(time)) => {
            let minute = minute_from_button(time)?;
            apply_change(
                ctx,
                press,
                Operation::Change(SettingChange::NotifyMinute(minute)),
            )
            .await
        }
        CallbackData::Feb29(policy) => {
            apply_change(ctx, press, Operation::Change(SettingChange::Feb29(policy))).await
        }
        CallbackData::Language(lang) => {
            apply_change(ctx, press, Operation::Change(SettingChange::Language(lang))).await
        }
        CallbackData::Advance(days) => toggle_offset(ctx, press, days).await,
        CallbackData::Template => template_screen(ctx, press).await,
        CallbackData::TemplateReset => reset_template(ctx, press).await,
        _ => Err(AppError::User(UserError::StaleButton)),
    }
}

/// `/settings`: the settings screen as a new message.
///
/// # Errors
///
/// Storage and Telegram failures.
pub async fn settings_command<S: Storage>(ctx: &Ctx<S>, message: &Message) -> Result<(), AppError> {
    let settings = load_settings(ctx, message.chat.id.0).await?;
    let text = settings_text(settings.language, &settings);
    send_reply(
        ctx,
        message,
        &text,
        Some(settings_keyboard(settings.language, &settings)),
    )
    .await
}

/// `/active` and `/disable`: switch reminders, confirm, then the one-time
/// alias hint.
///
/// # Errors
///
/// Storage and Telegram failures.
pub async fn alias_command<S: Storage>(
    ctx: &Ctx<S>,
    message: &Message,
    actor: &Actor,
    enabled: bool,
) -> Result<(), AppError> {
    let target = message_target(message);
    let applied = settings_service(ctx)
        .apply(
            &target,
            actor_user_id(actor),
            Operation::Notifications(enabled),
            ctx.deps.clock.now_utc(),
        )
        .await?;
    let lang = applied.settings.language;
    let text = Html::text(&notifications_notice(lang, &applied.settings));
    send_reply(ctx, message, &text, None).await?;
    help::alias_hint_once(ctx, message.chat.id).await
}

/// Text input of a settings dialog.
///
/// # Errors
///
/// A dialog of another kind is an internal error; [`UserError::DialogExpired`]
/// if the dialog was consumed or replaced meanwhile; storage and Telegram
/// failures.
pub async fn dialog_input<S: Storage>(
    ctx: &Ctx<S>,
    input: DialogInput<'_>,
) -> Result<(), AppError> {
    let kind = input.dialog.dialog.kind();
    if kind == DialogKind::SettingsTemplate {
        return template_input(ctx, input).await;
    }
    let text = match input.content {
        Content::Text(text) => Some(text),
        Content::Document(_) | Content::Other => None,
    };
    let parsed = match kind {
        DialogKind::SettingsTz => text.ok_or(Key::SettingsTimezoneInvalid).and_then(|text| {
            parse_timezone(text)
                .map(|tz| Operation::Change(SettingChange::Timezone(tz)))
                .map_err(|_| Key::SettingsTimezoneInvalid)
        }),
        DialogKind::SettingsTime => text.ok_or(Key::SettingsTimeInvalid).and_then(|text| {
            parse_notify_time(text)
                .map(|minute| Operation::Change(SettingChange::NotifyMinute(minute)))
                .map_err(|_| Key::SettingsTimeInvalid)
        }),
        DialogKind::Add
        | DialogKind::Edit
        | DialogKind::DeleteConfirm
        | DialogKind::ImportWait
        | DialogKind::ImportConfirm
        | DialogKind::SettingsTemplate
        | DialogKind::ForgetConfirm => {
            return Err(AppError::Internal(InternalError::message(
                "settings.foreign_dialog",
            )));
        }
    };
    let operation = match parsed {
        Ok(operation) => operation,
        Err(key) => {
            tracing::debug!(
                event = "settings_input_rejected",
                kind = kind.as_str(),
                "settings input rejected"
            );
            let lang = ctx.lang().await;
            let text = Html::text(&i18n::t(lang, key, &[]));
            // The dialog stays: the user may answer again.
            return send_reply(ctx, input.message, &text, None).await;
        }
    };
    let target = message_target(input.message);
    let applied = {
        let deps = &ctx.deps;
        let now = deps.clock.now_utc();
        let mut tx = deps.db.begin().await.map_err(AppError::from_storage)?;
        dialog::consume(&mut tx, &input.dialog, now)
            .await
            .map_err(AppError::from_dialog)?;
        let applied = apply_in(
            &mut tx,
            &target,
            actor_user_id(&input.actor),
            operation,
            &deps.chat_defaults,
            now,
        )
        .await
        .map_err(AppError::from_settings)?;
        Transaction::commit(tx)
            .await
            .map_err(AppError::from_storage)?;
        log_applied(target.chat_id, operation, &applied);
        applied
    };
    let lang = applied.settings.language;
    let text = Html::text(&i18n::t(lang, Key::SettingsSaved, &[]))
        .line(Html::new())
        .line(settings_text(lang, &applied.settings));
    send_reply(
        ctx,
        input.message,
        &text,
        Some(settings_keyboard(lang, &applied.settings)),
    )
    .await
}

/// Text of the settings screen.
fn settings_text(lang: Lang, settings: &ChatSettings) -> Html {
    let t = |key: Key, args: &[(&str, &str)]| i18n::t(lang, key, args);
    let notifications = if settings.is_notifications_on() {
        Key::SettingsNotificationsOn
    } else {
        Key::SettingsNotificationsOff
    };
    let timezone = timezone_label(settings.timezone);
    let time = format_minute(settings.notify_minute);
    let feb29 = t(feb29_key(settings.feb29_policy), &[]);
    let language = t(language_key(settings.language), &[]);
    let template = if settings.custom_template {
        Key::SettingsTemplateCustom
    } else {
        Key::SettingsTemplateStandard
    };
    Html::bold(&t(Key::SettingsTitle, &[]))
        .line(Html::text(&t(notifications, &[])))
        .line(Html::text(&t(
            Key::SettingsTimezoneLine,
            &[("timezone", &timezone)],
        )))
        .line(Html::text(&t(Key::SettingsTimeLine, &[("time", &time)])))
        .line(Html::text(&t(Key::SettingsFeb29Line, &[("date", &feb29)])))
        .line(Html::text(&t(
            Key::SettingsLanguageLine,
            &[("language", &language)],
        )))
        .line(Html::text(&t(
            Key::SettingsOffsetsLine,
            &[("offsets", &offsets_label(lang, settings))],
        )))
        .line(Html::text(&t(template, &[])))
}

/// «в день рождения, за 3 дня»: the enabled offsets.
fn offsets_label(lang: Lang, settings: &ChatSettings) -> String {
    settings
        .offsets
        .days()
        .filter_map(AdvanceDays::from_days)
        .map(|days| i18n::t(lang, offset_line_key(days), &[]))
        .collect::<Vec<_>>()
        .join(", ")
}

const fn offset_line_key(days: AdvanceDays) -> Key {
    match days {
        AdvanceDays::D0 => Key::OffsetDay0,
        AdvanceDays::D1 => Key::OffsetDay1,
        AdvanceDays::D3 => Key::OffsetDay3,
        AdvanceDays::D7 => Key::OffsetDay7,
    }
}

const fn offset_button_key(days: AdvanceDays) -> Key {
    match days {
        AdvanceDays::D0 => Key::OffsetButton0,
        AdvanceDays::D1 => Key::OffsetButton1,
        AdvanceDays::D3 => Key::OffsetButton3,
        AdvanceDays::D7 => Key::OffsetButton7,
    }
}

/// Keyboard of the settings screen.
fn settings_keyboard(lang: Lang, settings: &ChatSettings) -> InlineKeyboard {
    let t = |key: Key| i18n::t(lang, key, &[]);
    let toggle = if settings.is_notifications_on() {
        InlineButton::new(
            t(Key::SettingsButtonDisable),
            CallbackData::NotificationsOff,
        )
    } else {
        InlineButton::new(t(Key::SettingsButtonEnable), CallbackData::NotificationsOn)
    };
    let feb29 = [Feb29Policy::Feb28, Feb29Policy::Mar1].map(|policy| {
        InlineButton::new(
            mark_selected(t(feb29_key(policy)), policy == settings.feb29_policy),
            CallbackData::Feb29(policy),
        )
    });
    let languages = Lang::ALL.map(|option| {
        InlineButton::new(
            mark_selected(t(language_key(option)), option == settings.language),
            CallbackData::Language(option),
        )
    });
    let offsets = AdvanceDays::ALL.map(|days| {
        InlineButton::new(
            mark_selected(
                t(offset_button_key(days)),
                settings.offsets.contains(days.days()),
            ),
            CallbackData::Advance(days),
        )
    });
    let [d0, d1, d3, d7] = offsets;
    InlineKeyboard::new()
        .row([toggle])
        .row([
            InlineButton::new(t(Key::SettingsButtonTimezone), CallbackData::Timezone(None)),
            InlineButton::new(t(Key::SettingsButtonTime), CallbackData::NotifyTime(None)),
        ])
        .row([d0, d1])
        .row([d3, d7])
        .row([InlineButton::new(
            t(Key::SettingsButtonTemplate),
            CallbackData::Template,
        )])
        .row(feb29)
        .row(languages)
        .row([InlineButton::new(t(Key::BackToMenu), CallbackData::Menu)])
}

/// Text of the time zone screen.
fn timezone_text(lang: Lang, current: Tz) -> Html {
    let timezone = timezone_label(current);
    Html::text(&i18n::t(
        lang,
        Key::SettingsTimezoneLine,
        &[("timezone", &timezone)],
    ))
    .line(Html::new())
    .line(Html::text(&i18n::t(lang, Key::SettingsTimezonePrompt, &[])))
}

/// Text of the «Другая…» prompt screen.
fn timezone_other_text(lang: Lang, current: Tz) -> Html {
    let timezone = timezone_label(current);
    Html::text(&i18n::t(
        lang,
        Key::SettingsTimezoneLine,
        &[("timezone", &timezone)],
    ))
    .line(Html::new())
    .line(Html::text(&i18n::t(
        lang,
        Key::SettingsTimezoneOtherPrompt,
        &[],
    )))
}

/// Keyboard of the «Другая…» prompt screen.
fn timezone_other_keyboard(lang: Lang) -> InlineKeyboard {
    InlineKeyboard::new().row([InlineButton::new(
        i18n::t(lang, Key::SettingsButtonBack, &[]),
        CallbackData::Timezone(None),
    )])
}

/// Keyboard of the time zone screen, the current zone marked.
fn timezone_keyboard(lang: Lang, current: Tz) -> InlineKeyboard {
    let mut keyboard = InlineKeyboard::new();
    for chunk in POPULAR_TIMEZONES.chunks(TZ_PER_ROW) {
        let row: Vec<InlineButton> = chunk
            .iter()
            .filter_map(|(key, tz)| {
                let code = TzCode::new(tz.name())?;
                Some(InlineButton::new(
                    mark_selected(i18n::t(lang, *key, &[]), *tz == current),
                    CallbackData::Timezone(Some(code)),
                ))
            })
            .collect();
        keyboard = keyboard.row(row);
    }
    keyboard
        .row([InlineButton::new(
            i18n::t(lang, Key::TzOther, &[]),
            CallbackData::TimezoneOther,
        )])
        .row([back_button(lang)])
}

/// Text of the time screen.
fn time_text(lang: Lang, current_minute: u16) -> Html {
    let time = format_minute(current_minute);
    Html::text(&i18n::t(lang, Key::SettingsTimeLine, &[("time", &time)]))
        .line(Html::new())
        .line(Html::text(&i18n::t(lang, Key::SettingsTimePrompt, &[])))
}

/// Keyboard of the time screen; the current hour is marked if whole.
fn time_keyboard(lang: Lang, current_minute: u16) -> InlineKeyboard {
    let hours: Vec<u8> = (0..24).collect();
    let mut keyboard = InlineKeyboard::new();
    for chunk in hours.chunks(HOURS_PER_ROW) {
        let row: Vec<InlineButton> = chunk
            .iter()
            .filter_map(|&hour| {
                let time = HourMinute::new(hour, 0)?;
                let minute = u16::from(hour) * 60;
                Some(InlineButton::new(
                    mark_selected(format_minute(minute), minute == current_minute),
                    CallbackData::NotifyTime(Some(time)),
                ))
            })
            .collect();
        keyboard = keyboard.row(row);
    }
    keyboard.row([back_button(lang)])
}

/// Confirmation of the reminders switch.
fn notifications_notice(lang: Lang, settings: &ChatSettings) -> String {
    if settings.is_notifications_on() {
        let time = format_minute(settings.notify_minute);
        let timezone = timezone_label(settings.timezone);
        i18n::t(
            lang,
            Key::SettingsEnabledNotice,
            &[("time", &time), ("timezone", &timezone)],
        )
    } else {
        i18n::t(lang, Key::SettingsDisabledNotice, &[])
    }
}

fn back_button(lang: Lang) -> InlineButton {
    InlineButton::new(
        i18n::t(lang, Key::SettingsButtonBack, &[]),
        CallbackData::Settings,
    )
}

fn mark_selected(label: String, selected: bool) -> String {
    if selected {
        format!("{SELECTED}{label}")
    } else {
        label
    }
}

const fn feb29_key(policy: Feb29Policy) -> Key {
    match policy {
        Feb29Policy::Feb28 => Key::SettingsFeb28,
        Feb29Policy::Mar1 => Key::SettingsMar1,
    }
}

const fn language_key(lang: Lang) -> Key {
    match lang {
        Lang::Ru => Key::SettingsLangRu,
        Lang::En => Key::SettingsLangEn,
    }
}

/// A time zone code of a button; a non-IANA code is a forged or outdated
/// button.
fn tz_from_code(code: &TzCode) -> Result<Tz, AppError> {
    code.as_str()
        .parse::<Tz>()
        .map_err(|_| AppError::User(UserError::StaleButton))
}

/// Minutes of an hour button; a time off the 5-minute grid is a forged
/// button.
fn minute_from_button(time: HourMinute) -> Result<u16, AppError> {
    let minute = u16::from(time.hour()) * 60 + u16::from(time.minute());
    validate_notify_minute(minute).map_err(|_| AppError::User(UserError::StaleButton))
}

fn settings_service<S: Storage>(ctx: &Ctx<S>) -> SettingsService<S> {
    SettingsService::new(ctx.deps.db.clone(), ctx.deps.chat_defaults)
}

/// Current settings of `chat`; defaults in the update's language without a
/// row.
async fn load_settings<S: Storage>(ctx: &Ctx<S>, chat: i64) -> Result<ChatSettings, AppError> {
    let lang = ctx.lang().await;
    settings_service(ctx).get_settings(chat, lang).await
}

/// `change_log.actor_user_id` of an actor; `None` for an anonymous admin.
fn actor_user_id(actor: &Actor) -> Option<i64> {
    match actor {
        Actor::User(user) => i64::try_from(user.0).ok(),
        Actor::AnonymousAdmin | Actor::ForeignChannel | Actor::Unknown => None,
    }
}

fn press_target<'a>(press: &Press<'a>) -> ChatTarget<'a> {
    ChatTarget {
        chat_id: press.chat.0,
        kind: press.kind.into(),
        language_code: press.presser().language_code.as_deref(),
    }
}

fn message_target(message: &Message) -> ChatTarget<'_> {
    ChatTarget {
        chat_id: message.chat.id.0,
        kind: chat_kind(&message.chat).into(),
        language_code: message
            .from
            .as_ref()
            .and_then(|user| user.language_code.as_deref()),
    }
}

/// Applies a button operation and re-renders the settings screen.
async fn apply_change<S: Storage>(
    ctx: &Ctx<S>,
    press: &Press<'_>,
    operation: Operation,
) -> Result<(), AppError> {
    let target = press_target(press);
    let applied = settings_service(ctx)
        .apply(
            &target,
            actor_user_id(&press.actor),
            operation,
            ctx.deps.clock.now_utc(),
        )
        .await?;
    clear_input_dialog(ctx, press).await;
    let lang = applied.settings.language;
    if let Some(answer) = &ctx.callback {
        answer.notice(change_notice(lang, operation, &applied));
    }
    let text = settings_text(lang, &applied.settings);
    show_screen(
        ctx,
        press,
        &text,
        settings_keyboard(lang, &applied.settings),
    )
    .await
    .map(|_| ())
}

fn change_notice(lang: Lang, operation: Operation, applied: &Applied) -> String {
    match operation {
        Operation::Notifications(_) => notifications_notice(lang, &applied.settings),
        Operation::Change(_) => i18n::t(lang, Key::SettingsSaved, &[]),
    }
}

/// `v1:set`: the settings screen in place of the pressed message.
async fn show_settings<S: Storage>(ctx: &Ctx<S>, press: &Press<'_>) -> Result<(), AppError> {
    let settings = load_settings(ctx, press.chat.0).await?;
    let lang = settings.language;
    show_screen(
        ctx,
        press,
        &settings_text(lang, &settings),
        settings_keyboard(lang, &settings),
    )
    .await
    .map(|_| ())
}

/// `v1:set:tz`: the time zone screen; starts the `SettingsTz` dialog.
async fn timezone_screen<S: Storage>(ctx: &Ctx<S>, press: &Press<'_>) -> Result<(), AppError> {
    let settings = load_settings(ctx, press.chat.0).await?;
    let lang = settings.language;
    show_input_screen(
        ctx,
        press,
        Dialog::SettingsTz,
        &timezone_text(lang, settings.timezone),
        timezone_keyboard(lang, settings.timezone),
    )
    .await
}

/// `v1:set:tzo`: the free input prompt of a time zone; (re)starts the
/// `SettingsTz` dialog.
async fn timezone_other_screen<S: Storage>(
    ctx: &Ctx<S>,
    press: &Press<'_>,
) -> Result<(), AppError> {
    let settings = load_settings(ctx, press.chat.0).await?;
    let lang = settings.language;
    show_input_screen(
        ctx,
        press,
        Dialog::SettingsTz,
        &timezone_other_text(lang, settings.timezone),
        timezone_other_keyboard(lang),
    )
    .await
}

/// `v1:set:time`: the time screen; starts the `SettingsTime` dialog.
async fn time_screen<S: Storage>(ctx: &Ctx<S>, press: &Press<'_>) -> Result<(), AppError> {
    let settings = load_settings(ctx, press.chat.0).await?;
    let lang = settings.language;
    show_input_screen(
        ctx,
        press,
        Dialog::SettingsTime,
        &time_text(lang, settings.notify_minute),
        time_keyboard(lang, settings.notify_minute),
    )
    .await
}

/// Starts `dialog` and shows the screen that is its prompt. If the screen
/// cannot be shown or its id stored, the dialog is removed again.
async fn show_input_screen<S: Storage>(
    ctx: &Ctx<S>,
    press: &Press<'_>,
    dialog: Dialog,
    text: &Html,
    keyboard: InlineKeyboard,
) -> Result<(), AppError> {
    let key = dialog_key(press.chat, &press.actor)
        .ok_or_else(|| AppError::Internal(InternalError::message("settings.dialog_without_key")))?;
    let deps = &ctx.deps;
    let target = press_target(press);
    let mut active = {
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
        let active = dialog::start(&mut tx, key, dialog, deps.dialog_ttl, now)
            .await
            .map_err(AppError::from_dialog)?;
        Transaction::commit(tx)
            .await
            .map_err(AppError::from_storage)?;
        active
    };
    let shown = match show_screen(ctx, press, text, keyboard).await {
        Ok(id) => id,
        Err(error) => {
            discard_dialog(ctx, &active).await;
            return Err(error);
        }
    };
    let stored = async {
        let mut tx = deps.db.begin().await.map_err(AppError::from_storage)?;
        match dialog::set_prompt(&mut tx, &mut active, shown, deps.clock.now_utc()).await {
            Ok(()) => {}
            Err(DialogError::Gone) => return Ok(false),
            Err(error) => return Err(AppError::from_dialog(error)),
        }
        Transaction::commit(tx)
            .await
            .map_err(AppError::from_storage)?;
        Ok(true)
    }
    .await;
    match stored {
        Ok(true) => {
            tracing::debug!(
                event = "dialog_started",
                kind = active.dialog.kind().as_str(),
                from_button = true,
                "input dialog started"
            );
            Ok(())
        }
        // Replaced meanwhile: the newer dialog wins, the screen is shown.
        Ok(false) => Ok(()),
        Err(error) => {
            discard_dialog(ctx, &active).await;
            Err(error)
        }
    }
}

/// Shows a screen in place of the pressed message, or as a new one if it
/// can no longer be edited; returns the id of the message carrying it.
async fn show_screen<S: Storage>(
    ctx: &Ctx<S>,
    press: &Press<'_>,
    text: &Html,
    keyboard: InlineKeyboard,
) -> Result<MessageId, AppError> {
    let telegram = &ctx.deps.telegram;
    if let Some(message) = press.message {
        match telegram
            .edit_text(press.chat, message, text, Some(keyboard.clone()))
            .await
        {
            Ok(()) => return Ok(message),
            Err(error) if error.code() == codes::MESSAGE_NOT_MODIFIED => return Ok(message),
            Err(error) if error.code() == codes::MESSAGE_CANT_BE_EDITED => {
                tracing::debug!(
                    event = "screen_resent",
                    error_code = error.code(),
                    "screen cannot be edited, sending it anew"
                );
            }
            Err(error) => return Err(AppError::internal("settings.edit_screen", error)),
        }
    }
    telegram
        .send_text(press.chat, text, SendOptions::new().keyboard(keyboard))
        .await
        .map_err(|error| AppError::internal("settings.send_screen", error))
}

/// Sends `text` to the chat of `message`; in a group as a reply to it.
async fn send_reply<S: Storage>(
    ctx: &Ctx<S>,
    message: &Message,
    text: &Html,
    keyboard: Option<InlineKeyboard>,
) -> Result<(), AppError> {
    let mut options = SendOptions::new();
    if let Some(keyboard) = keyboard {
        options = options.keyboard(keyboard);
    }
    let options = match chat_kind(&message.chat) {
        ChatKind::Private => options,
        ChatKind::Group | ChatKind::Supergroup | ChatKind::Channel => options.reply_to(message.id),
    };
    ctx.deps
        .telegram
        .send_text(message.chat.id, text, options)
        .await
        .map(|_| ())
        .map_err(|error| AppError::internal("settings.send", error))
}

/// Removes the presser's pending settings dialog so later text is not taken
/// as settings input. Best effort: the TTL removes it anyway.
async fn clear_input_dialog<S: Storage>(ctx: &Ctx<S>, press: &Press<'_>) {
    let Some(key) = dialog_key(press.chat, &press.actor) else {
        return;
    };
    let result = async {
        let now = ctx.deps.clock.now_utc();
        let mut tx = ctx.deps.db.begin().await.map_err(AppError::from_storage)?;
        if let Lookup::Active(active) = dialog::load(&mut tx, key, now)
            .await
            .map_err(AppError::from_dialog)?
        {
            let is_settings_input = matches!(
                active.dialog.kind(),
                DialogKind::SettingsTz | DialogKind::SettingsTime | DialogKind::SettingsTemplate
            );
            if is_settings_input {
                dialog::consume(&mut tx, &active, now)
                    .await
                    .map_err(AppError::from_dialog)?;
                Transaction::commit(tx)
                    .await
                    .map_err(AppError::from_storage)?;
            }
        }
        Ok::<(), AppError>(())
    };
    if let Err(error) = result.await {
        log_cleanup_failure("settings_dialog_clear_failed", &error);
    }
}

/// `v1:set:adv:<days>`: toggles the offset; the last enabled one cannot be
/// switched off.
async fn toggle_offset<S: Storage>(
    ctx: &Ctx<S>,
    press: &Press<'_>,
    days: AdvanceDays,
) -> Result<(), AppError> {
    let settings = load_settings(ctx, press.chat.0).await?;
    let days = days.days();
    let enabled = !settings.offsets.contains(days);
    let is_last_enabled = !enabled && settings.offsets.with(days, false).is_empty();
    if is_last_enabled {
        tracing::debug!(event = "settings_offset_last", "last enabled offset kept");
        ctx.refuse(Key::SettingsOffsetLast, &[]).await;
        return Ok(());
    }
    apply_change(
        ctx,
        press,
        Operation::Change(SettingChange::Offset { days, enabled }),
    )
    .await
}

/// `v1:set:tpl`: the greeting text screen; starts the `SettingsTemplate`
/// dialog.
async fn template_screen<S: Storage>(ctx: &Ctx<S>, press: &Press<'_>) -> Result<(), AppError> {
    let settings = load_settings(ctx, press.chat.0).await?;
    let template = settings_service(ctx).template(press.chat.0).await?;
    let lang = settings.language;
    let today = ctx.deps.clock.now_utc().date_naive();
    show_input_screen(
        ctx,
        press,
        Dialog::SettingsTemplate,
        &template_text(lang, template.as_ref(), today),
        template_keyboard(lang, template.is_some()),
    )
    .await
}

/// `v1:set:tpl:reset`: back to the standard text, then the settings screen.
async fn reset_template<S: Storage>(ctx: &Ctx<S>, press: &Press<'_>) -> Result<(), AppError> {
    let target = press_target(press);
    let applied = settings_service(ctx)
        .set_template(
            &target,
            actor_user_id(&press.actor),
            None,
            ctx.deps.clock.now_utc(),
        )
        .await?;
    clear_input_dialog(ctx, press).await;
    let lang = applied.settings.language;
    if let Some(answer) = &ctx.callback {
        answer.notice(i18n::t(lang, Key::TemplateResetDone, &[]));
    }
    show_screen(
        ctx,
        press,
        &settings_text(lang, &applied.settings),
        settings_keyboard(lang, &applied.settings),
    )
    .await
    .map(|_| ())
}

/// Text input of the `SettingsTemplate` dialog: a valid text is saved in the
/// transaction that consumes the dialog and answered with a preview.
async fn template_input<S: Storage>(ctx: &Ctx<S>, input: DialogInput<'_>) -> Result<(), AppError> {
    tracing::debug!(event = "template_input", "template input received");
    let parsed = match input.content {
        Content::Text(text) => Template::parse(text),
        Content::Document(_) | Content::Other => Err(TemplateError::Empty),
    };
    let template = match parsed {
        Ok(template) => template,
        Err(error) => {
            tracing::debug!(
                event = "template_rejected",
                error_code = error.code(),
                "template rejected: {}",
                error.code()
            );
            let lang = ctx.lang().await;
            let text = Html::text(&template_error_text(lang, error));
            // The dialog stays: the user may answer again.
            return send_reply(ctx, input.message, &text, None).await;
        }
    };
    let target = message_target(input.message);
    let applied = {
        let deps = &ctx.deps;
        let now = deps.clock.now_utc();
        let mut tx = deps.db.begin().await.map_err(AppError::from_storage)?;
        dialog::consume(&mut tx, &input.dialog, now)
            .await
            .map_err(AppError::from_dialog)?;
        let applied = apply_template_in(
            &mut tx,
            &target,
            actor_user_id(&input.actor),
            Some(&template),
            &deps.chat_defaults,
            now,
        )
        .await
        .map_err(AppError::from_settings)?;
        Transaction::commit(tx)
            .await
            .map_err(AppError::from_storage)?;
        log_template(target.chat_id, true, &applied);
        applied
    };
    let lang = applied.settings.language;
    let today = ctx.deps.clock.now_utc().date_naive();
    let text = fit_screen(
        [true, false].map(|two| {
            Html::text(&i18n::t(lang, Key::TemplateSaved, &[]))
                .line(Html::new())
                .line(Html::text(&i18n::t(lang, Key::TemplatePreviewHeader, &[])))
                .line(render_preview(lang, Some(&template), today, two))
        }),
        || Html::text(&i18n::t(lang, Key::TemplateSaved, &[])),
    );
    send_reply(
        ctx,
        input.message,
        &text,
        Some(template_keyboard(lang, true)),
    )
    .await
}

/// Reply to an invalid template; the arguments name the placeholders
/// literally.
fn template_error_text(lang: Lang, error: TemplateError) -> String {
    match error {
        TemplateError::TooLong { max } => {
            i18n::t(lang, Key::TemplateErrTooLong, &[("max", &max.to_string())])
        }
        TemplateError::TooManyPlaceholders { max } => i18n::t(
            lang,
            Key::TemplateErrTooManyPlaceholders,
            &[("max", &max.to_string())],
        ),
        TemplateError::ForbiddenChar => i18n::t(lang, Key::TemplateErrForbiddenChar, &[]),
        TemplateError::UnknownPlaceholder => i18n::t(
            lang,
            Key::TemplateErrUnknownPlaceholder,
            &placeholder_args(),
        ),
        TemplateError::Empty => i18n::t(lang, Key::TemplateErrEmpty, &[]),
        TemplateError::RepeatedNames => {
            i18n::t(lang, Key::TemplateErrRepeatedNames, &[("names", "{names}")])
        }
        TemplateError::NamesInPerPerson => {
            i18n::t(lang, Key::TemplateErrNamesInPerPerson, &placeholder_args())
        }
    }
}

/// `(name, "{name}")` for every placeholder.
fn placeholder_args() -> [(&'static str, &'static str); 4] {
    [
        ("names", "{names}"),
        ("name", "{name}"),
        ("username", "{username}"),
        ("age", "{age}"),
    ]
}

/// Text of the greeting text screen, previewed for `today`. If it would
/// exceed [`MAX_MESSAGE_UTF16`], the preview and then the echo are dropped.
fn template_text(lang: Lang, template: Option<&Template>, today: NaiveDate) -> Html {
    let t = |key: Key| i18n::t(lang, key, &[]);
    let head = |echo: bool| {
        let title = Html::bold(&t(Key::TemplateTitle));
        match template {
            None => title.line(Html::text(&t(Key::TemplateCurrentStandard))),
            Some(template) if echo => title
                .line(Html::text(&t(Key::TemplateCurrentCustom)))
                .line(Html::text(template.as_str())),
            Some(_) => title.line(Html::text(&t(Key::SettingsTemplateCustom))),
        }
    };
    let help = || Html::text(&i18n::t(lang, Key::TemplateHelp, &placeholder_args()));
    let full = |echo: bool, two: bool| {
        head(echo)
            .line(Html::new())
            .line(Html::text(&t(Key::TemplatePreviewHeader)))
            .line(render_preview(lang, template, today, two))
            .line(Html::new())
            .line(help())
    };
    fit_screen(
        [full(true, true), full(true, false), full(false, false)],
        || head(false).line(Html::new()).line(help()),
    )
}

/// The first of `variants` that fits one message, otherwise `fallback`.
fn fit_screen<const N: usize>(variants: [Html; N], fallback: impl FnOnce() -> Html) -> Html {
    variants
        .into_iter()
        .find(|html| html.utf16_len() <= MAX_MESSAGE_UTF16)
        .unwrap_or_else(fallback)
}

/// A reminder for synthetic people rendered with `template`. `two` adds a
/// person without username and year to show an unknown age.
fn render_preview(lang: Lang, template: Option<&Template>, today: NaiveDate, two: bool) -> Html {
    let first = i18n::t(lang, Key::TemplateSampleName, &[]);
    let second = i18n::t(lang, Key::TemplateSampleSecondName, &[]);
    let mut items = vec![ReminderItem {
        name: &first,
        username: Some(preview_username(lang)),
        occurrence: today,
        age: Some(PREVIEW_AGE),
    }];
    if two {
        items.push(ReminderItem {
            name: &second,
            username: None,
            occurrence: today,
            age: None,
        });
    }
    render_reminder_with(lang, today, &items, template).unwrap_or_default()
}

/// Synthetic username of the preview, matching the language's sample name.
const fn preview_username(lang: Lang) -> &'static str {
    match lang {
        Lang::Ru => "ivan_ivanov",
        Lang::En => "john_smith",
    }
}

/// Keyboard of the greeting text screen.
fn template_keyboard(lang: Lang, custom: bool) -> InlineKeyboard {
    let mut keyboard = InlineKeyboard::new();
    if custom {
        keyboard = keyboard.row([InlineButton::new(
            i18n::t(lang, Key::TemplateButtonReset, &[]),
            CallbackData::TemplateReset,
        )]);
    }
    keyboard.row([back_button(lang)])
}

/// Removes a just started dialog whose screen failed; failures are only
/// logged.
async fn discard_dialog<S: Storage>(ctx: &Ctx<S>, active: &ActiveDialog) {
    let result = async {
        let mut tx = ctx.deps.db.begin().await.map_err(AppError::from_storage)?;
        dialog::consume(&mut tx, active, ctx.deps.clock.now_utc())
            .await
            .map_err(AppError::from_dialog)?;
        Transaction::commit(tx)
            .await
            .map_err(AppError::from_storage)?;
        Ok::<(), AppError>(())
    };
    if let Err(error) = result.await {
        log_cleanup_failure("dialog_discard_failed", &error);
    }
}

/// Logs a failed best-effort dialog cleanup.
fn log_cleanup_failure(event: &'static str, error: &AppError) {
    let error_code = match error {
        AppError::User(user) => user.code(),
        AppError::Internal(internal) => internal.context(),
    };
    tracing::warn!(
        event,
        error_code,
        "settings dialog cleanup failed: {error_code}"
    );
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use chrono::{Duration, NaiveDate, TimeZone, Utc};
    use teloxide::types::{ChatId, MessageId, Update, UserId};

    use super::*;
    use crate::dialog::DialogKey;
    use crate::handlers::guard;
    use crate::handlers::testkit::*;
    use crate::logging::LogFormat;
    use crate::schedule::engine::Engine;
    use crate::storage::ChangeLogRepository;
    use crate::telegram::callback::MAX_CALLBACK_DATA_LEN;
    use crate::telegram::errors::ApiError;
    use crate::telegram::fake::Method;
    use crate::telegram::{api::Markup, MemberStatus};

    const GROUP: i64 = -100_700;
    const ADMIN: u64 = 7_001;
    const ADMIN2: u64 = 7_002;
    const MEMBER: u64 = 7_003;
    const OWNER: u64 = 7_100;

    async fn admins(h: &Harness) {
        for (user, status) in [
            (ADMIN, MemberStatus::Administrator),
            (ADMIN2, MemberStatus::Administrator),
            (MEMBER, MemberStatus::Member),
        ] {
            h.fake
                .set_member_status(ChatId(GROUP), UserId(user), status);
        }
    }

    async fn journal(h: &Harness, chat: i64) -> Vec<String> {
        let mut conn = h.deps.db.session().await.unwrap();
        let mut rows = conn.list_changes_for_chat(chat, 100).await.unwrap();
        rows.reverse();
        rows.into_iter()
            .map(|row| row.action.as_str().to_owned())
            .collect()
    }

    fn press(update_id: u32, chat: serde_json::Value, from: u64, data: &CallbackData) -> Update {
        callback(update_id, chat, from, &data.encode())
    }

    /// Text and keyboard of the last edit or sent message, by call order.
    fn last_screen(h: &Harness) -> (String, Option<InlineKeyboard>) {
        let last = h
            .fake
            .calls()
            .into_iter()
            .rev()
            .find(|call| matches!(call.method, Method::SendText | Method::EditText))
            .expect("no screen shown");
        if last.method == Method::EditText {
            let edit = h.fake.edits().last().cloned().unwrap();
            (edit.text, edit.keyboard)
        } else {
            let message = h.fake.sent().last().cloned().unwrap();
            (message.text, keyboard_of(&message.options.markup))
        }
    }

    fn keyboard_of(markup: &Markup) -> Option<InlineKeyboard> {
        match markup {
            Markup::Inline(keyboard) => Some(keyboard.clone()),
            _ => None,
        }
    }

    fn answer_text(h: &Harness) -> (Option<String>, bool) {
        let answer = h.fake.callback_answers().last().cloned().unwrap();
        (answer.text, answer.alert)
    }

    fn has_button(keyboard: &InlineKeyboard, data: &CallbackData) -> bool {
        keyboard.buttons().any(|button| button.data() == data)
    }

    // --- screens (pure) ---

    fn sample() -> ChatSettings {
        ChatSettings {
            notifications_enabled: Some(true),
            timezone: Tz::Europe__Moscow,
            notify_minute: 600,
            feb29_policy: Feb29Policy::Feb28,
            language: Lang::Ru,
            offsets: crate::services::settings::OffsetSet::DEFAULT,
            custom_template: false,
        }
    }

    #[test]
    fn settings_screen_shows_every_setting_in_both_languages() {
        for lang in Lang::ALL {
            let text = settings_text(lang, &sample()).plain_text();
            assert!(text.contains("Europe/Moscow"), "{text}");
            assert!(text.contains("10:00"), "{text}");
            assert!(
                text.contains(&i18n::t(lang, Key::SettingsNotificationsOn, &[])),
                "{text}"
            );
            assert!(
                text.contains(&i18n::t(lang, Key::SettingsFeb28, &[])),
                "{text}"
            );
        }
        let off = ChatSettings {
            notifications_enabled: None,
            ..sample()
        };
        let text = settings_text(Lang::Ru, &off).plain_text();
        assert!(text.contains(&i18n::t(Lang::Ru, Key::SettingsNotificationsOff, &[])));
    }

    #[test]
    fn settings_keyboard_has_toggle_and_every_setting() {
        let on = settings_keyboard(Lang::Ru, &sample());
        assert!(has_button(&on, &CallbackData::NotificationsOff));
        assert!(!has_button(&on, &CallbackData::NotificationsOn));
        for data in [
            CallbackData::Timezone(None),
            CallbackData::NotifyTime(None),
            CallbackData::Feb29(Feb29Policy::Feb28),
            CallbackData::Feb29(Feb29Policy::Mar1),
            CallbackData::Language(Lang::Ru),
            CallbackData::Language(Lang::En),
            CallbackData::Menu,
        ] {
            assert!(has_button(&on, &data), "{data:?}");
        }
        for state in [None, Some(false)] {
            let off = settings_keyboard(
                Lang::En,
                &ChatSettings {
                    notifications_enabled: state,
                    ..sample()
                },
            );
            assert!(has_button(&off, &CallbackData::NotificationsOn));
        }
        let marked: Vec<&str> = on
            .buttons()
            .map(InlineButton::label)
            .filter(|label| label.starts_with(SELECTED))
            .collect();
        assert_eq!(marked.len(), 3, "{marked:?}");
    }

    #[test]
    fn timezone_keyboard_lists_popular_zones() {
        let keyboard = timezone_keyboard(Lang::Ru, Tz::Asia__Almaty);
        for (_, tz) in POPULAR_TIMEZONES {
            let data = CallbackData::Timezone(Some(TzCode::new(tz.name()).unwrap()));
            assert!(has_button(&keyboard, &data), "{}", tz.name());
        }
        assert!(has_button(&keyboard, &CallbackData::Settings));
        let marked: Vec<&str> = keyboard
            .buttons()
            .map(InlineButton::label)
            .filter(|label| label.starts_with(SELECTED))
            .collect();
        assert_eq!(
            marked,
            vec![format!(
                "{SELECTED}{}",
                i18n::t(Lang::Ru, Key::TzAlmaty, &[])
            )]
        );
    }

    #[test]
    fn time_keyboard_has_24_hours() {
        let keyboard = time_keyboard(Lang::Ru, 600);
        let times: HashSet<String> = keyboard
            .buttons()
            .filter_map(|button| match button.data() {
                CallbackData::NotifyTime(Some(time)) => Some(time.to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(times.len(), 24);
        assert!(times.contains("0000") && times.contains("2300"));
        assert!(has_button(&keyboard, &CallbackData::Settings));
        let marked: Vec<&str> = keyboard
            .buttons()
            .map(InlineButton::label)
            .filter(|label| label.starts_with(SELECTED))
            .collect();
        assert_eq!(marked, vec![format!("{SELECTED}10:00")]);
    }

    #[test]
    fn settings_callbacks_fit_64_bytes() {
        let keyboards = [
            settings_keyboard(Lang::Ru, &sample()),
            timezone_keyboard(Lang::Ru, Tz::UTC),
            time_keyboard(Lang::Ru, 0),
        ];
        for keyboard in keyboards {
            for button in keyboard.buttons() {
                let encoded = button.data().encode();
                assert!(encoded.len() <= MAX_CALLBACK_DATA_LEN, "{encoded}");
                assert_eq!(CallbackData::decode(&encoded).as_ref(), Ok(button.data()));
            }
        }
    }

    // --- callbacks through the tree ---

    #[tokio::test]
    async fn time_from_main_menu_takes_three_presses() {
        let h = Harness::new().await;
        admins(&h).await;
        let chat = group(GROUP);
        h.run(press(1, chat.clone(), ADMIN, &CallbackData::Settings))
            .await;
        let (_, keyboard) = last_screen(&h);
        assert!(has_button(
            &keyboard.unwrap(),
            &CallbackData::NotifyTime(None)
        ));
        h.run(press(
            2,
            chat.clone(),
            ADMIN,
            &CallbackData::NotifyTime(None),
        ))
        .await;
        let (_, keyboard) = last_screen(&h);
        let hour = CallbackData::NotifyTime(Some(HourMinute::new(8, 0).unwrap()));
        assert!(has_button(&keyboard.unwrap(), &hour));
        h.run(press(3, chat, ADMIN, &hour)).await;
        let row = h.chat_row(GROUP).await.unwrap();
        assert_eq!(row.notify_minute, 8 * 60);
        assert_eq!(journal(&h, GROUP).await, vec!["settings"]);
        let (text, _) = last_screen(&h);
        assert!(text.contains("08:00"), "{text}");
        // Every press answered exactly once, without an alert.
        let answers = h.fake.callback_answers();
        assert_eq!(answers.len(), 3);
        assert!(answers.iter().all(|answer| !answer.alert));
        assert_eq!(
            h.dialog(DialogKey::user(GROUP, ADMIN as i64)).await,
            Lookup::None
        );
    }

    #[tokio::test]
    async fn notifications_buttons_write_one_row_each_and_resume() {
        let h = Harness::new().await;
        admins(&h).await;
        h.ensure_chat(GROUP).await;
        // 12:00 UTC = 15:00 MSK, after the 10:00 slot: resume from today.
        h.run(press(
            1,
            group(GROUP),
            ADMIN,
            &CallbackData::NotificationsOn,
        ))
        .await;
        let row = h.chat_row(GROUP).await.unwrap();
        assert_eq!(row.notifications_enabled, Some(true));
        assert_eq!(
            row.last_processed_date,
            Some(NaiveDate::from_ymd_opt(2026, 1, 1).unwrap())
        );
        let (notice, alert) = answer_text(&h);
        assert!(!alert);
        assert!(notice.unwrap().contains("10:00"));
        let (_, keyboard) = last_screen(&h);
        assert!(has_button(
            &keyboard.unwrap(),
            &CallbackData::NotificationsOff
        ));
        h.run(press(
            2,
            group(GROUP),
            ADMIN,
            &CallbackData::NotificationsOff,
        ))
        .await;
        assert_eq!(
            h.chat_row(GROUP).await.unwrap().notifications_enabled,
            Some(false)
        );
        // A repeated press changes nothing and writes nothing.
        h.run(press(
            3,
            group(GROUP),
            ADMIN,
            &CallbackData::NotificationsOff,
        ))
        .await;
        assert_eq!(
            journal(&h, GROUP).await,
            vec!["notifications", "notifications"]
        );
        let mut conn = h.deps.db.pool().acquire().await.unwrap();
        let actors: Vec<Option<i64>> =
            sqlx::query_scalar("SELECT actor_user_id FROM change_log ORDER BY id")
                .fetch_all(&mut *conn)
                .await
                .unwrap();
        assert_eq!(actors, vec![Some(ADMIN as i64); 2]);
    }

    #[tokio::test]
    async fn feb29_language_and_timezone_buttons() {
        let h = Harness::new().await;
        admins(&h).await;
        let chat = group(GROUP);
        h.run(press(
            1,
            chat.clone(),
            ADMIN,
            &CallbackData::Feb29(Feb29Policy::Mar1),
        ))
        .await;
        h.run(press(
            2,
            chat.clone(),
            ADMIN,
            &CallbackData::Language(Lang::En),
        ))
        .await;
        let (text, _) = last_screen(&h);
        assert!(
            text.contains(&i18n::t(Lang::En, Key::SettingsTitle, &[])),
            "{text}"
        );
        let code = TzCode::new("Asia/Tashkent").unwrap();
        h.run(press(3, chat, ADMIN, &CallbackData::Timezone(Some(code))))
            .await;
        let row = h.chat_row(GROUP).await.unwrap();
        assert_eq!(row.feb29_policy, Feb29Policy::Mar1);
        assert_eq!(row.language, Lang::En);
        assert_eq!(row.timezone, Tz::Asia__Tashkent);
        assert_eq!(row.notifications_enabled, None);
        assert_eq!(
            journal(&h, GROUP).await,
            vec!["settings", "settings", "settings"]
        );
    }

    #[tokio::test]
    async fn member_cannot_change_settings() {
        let h = Harness::new().await;
        admins(&h).await;
        h.ensure_chat(GROUP).await;
        let before = h.chat_row(GROUP).await;
        for (index, data) in [
            CallbackData::Settings,
            CallbackData::NotificationsOn,
            CallbackData::NotifyTime(Some(HourMinute::new(7, 0).unwrap())),
            CallbackData::Language(Lang::En),
            CallbackData::Timezone(None),
        ]
        .iter()
        .enumerate()
        {
            h.run(press(index as u32 + 1, group(GROUP), MEMBER, data))
                .await;
            let (text, alert) = answer_text(&h);
            assert!(alert, "{data:?}");
            assert_eq!(
                text.as_deref(),
                Some(h.text(Lang::Ru, Key::AccessDenied).as_str())
            );
        }
        assert_eq!(h.chat_row(GROUP).await, before);
        assert!(journal(&h, GROUP).await.is_empty());
        assert_eq!(h.count("dialogs").await, 0);
    }

    #[tokio::test]
    async fn forged_buttons_are_stale_and_change_nothing() {
        let h = Harness::new().await;
        admins(&h).await;
        h.ensure_chat(GROUP).await;
        let before = h.chat_row(GROUP).await;
        let forged = [
            CallbackData::Timezone(Some(TzCode::new("Mars/Olympus").unwrap())),
            CallbackData::NotifyTime(Some(HourMinute::new(10, 3).unwrap())),
        ];
        for (index, data) in forged.iter().enumerate() {
            h.run(press(index as u32 + 1, group(GROUP), ADMIN, data))
                .await;
            let (text, alert) = answer_text(&h);
            assert!(alert, "{data:?}");
            assert_eq!(
                text.as_deref(),
                Some(h.text(Lang::Ru, Key::ButtonExpired).as_str())
            );
        }
        assert_eq!(h.chat_row(GROUP).await, before);
        assert!(journal(&h, GROUP).await.is_empty());
    }

    // --- free input ---

    /// Opens the input screen `data` as `user` and returns the prompt id.
    async fn open_input(
        h: &Harness,
        chat: serde_json::Value,
        user: u64,
        data: CallbackData,
    ) -> i32 {
        h.run(press(1, chat, user, &data)).await;
        let chat_id = h.fake.edits().last().unwrap().chat.0;
        match h.dialog(DialogKey::user(chat_id, user as i64)).await {
            Lookup::Active(active) => active.prompt_message_id.unwrap().0,
            other => panic!("no dialog: {other:?}"),
        }
    }

    #[tokio::test]
    async fn invalid_timezone_is_rejected_with_example() {
        let h = Harness::new().await;
        admins(&h).await;
        let prompt = open_input(&h, group(GROUP), ADMIN, CallbackData::Timezone(None)).await;
        // The prompt is the screen message itself: no extra message.
        assert_eq!(h.fake.call_count(Method::SendText), 0);
        assert_eq!(prompt, 5);
        h.run(reply(
            10,
            group(GROUP),
            user(ADMIN),
            "Mars/Olympus",
            prompt,
            bot_user(),
        ))
        .await;
        let sent = h.fake.sent();
        let last = sent.last().unwrap();
        assert_eq!(last.text, h.text(Lang::Ru, Key::SettingsTimezoneInvalid));
        assert!(last.text.contains("Europe/Moscow"));
        let row = h.chat_row(GROUP).await.unwrap();
        assert_eq!(row.timezone, Tz::Europe__Moscow);
        assert!(journal(&h, GROUP).await.is_empty());
        h.run(reply(
            11,
            group(GROUP),
            user(ADMIN),
            "utc+5:30",
            prompt,
            bot_user(),
        ))
        .await;
        assert_eq!(h.chat_row(GROUP).await.unwrap().timezone, Tz::Asia__Kolkata);
        assert_eq!(journal(&h, GROUP).await, vec!["settings"]);
        assert_eq!(
            h.dialog(DialogKey::user(GROUP, ADMIN as i64)).await,
            Lookup::None
        );
        let last = h.fake.sent().last().cloned().unwrap();
        assert!(last.text.contains("Asia/Kolkata"), "{}", last.text);
        assert!(keyboard_of(&last.options.markup).is_some());
    }

    #[tokio::test]
    async fn time_input_in_private_chat_with_five_minute_step() {
        let h = Harness::new().await;
        let chat = private(OWNER);
        open_input(&h, chat.clone(), OWNER, CallbackData::NotifyTime(None)).await;
        h.run(message(10, chat.clone(), user(OWNER), "07:03")).await;
        assert_eq!(
            h.fake.sent().last().unwrap().text,
            h.text(Lang::Ru, Key::SettingsTimeInvalid)
        );
        h.run(message(11, chat, user(OWNER), "7:35")).await;
        let owner = OWNER as i64;
        let row = h.chat_row(owner).await.unwrap();
        assert_eq!(row.notify_minute, 7 * 60 + 35);
        assert_eq!(journal(&h, owner).await, vec!["settings"]);
    }

    #[tokio::test]
    async fn another_admin_reply_does_not_change_timezone() {
        let h = Harness::new().await;
        admins(&h).await;
        let prompt = open_input(&h, group(GROUP), ADMIN, CallbackData::Timezone(None)).await;
        h.run(reply(
            10,
            group(GROUP),
            user(ADMIN2),
            "Asia/Tbilisi",
            prompt,
            bot_user(),
        ))
        .await;
        assert_eq!(
            h.chat_row(GROUP).await.unwrap().timezone,
            Tz::Europe__Moscow
        );
        assert!(journal(&h, GROUP).await.is_empty());
        assert!(h
            .dialog(DialogKey::user(GROUP, ADMIN as i64))
            .await
            .into_active()
            .is_some());
    }

    #[tokio::test]
    async fn back_to_settings_removes_pending_input_dialog() {
        let h = Harness::new().await;
        let chat = private(OWNER);
        open_input(&h, chat.clone(), OWNER, CallbackData::Timezone(None)).await;
        h.run(press(2, chat.clone(), OWNER, &CallbackData::Settings))
            .await;
        assert_eq!(
            h.dialog(DialogKey::user(OWNER as i64, OWNER as i64)).await,
            Lookup::None
        );
        h.run(message(10, chat, user(OWNER), "Asia/Tbilisi")).await;
        assert_eq!(
            h.chat_row(OWNER as i64).await.unwrap().timezone,
            Tz::Europe__Moscow
        );
        assert_eq!(
            h.fake.sent().last().unwrap().text,
            h.text(Lang::Ru, Key::UnknownInputPrivate)
        );
    }

    #[tokio::test]
    async fn failed_screen_discards_input_dialog() {
        let h = Harness::new().await;
        h.fake
            .fail_next(Method::EditText, None, ApiError::transient("network"), 1);
        h.run(press(
            1,
            private(OWNER),
            OWNER,
            &CallbackData::NotifyTime(None),
        ))
        .await;
        assert_eq!(h.count("dialogs").await, 0);
        let (_, alert) = answer_text(&h);
        assert!(alert);
    }

    // --- commands and aliases ---

    #[tokio::test]
    async fn settings_command_sends_screen() {
        let h = Harness::new().await;
        admins(&h).await;
        h.run(message(1, group(GROUP), user(ADMIN), "/settings"))
            .await;
        let sent = h.fake.sent();
        let last = sent.last().unwrap();
        assert!(last.text.contains(&h.text(Lang::Ru, Key::SettingsTitle)));
        assert_eq!(last.options.reply_to, Some(MessageId(101)));
        assert!(keyboard_of(&last.options.markup).is_some());
        // Reading settings must not create a chat row.
        assert!(h.chat_row(GROUP).await.is_none());
    }

    #[tokio::test]
    async fn active_and_disable_aliases_toggle_with_one_hint() {
        let h = Harness::new().await;
        admins(&h).await;
        h.run(message(1, group(GROUP), user(ADMIN), "/active"))
            .await;
        let row = h.chat_row(GROUP).await.unwrap();
        assert_eq!(row.notifications_enabled, Some(true));
        let texts: Vec<String> = h.fake.sent().into_iter().map(|m| m.text).collect();
        assert!(texts[0].contains("10:00") && texts[0].contains("Europe/Moscow"));
        assert_eq!(texts[1], h.text(Lang::Ru, Key::AliasHint));
        h.run(message(2, group(GROUP), user(ADMIN), "/disable"))
            .await;
        assert_eq!(
            h.chat_row(GROUP).await.unwrap().notifications_enabled,
            Some(false)
        );
        let texts: Vec<String> = h.fake.sent().into_iter().map(|m| m.text).collect();
        assert_eq!(texts.len(), 3, "{texts:?}");
        assert_eq!(texts[2], h.text(Lang::Ru, Key::SettingsDisabledNotice));
        assert_eq!(
            journal(&h, GROUP).await,
            vec!["notifications", "notifications"]
        );
    }

    #[tokio::test]
    async fn member_alias_is_refused_and_changes_nothing() {
        let h = Harness::new().await;
        admins(&h).await;
        h.ensure_chat(GROUP).await;
        h.run(message(1, group(GROUP), user(MEMBER), "/disable"))
            .await;
        assert_eq!(h.chat_row(GROUP).await.unwrap().notifications_enabled, None);
        assert!(journal(&h, GROUP).await.is_empty());
        assert_eq!(
            h.fake.sent().last().unwrap().text,
            h.text(Lang::Ru, Key::AccessDenied)
        );
    }

    #[tokio::test]
    async fn anonymous_admin_alias_journals_without_actor() {
        let h = Harness::new().await;
        h.run(anonymous_admin_message(1, GROUP, "/active")).await;
        assert_eq!(
            h.chat_row(GROUP).await.unwrap().notifications_enabled,
            Some(true)
        );
        let mut conn = h.deps.db.pool().acquire().await.unwrap();
        let actors: Vec<Option<i64>> = sqlx::query_scalar("SELECT actor_user_id FROM change_log")
            .fetch_all(&mut *conn)
            .await
            .unwrap();
        assert_eq!(actors, vec![None]);
    }

    // --- scheduler and logs ---

    #[tokio::test]
    async fn time_change_is_used_by_the_next_tick() {
        use crate::services::birthdays::{AddOutcome, DuplicatePolicy, NewRecord};
        let h = Harness::new().await;
        let owner = OWNER as i64;
        let target = ChatTarget {
            chat_id: owner,
            kind: crate::storage::chats::ChatKind::Private,
            language_code: Some("ru"),
        };
        // 2026-01-01 05:00 UTC = 08:00 MSK; a birthday today.
        let start = Utc.with_ymd_and_hms(2026, 1, 1, 5, 0, 0).unwrap();
        h.clock.set_utc(start);
        let record = NewRecord::parse_line("Qwzxv Zyxwvut, 01.01", 2026).unwrap();
        let outcome = h
            .deps
            .birthdays
            .add(&target, Some(owner), &record, DuplicatePolicy::Allow, start)
            .await
            .unwrap();
        assert!(matches!(outcome, AddOutcome::Added(_)));
        // Time 15:00: the 10:00 MSK tick at 07:30 UTC sends nothing.
        let at_15 = HourMinute::new(15, 0).unwrap();
        h.run(press(
            1,
            private(OWNER),
            OWNER,
            &CallbackData::NotifyTime(Some(at_15)),
        ))
        .await;
        let engine = Engine::new(h.deps.clone(), &crate::config::SchedulerConfig::default());
        let first = start + Duration::minutes(150);
        h.clock.set_utc(first);
        let sent_before = h.fake.sent().len();
        engine.tick(first).await.unwrap();
        assert_eq!(h.fake.sent().len(), sent_before);
        // Change to 10:00 (already past): the very next tick sends.
        let at_10 = HourMinute::new(10, 0).unwrap();
        h.run(press(
            2,
            private(OWNER),
            OWNER,
            &CallbackData::NotifyTime(Some(at_10)),
        ))
        .await;
        let next = first + Duration::minutes(1);
        h.clock.set_utc(next);
        let report = engine.tick(next).await.unwrap();
        assert_eq!(report.sent, 1, "{report:?}");
        assert!(h.fake.sent().last().unwrap().text.contains("Qwzxv"));
    }

    #[tokio::test]
    async fn settings_input_is_not_logged() {
        let (capture, _guard) = capture_logs(LogFormat::Json);
        let h = Harness::new().await;
        let chat = private(OWNER);
        open_input(&h, chat.clone(), OWNER, CallbackData::Timezone(None)).await;
        h.run(message(10, chat.clone(), user(OWNER), "Qwzxv/Zyxwvut"))
            .await;
        h.run(message(11, chat, user(OWNER), "Asia/Tbilisi")).await;
        let logs = capture.contents();
        assert!(!logs.contains("Qwzxv"), "{logs}");
        assert!(!logs.contains("Tbilisi"), "{logs}");
        assert!(logs.contains("settings_changed"), "{logs}");
    }

    #[tokio::test]
    async fn handle_callback_rejects_foreign_buttons() {
        let h = Harness::new().await;
        let update = press(1, private(OWNER), OWNER, &CallbackData::Menu);
        let query = match &update.kind {
            teloxide::types::UpdateKind::CallbackQuery(query) => query.clone(),
            other => panic!("not a callback: {other:?}"),
        };
        let result = std::sync::Mutex::new(None);
        guard(&update, &h.deps, |ctx| {
            let query = query.clone();
            let result = &result;
            async move {
                let p = Press::new(&query, ChatId(OWNER as i64), ChatKind::Private);
                let outcome = handle_callback(&ctx, &p, CallbackData::Upcoming).await;
                *result.lock().unwrap() = Some(matches!(
                    outcome,
                    Err(AppError::User(UserError::StaleButton))
                ));
                Ok(())
            }
        })
        .await
        .unwrap();
        assert_eq!(*result.lock().unwrap(), Some(true));
    }

    #[test]
    fn actor_user_id_of_actors() {
        assert_eq!(actor_user_id(&Actor::User(UserId(42))), Some(42));
        assert_eq!(actor_user_id(&Actor::AnonymousAdmin), None);
        assert_eq!(actor_user_id(&Actor::Unknown), None);
    }

    // --- "N days before" ---

    async fn offsets_of(h: &Harness, chat: i64) -> Vec<u8> {
        let mut conn = h.deps.db.session().await.unwrap();
        conn.get_chat_notify_offsets(chat).await.unwrap()
    }

    #[tokio::test]
    async fn offset_toggles_on_settings_screen_one_journal_row_each() {
        let h = Harness::new().await;
        admins(&h).await;
        let chat = group(GROUP);
        h.run(press(
            1,
            chat.clone(),
            ADMIN,
            &CallbackData::Advance(AdvanceDays::D3),
        ))
        .await;
        assert_eq!(offsets_of(&h, GROUP).await, vec![0, 3]);
        assert_eq!(journal(&h, GROUP).await, vec!["settings"]);
        let (text, keyboard) = last_screen(&h);
        assert!(
            text.contains("Напоминать: в день рождения, за 3 дня"),
            "{text}"
        );
        let keyboard = keyboard.unwrap();
        let marked: Vec<&str> = keyboard
            .buttons()
            .filter(|b| matches!(b.data(), CallbackData::Advance(_)))
            .map(InlineButton::label)
            .filter(|label| label.starts_with(SELECTED))
            .collect();
        assert_eq!(marked.len(), 2, "{marked:?}");
        assert_eq!(
            answer_text(&h).0,
            Some(h.text(Lang::Ru, Key::SettingsSaved))
        );
        h.run(press(
            2,
            chat.clone(),
            ADMIN,
            &CallbackData::Advance(AdvanceDays::D0),
        ))
        .await;
        assert_eq!(offsets_of(&h, GROUP).await, vec![3]);
        assert_eq!(journal(&h, GROUP).await, vec!["settings", "settings"]);
    }

    #[tokio::test]
    async fn last_offset_is_kept_with_alert() {
        let h = Harness::new().await;
        admins(&h).await;
        h.run(press(
            1,
            group(GROUP),
            ADMIN,
            &CallbackData::Advance(AdvanceDays::D0),
        ))
        .await;
        let (text, alert) = answer_text(&h);
        assert!(alert);
        assert_eq!(text, Some(h.text(Lang::Ru, Key::SettingsOffsetLast)));
        // Nothing written, not even the chat row.
        assert!(h.chat_row(GROUP).await.is_none());
        assert!(h.fake.edits().is_empty());
    }

    #[tokio::test]
    async fn member_cannot_toggle_offsets_or_template() {
        let h = Harness::new().await;
        admins(&h).await;
        for (id, data) in [
            CallbackData::Advance(AdvanceDays::D7),
            CallbackData::Template,
            CallbackData::TemplateReset,
        ]
        .into_iter()
        .enumerate()
        {
            h.run(press(id as u32 + 1, group(GROUP), MEMBER, &data))
                .await;
            let (text, alert) = answer_text(&h);
            assert!(alert, "{data:?}");
            assert_eq!(text, Some(h.text(Lang::Ru, Key::AccessDenied)));
        }
        assert!(h.chat_row(GROUP).await.is_none());
    }

    // --- greeting text ---

    #[test]
    fn template_screen_shows_standard_preview_and_placeholders() {
        let today = NaiveDate::from_ymd_opt(2026, 3, 18).unwrap();
        let text = template_text(Lang::Ru, None, today).plain_text();
        assert!(text.contains(&i18n::t(Lang::Ru, Key::TemplateCurrentStandard, &[])));
        assert!(
            text.contains("Иван Иванов (@ivan_ivanov) — 35 лет"),
            "{text}"
        );
        assert!(text.contains("Не забудьте поздравить"), "{text}");
        for token in ["{names}", "{name}", "{username}", "{age}"] {
            assert!(text.contains(token), "{token}: {text}");
        }
        let keyboard = template_keyboard(Lang::Ru, false);
        assert!(!has_button(&keyboard, &CallbackData::TemplateReset));
        assert!(has_button(&keyboard, &CallbackData::Settings));
        assert!(has_button(
            &template_keyboard(Lang::En, true),
            &CallbackData::TemplateReset
        ));
    }

    #[test]
    fn longest_template_screen_fits_one_message() {
        let today = NaiveDate::from_ymd_opt(2026, 3, 18).unwrap();
        // 1000 characters of 2 UTF-16 units each, with per-person placeholders.
        let long = format!("{{name}}{{age}}{}", "😀".repeat(987));
        let template = Template::parse(&long).unwrap();
        for lang in Lang::ALL {
            let text = template_text(lang, Some(&template), today);
            assert!(
                text.utf16_len() <= MAX_MESSAGE_UTF16,
                "{}",
                text.utf16_len()
            );
            let short = Template::parse("{name}, с днём рождения!").unwrap();
            let text = template_text(lang, Some(&short), today).plain_text();
            assert!(text.contains("{name}, с днём рождения!"), "{text}");
        }
    }

    #[test]
    fn every_template_error_has_a_text() {
        for error in [
            TemplateError::Empty,
            TemplateError::TooLong { max: 1000 },
            TemplateError::ForbiddenChar,
            TemplateError::UnknownPlaceholder,
            TemplateError::TooManyPlaceholders { max: 10 },
            TemplateError::RepeatedNames,
            TemplateError::NamesInPerPerson,
        ] {
            for lang in Lang::ALL {
                let text = template_error_text(lang, error);
                assert!(!text.contains("{max}"), "{text}");
            }
        }
        let unknown = template_error_text(Lang::Ru, TemplateError::UnknownPlaceholder);
        assert!(
            unknown.contains("{names}") && unknown.contains("{age}"),
            "{unknown}"
        );
    }

    #[tokio::test]
    async fn template_input_saves_with_preview_and_one_journal_row() {
        let h = Harness::new().await;
        admins(&h).await;
        let prompt = open_input(&h, group(GROUP), ADMIN, CallbackData::Template).await;
        let (screen, _) = last_screen(&h);
        assert!(
            screen.contains(&h.text(Lang::Ru, Key::TemplateTitle)),
            "{screen}"
        );
        h.run(reply(
            10,
            group(GROUP),
            user(ADMIN),
            "Привет, {nmae}",
            prompt,
            bot_user(),
        ))
        .await;
        let last = h.fake.sent().last().cloned().unwrap();
        assert_eq!(
            last.text,
            template_error_text(Lang::Ru, TemplateError::UnknownPlaceholder)
        );
        assert_eq!(h.chat_row(GROUP).await.unwrap().template, None);
        assert!(journal(&h, GROUP).await.is_empty());
        h.run(reply(
            11,
            group(GROUP),
            user(ADMIN),
            "Поздравляем {name}! Исполняется {age}",
            prompt,
            bot_user(),
        ))
        .await;
        assert_eq!(
            h.chat_row(GROUP).await.unwrap().template.as_deref(),
            Some("Поздравляем {name}! Исполняется {age}")
        );
        assert_eq!(journal(&h, GROUP).await, vec!["settings"]);
        assert_eq!(
            h.dialog(DialogKey::user(GROUP, ADMIN as i64)).await,
            Lookup::None
        );
        let last = h.fake.sent().last().cloned().unwrap();
        assert!(last.text.starts_with(&h.text(Lang::Ru, Key::TemplateSaved)));
        assert!(
            last.text
                .contains("Поздравляем Иван Иванов! Исполняется 35"),
            "{}",
            last.text
        );
        assert_eq!(last.options.reply_to, Some(MessageId(111)));
        let keyboard = keyboard_of(&last.options.markup).unwrap();
        assert!(has_button(&keyboard, &CallbackData::TemplateReset));
        h.run(press(12, group(GROUP), ADMIN, &CallbackData::Settings))
            .await;
        let (text, _) = last_screen(&h);
        assert!(
            text.contains(&h.text(Lang::Ru, Key::SettingsTemplateCustom)),
            "{text}"
        );
    }

    #[tokio::test]
    async fn reset_restores_standard_text_with_one_journal_row() {
        let h = Harness::new().await;
        let chat = private(OWNER);
        let owner = OWNER as i64;
        open_input(&h, chat.clone(), OWNER, CallbackData::Template).await;
        h.run(message(
            10,
            chat.clone(),
            user(OWNER),
            "С праздником, {names}!",
        ))
        .await;
        assert!(h.chat_row(owner).await.unwrap().template.is_some());
        h.run(press(11, chat.clone(), OWNER, &CallbackData::TemplateReset))
            .await;
        assert_eq!(h.chat_row(owner).await.unwrap().template, None);
        assert_eq!(journal(&h, owner).await, vec!["settings", "settings"]);
        assert_eq!(
            answer_text(&h).0,
            Some(h.text(Lang::Ru, Key::TemplateResetDone))
        );
        let (text, _) = last_screen(&h);
        assert!(
            text.contains(&h.text(Lang::Ru, Key::SettingsTemplateStandard)),
            "{text}"
        );
        h.run(press(12, chat, OWNER, &CallbackData::TemplateReset))
            .await;
        assert_eq!(journal(&h, owner).await.len(), 2);
    }

    #[tokio::test]
    async fn back_removes_pending_template_dialog() {
        let h = Harness::new().await;
        let chat = private(OWNER);
        open_input(&h, chat.clone(), OWNER, CallbackData::Template).await;
        h.run(press(2, chat.clone(), OWNER, &CallbackData::Settings))
            .await;
        assert_eq!(
            h.dialog(DialogKey::user(OWNER as i64, OWNER as i64)).await,
            Lookup::None
        );
        h.run(message(3, chat, user(OWNER), "{name}")).await;
        assert_eq!(h.chat_row(OWNER as i64).await.unwrap().template, None);
    }
}
