//! Callback router, main menu and the shared checks of inline buttons.
//!
//! Rights are checked before [`route`]; the router then checks that a
//! record belongs to the button's chat (a foreign and a deleted record look
//! the same) and matches confirmation buttons with a dialog. Flows consume
//! the dialog in their mutation transaction, so of two presses only one acts.
//! Nothing here answers the query itself or logs texts, names or ids.

use teloxide::types::{CallbackQuery, ChatId, Message, MessageId, User, UserId};

use super::{dialog_key, Ctx};
use crate::auth::actor::{actor_from_message, chat_kind};
use crate::auth::{Actor, ChatKind, Role, RoleLookup};
use crate::dialog::{
    self, ActiveDialog, AddStep, ConfirmRequest, Dialog, DialogError, DialogKind, RejectReason,
    StepRequirement,
};
use crate::error::{AppError, InternalError, UserError};
use crate::i18n::{self, Key, Lang};
use crate::storage::birthdays::Birthday;
use crate::storage::{BirthdayRepository, ChatRepository, Storage, Transaction};
use crate::telegram::errors::codes;
use crate::telegram::{CallbackData, Html, InlineButton, InlineKeyboard, SendOptions};

/// An allowed button press. The subject is always `query.from` and the chat
/// always `query.message.chat`, never data carried by the button.
#[derive(Debug, Clone, Copy)]
pub struct Press<'a> {
    /// The callback query.
    pub query: &'a CallbackQuery,
    /// Chat of the message with the button.
    pub chat: ChatId,
    /// Type of that chat.
    pub kind: ChatKind,
    /// The presser as an actor.
    pub actor: Actor,
    /// The message with the button, the target of screen transitions.
    pub message: Option<MessageId>,
}

impl<'a> Press<'a> {
    /// Builds the press of `query` under a message in `chat` of `kind`.
    pub fn new(query: &'a CallbackQuery, chat: ChatId, kind: ChatKind) -> Self {
        Self {
            query,
            chat,
            kind,
            actor: crate::auth::actor::actor_from_callback(query),
            message: query.message.as_ref().map(|message| message.id()),
        }
    }

    /// The account that pressed the button.
    pub fn presser(&self) -> &'a User {
        &self.query.from
    }

    /// `dialogs.user_id` of the presser, if the id fits.
    pub fn presser_id(&self) -> Option<i64> {
        i64::try_from(self.query.from.id.0).ok()
    }

    /// `true` in a group or supergroup, where anonymous admins exist.
    pub const fn is_group(&self) -> bool {
        match self.kind {
            ChatKind::Group | ChatKind::Supergroup => true,
            ChatKind::Private | ChatKind::Channel => false,
        }
    }
}

/// Record and dialog named by the button, verified by [`route`].
#[derive(Debug, Clone, Default)]
pub struct Checked {
    /// The record; it belongs to the press's chat.
    pub record: Option<Birthday>,
    /// The matched dialog; the flow consumes it in its mutation transaction.
    pub dialog: Option<ActiveDialog>,
}

/// Routes an authorized press: record → dialog → flow.
///
/// # Errors
///
/// Storage and Telegram failures; [`UserError::StaleButton`] for buttons
/// without a registered flow.
pub async fn route<S: Storage>(
    ctx: &Ctx<S>,
    press: &Press<'_>,
    data: CallbackData,
) -> Result<(), AppError> {
    tracing::debug!(event = "callback_route", op = op_code(&data));
    let Some(checked) = check_press(ctx, press, &data).await? else {
        return Ok(());
    };
    match data {
        CallbackData::Menu => show_menu(ctx, press).await,
        CallbackData::Add
        | CallbackData::AddSkip
        | CallbackData::AddSave
        | CallbackData::AddDuplicate => {
            super::flows::add::handle_button(ctx, press, data, checked).await
        }
        CallbackData::List { .. } => {
            super::flows::list::on_callback(ctx, press, data, checked).await
        }
        CallbackData::Card { .. }
        | CallbackData::Edit { .. }
        | CallbackData::Clear { .. }
        | CallbackData::Delete { .. }
        | CallbackData::DeleteConfirm { .. } => {
            super::flows::card::on_callback(ctx, press, data, checked).await
        }
        CallbackData::Settings
        | CallbackData::NotificationsOn
        | CallbackData::NotificationsOff
        | CallbackData::Timezone(_)
        | CallbackData::TimezoneOther
        | CallbackData::NotifyTime(_)
        | CallbackData::Feb29(_)
        | CallbackData::Language(_)
        | CallbackData::Advance(_)
        | CallbackData::Template
        | CallbackData::TemplateReset => super::flows::settings::handle_callback(ctx, press, data).await,
        CallbackData::Upcoming => super::flows::upcoming::on_callback(ctx, press, data, checked).await,
        CallbackData::ImportExport
        | CallbackData::Export(_)
        | CallbackData::Import
        | CallbackData::ImportTemplate
        | CallbackData::ImportConfirm { .. } => {
            super::flows::io::handle_button(ctx, press, data, checked).await
        }
        CallbackData::Forget | CallbackData::ForgetConfirm { .. } => {
            super::flows::forget::handle_callback(ctx, press, data, checked).await
        }
        // `v1:me` is the personal subscription, which has no flow yet.
        CallbackData::Me
        // `v1:cancel` is handled before the rights check.
        | CallbackData::Cancel => reject_unrouted(&data, checked),
    }
}

/// A press whose flow is not registered: "button expired".
fn reject_unrouted(data: &CallbackData, _checked: Checked) -> Result<(), AppError> {
    tracing::debug!(
        event = "callback_stale",
        error_code = "callback_unrouted",
        op = op_code(data)
    );
    Err(AppError::User(UserError::StaleButton))
}

/// Checks the record and the dialog named by the button. `None` means the
/// press was rejected and the alert is already set.
async fn check_press<S: Storage>(
    ctx: &Ctx<S>,
    press: &Press<'_>,
    data: &CallbackData,
) -> Result<Option<Checked>, AppError> {
    let record = match record_id(data) {
        Some(id) => match find_record(ctx, press.chat, id).await? {
            Some(record) => Some(record),
            None => {
                tracing::debug!(event = "callback_rejected", reason = "record_not_found");
                ctx.refuse(Key::RecordNotFound, &[]).await;
                return Ok(None);
            }
        },
        None => None,
    };
    let dialog = match confirmation_request(data) {
        Some(request) => match resolve_confirmation(ctx, press, &request).await? {
            Some(dialog) => Some(dialog),
            None => return Ok(None),
        },
        None => None,
    };
    Ok(Some(Checked { record, dialog }))
}

/// Record id carried by a button, if any.
pub const fn record_id(data: &CallbackData) -> Option<i64> {
    match data {
        CallbackData::Card { id, .. }
        | CallbackData::Edit { id, .. }
        | CallbackData::Clear { id, .. }
        | CallbackData::Delete { id }
        | CallbackData::DeleteConfirm { id, .. } => Some(*id),
        _ => None,
    }
}

/// The dialog a confirmation or wizard button must match: by nonce, or for
/// wizard buttons by kind and step. `None` for buttons without a dialog.
pub fn confirmation_request(data: &CallbackData) -> Option<ConfirmRequest<'_>> {
    let (kind, step, nonce, birthday_id) = match data {
        CallbackData::DeleteConfirm { id, nonce } => (
            DialogKind::DeleteConfirm,
            StepRequirement::Any,
            Some(nonce),
            Some(*id),
        ),
        CallbackData::ImportConfirm { nonce } => (
            DialogKind::ImportConfirm,
            StepRequirement::Any,
            Some(nonce),
            None,
        ),
        CallbackData::ForgetConfirm { nonce } => (
            DialogKind::ForgetConfirm,
            StepRequirement::Any,
            Some(nonce),
            None,
        ),
        CallbackData::AddSkip => (DialogKind::Add, StepRequirement::Optional, None, None),
        CallbackData::AddSave | CallbackData::AddDuplicate => (
            DialogKind::Add,
            StepRequirement::Exactly(AddStep::Confirm),
            None,
            None,
        ),
        _ => return None,
    };
    Some(ConfirmRequest {
        kind,
        step,
        nonce,
        birthday_id,
    })
}

/// Reads record `id` of `chat`; `None` if it is not in this chat, so a
/// button cannot reach a record of another chat.
///
/// # Errors
///
/// Storage failures.
async fn find_record<S: Storage>(
    ctx: &Ctx<S>,
    chat: ChatId,
    id: i64,
) -> Result<Option<Birthday>, AppError> {
    let mut conn = ctx
        .deps
        .db
        .session()
        .await
        .map_err(AppError::from_storage)?;
    conn.get_birthday(chat.0, id)
        .await
        .map_err(AppError::from_storage)
}

/// Matches a confirmation or wizard press with the presser's own dialog or,
/// in a group, the anonymous admins' dialog if the presser is an admin.
///
/// `None` means the press is rejected, nothing changed and the alert is
/// set. An unknown role is rejected (fail-closed).
///
/// # Errors
///
/// Storage failures.
pub async fn resolve_confirmation<S: Storage>(
    ctx: &Ctx<S>,
    press: &Press<'_>,
    request: &ConfirmRequest<'_>,
) -> Result<Option<ActiveDialog>, AppError> {
    let Some(presser) = press.presser_id() else {
        reject_confirmation(ctx, RejectReason::NoDialog).await;
        return Ok(None);
    };
    let found = {
        let mut conn = ctx
            .deps
            .db
            .session()
            .await
            .map_err(AppError::from_storage)?;
        dialog::resolve_confirmation(
            &mut conn,
            press.chat.0,
            presser,
            press.is_group(),
            request,
            ctx.deps.clock.now_utc(),
        )
        .await
        .map_err(AppError::from_dialog)?
    };
    let presser_is_admin = if found.needs_admin_check() {
        match lookup_role(ctx, press.chat, press.presser().id).await {
            RoleLookup::Known(role) => role.is_privileged(),
            RoleLookup::NotRequested => false,
            RoleLookup::Failed => {
                tracing::debug!(event = "callback_rejected", reason = "role_check_failed");
                ctx.refuse(Key::PermissionCheckFailed, &[]).await;
                return Ok(None);
            }
        }
    } else {
        false
    };
    match found.require_admin(presser_is_admin) {
        Ok(dialog) => Ok(Some(dialog)),
        Err(reason) => {
            reject_confirmation(ctx, reason).await;
            Ok(None)
        }
    }
}

/// Logs a rejected confirmation by its code and sets the alert.
async fn reject_confirmation<S: Storage>(ctx: &Ctx<S>, reason: RejectReason) {
    tracing::debug!(event = "callback_rejected", reason = reason.code());
    let key = match reason {
        RejectReason::Expired => Key::DialogExpired,
        RejectReason::NotAdmin => Key::AccessDenied,
        RejectReason::NoDialog
        | RejectReason::WrongKind
        | RejectReason::NonceMismatch
        | RejectReason::WrongTarget => Key::ButtonExpired,
    };
    ctx.refuse(key, &[]).await;
}

/// Role of `user` in `chat` through the role cache.
async fn lookup_role<S: Storage>(ctx: &Ctx<S>, chat: ChatId, user: UserId) -> RoleLookup {
    let lookup = ctx
        .deps
        .roles
        .lookup(ctx.deps.telegram.as_ref(), chat, user)
        .await;
    if lookup == RoleLookup::Failed {
        ctx.deps.maintainer.metrics.record_auth_retry_later();
    }
    lookup
}

/// Shows a screen in place of the pressed message, or as a new message if
/// it can no longer be edited. "Message is not modified" is a success.
///
/// # Errors
///
/// Other Telegram failures, as an internal error.
pub async fn show_screen<S: Storage>(
    ctx: &Ctx<S>,
    press: &Press<'_>,
    text: &Html,
    keyboard: InlineKeyboard,
) -> Result<(), AppError> {
    let telegram = &ctx.deps.telegram;
    if let Some(message) = press.message {
        match telegram
            .edit_text(press.chat, message, text, Some(keyboard.clone()))
            .await
        {
            Ok(()) => return Ok(()),
            Err(error) if error.code() == codes::MESSAGE_NOT_MODIFIED => return Ok(()),
            Err(error) if error.code() == codes::MESSAGE_CANT_BE_EDITED => {
                tracing::debug!(event = "screen_resent", error_code = error.code());
            }
            Err(error) => return Err(AppError::internal("callbacks.edit_screen", error)),
        }
    }
    telegram
        .send_text(press.chat, text, SendOptions::new().keyboard(keyboard))
        .await
        .map(|_| ())
        .map_err(|error| AppError::internal("callbacks.send_screen", error))
}

/// Text of the main menu.
fn menu_text(lang: Lang) -> Html {
    Html::bold(&i18n::t(lang, Key::MenuTitle, &[]))
}

/// Keyboard of the main menu; every management screen is at most two
/// presses away.
fn menu_keyboard(lang: Lang) -> InlineKeyboard {
    let button = |key: Key, data: CallbackData| InlineButton::new(i18n::t(lang, key, &[]), data);
    InlineKeyboard::new()
        .row([
            button(Key::MenuAdd, CallbackData::Add),
            button(Key::MenuList, CallbackData::List { page: 0 }),
        ])
        .row([
            button(Key::MenuUpcoming, CallbackData::Upcoming),
            button(Key::MenuSettings, CallbackData::Settings),
        ])
        .row([button(Key::MenuImportExport, CallbackData::ImportExport)])
}

/// `v1:menu`: the main menu in place of the pressed message.
async fn show_menu<S: Storage>(ctx: &Ctx<S>, press: &Press<'_>) -> Result<(), AppError> {
    let lang = ctx.lang().await;
    show_screen(ctx, press, &menu_text(lang), menu_keyboard(lang)).await
}

/// Whether an actor may manage the chat, for role-dependent `Read` commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManageStatus {
    /// Private chat owner, group creator or administrator, or anonymous admin.
    Manager,
    /// Any other member or actor.
    NotManager,
    /// `getChatMember` failed; treated as not a manager (fail-closed).
    Unknown,
}

/// Decides [`ManageStatus`] for `actor` in `chat`. The role usually comes
/// from the cache filled by the command's authorization.
pub async fn manage_status<S: Storage>(
    ctx: &Ctx<S>,
    chat: ChatId,
    kind: ChatKind,
    actor: &Actor,
) -> ManageStatus {
    match kind {
        ChatKind::Private => match actor {
            // Telegram delivers a private chat only from its owner; the
            // owner rule is checked again anyway.
            Actor::User(user) if i64::try_from(user.0).ok() == Some(chat.0) => {
                ManageStatus::Manager
            }
            Actor::User(_) | Actor::AnonymousAdmin | Actor::ForeignChannel | Actor::Unknown => {
                ManageStatus::NotManager
            }
        },
        ChatKind::Group | ChatKind::Supergroup => match actor {
            Actor::AnonymousAdmin => ManageStatus::Manager,
            Actor::User(user) => match lookup_role(ctx, chat, *user).await {
                RoleLookup::Known(role) => role_to_status(role),
                RoleLookup::NotRequested => ManageStatus::NotManager,
                RoleLookup::Failed => ManageStatus::Unknown,
            },
            Actor::ForeignChannel | Actor::Unknown => ManageStatus::NotManager,
        },
        ChatKind::Channel => ManageStatus::NotManager,
    }
}

const fn role_to_status(role: Role) -> ManageStatus {
    if role.is_privileged() {
        ManageStatus::Manager
    } else {
        ManageStatus::NotManager
    }
}

/// `/start`: the main menu for a manager, otherwise the short help, sent at
/// most once per notice interval. The deep-link payload is ignored.
///
/// # Errors
///
/// Telegram failures, as an internal error.
pub async fn start_command<S: Storage>(ctx: &Ctx<S>, message: &Message) -> Result<(), AppError> {
    let actor = actor_from_message(message);
    let kind = chat_kind(&message.chat);
    match manage_status(ctx, message.chat.id, kind, &actor).await {
        ManageStatus::Manager => {
            let lang = ctx.lang().await;
            let text = Html::text(&i18n::t(lang, Key::StartGreeting, &[]))
                .line(Html::new())
                .line(menu_text(lang));
            send_menu(ctx, message, kind, &text, lang).await
        }
        ManageStatus::NotManager | ManageStatus::Unknown => {
            ctx.refuse(Key::StartMemberHelp, &[]).await;
            Ok(())
        }
    }
}

/// `/menu`: the main menu for a manager, otherwise a hint, sent at most once
/// per notice interval.
///
/// # Errors
///
/// Telegram failures, as an internal error.
pub async fn menu_command<S: Storage>(ctx: &Ctx<S>, message: &Message) -> Result<(), AppError> {
    let actor = actor_from_message(message);
    let kind = chat_kind(&message.chat);
    match manage_status(ctx, message.chat.id, kind, &actor).await {
        ManageStatus::Manager => {
            let lang = ctx.lang().await;
            send_menu(ctx, message, kind, &menu_text(lang), lang).await
        }
        ManageStatus::NotManager => {
            ctx.refuse(Key::MenuMemberHint, &[]).await;
            Ok(())
        }
        ManageStatus::Unknown => {
            ctx.refuse(Key::PermissionCheckFailed, &[]).await;
            Ok(())
        }
    }
}

/// Sends `text` with the main menu; in a group as a reply to the command so
/// the menu is attributed to who asked.
async fn send_menu<S: Storage>(
    ctx: &Ctx<S>,
    message: &Message,
    kind: ChatKind,
    text: &Html,
    lang: Lang,
) -> Result<(), AppError> {
    let options = SendOptions::new().keyboard(menu_keyboard(lang));
    let options = match kind {
        ChatKind::Private => options,
        ChatKind::Group | ChatKind::Supergroup | ChatKind::Channel => options.reply_to(message.id),
    };
    ctx.deps
        .telegram
        .send_text(message.chat.id, text, options)
        .await
        .map(|_| ())
        .map_err(|error| AppError::internal("callbacks.send_menu", error))
}

/// Starts a dialog from a button with the presser as initiator.
///
/// The button's message belongs to the bot, so in a group the prompt is not
/// a reply but a selective `ForceReply` with a mention of the initiator. If
/// the prompt cannot be sent or its id stored, the dialog is removed so
/// nothing waits for input nobody can give.
///
/// # Errors
///
/// Storage and Telegram failures; [`DialogError::Gone`] if the dialog was
/// replaced while the prompt was on its way.
pub async fn start_button_dialog<S: Storage>(
    ctx: &Ctx<S>,
    press: &Press<'_>,
    dialog: Dialog,
    prompt: &Html,
) -> Result<ActiveDialog, AppError> {
    let key = dialog_key(press.chat, &press.actor).ok_or_else(|| {
        AppError::Internal(InternalError::message("callbacks.dialog_without_key"))
    })?;
    let deps = &ctx.deps;
    let presser = press.presser();
    let mut active = {
        let now = deps.clock.now_utc();
        let mut tx = deps.db.begin().await.map_err(AppError::from_storage)?;
        tx.ensure_chat(
            press.chat.0,
            press.kind.into(),
            presser.language_code.as_deref(),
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
    let (text, options) = if press.is_group() {
        (
            mention_initiator(presser)
                .and(Html::text(" "))
                .and(prompt.clone()),
            SendOptions::new().force_reply(),
        )
    } else {
        (prompt.clone(), SendOptions::new())
    };
    let sent = match deps.telegram.send_text(press.chat, &text, options).await {
        Ok(id) => id,
        Err(error) => {
            discard_dialog(ctx, &active).await;
            return Err(AppError::internal("callbacks.send_prompt", error));
        }
    };
    let stored = async {
        let mut tx = deps.db.begin().await.map_err(AppError::from_storage)?;
        match dialog::set_prompt(&mut tx, &mut active, sent, deps.clock.now_utc()).await {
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
        Ok(true) => {}
        Ok(false) => {
            tracing::debug!(event = "dialog_replaced_before_prompt");
            return Err(AppError::from_dialog(DialogError::Gone));
        }
        Err(error) => {
            discard_dialog(ctx, &active).await;
            return Err(error);
        }
    }
    tracing::debug!(
        event = "dialog_started",
        kind = active.dialog.kind().as_str(),
        from_button = true
    );
    Ok(active)
}

/// Mention of the initiator in a group prompt: `@username` makes the
/// selective `ForceReply` target that account; otherwise the first name.
fn mention_initiator(user: &User) -> Html {
    match user.username.as_deref() {
        Some(username) => Html::text(&format!("@{username}")),
        None => Html::text(&user.first_name),
    }
}

/// Removes a just started dialog after its prompt failed; failures are only
/// logged because the TTL removes the row anyway.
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
        tracing::warn!(
            event = "dialog_discard_failed",
            error_code = match &error {
                AppError::User(user) => user.code(),
                AppError::Internal(internal) => internal.context(),
            },
            "dialog without prompt could not be removed"
        );
    }
}

/// Stable operation code of a button for logs: never ids, nonces or user
/// input.
pub const fn op_code(data: &CallbackData) -> &'static str {
    match data {
        CallbackData::Menu => "menu",
        CallbackData::List { .. } => "list",
        CallbackData::Upcoming => "up",
        CallbackData::Card { .. } => "card",
        CallbackData::Edit { .. } => "edit",
        CallbackData::Clear { .. } => "clr",
        CallbackData::Delete { .. } => "del",
        CallbackData::DeleteConfirm { .. } => "dely",
        CallbackData::Add => "add",
        CallbackData::AddSkip => "add_skip",
        CallbackData::AddSave => "add_save",
        CallbackData::AddDuplicate => "add_dup",
        CallbackData::Cancel => "cancel",
        CallbackData::Settings => "set",
        CallbackData::NotificationsOn => "set_on",
        CallbackData::NotificationsOff => "set_off",
        CallbackData::Timezone(_) => "set_tz",
        CallbackData::TimezoneOther => "set_tzo",
        CallbackData::NotifyTime(_) => "set_time",
        CallbackData::Advance(_) => "set_adv",
        CallbackData::Feb29(_) => "set_f29",
        CallbackData::Template => "set_tpl",
        CallbackData::TemplateReset => "set_tpl_reset",
        CallbackData::Language(_) => "set_lang",
        CallbackData::ImportExport => "io",
        CallbackData::Export(_) => "exp",
        CallbackData::Import => "imp",
        CallbackData::ImportTemplate => "imp_tpl",
        CallbackData::ImportConfirm { .. } => "imp_ok",
        CallbackData::Forget => "fgt",
        CallbackData::ForgetConfirm { .. } => "fgt_y",
        CallbackData::Me => "me",
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use teloxide::types::{CallbackQueryId, Update, UpdateKind};

    use super::*;
    use crate::auth::{Action, AuthRequest};
    use crate::dialog::{DialogKey, Lookup};
    use crate::domain::{BirthDate, BirthdaySource, DayMonth, PersonName};
    use crate::handlers::guard;
    use crate::handlers::testkit::*;
    use crate::logging::LogFormat;
    use crate::storage::birthdays::NewBirthday;
    use crate::storage::sqlite::SqliteStorage;
    use crate::telegram::callback::MAX_CALLBACK_DATA_LEN;
    use crate::telegram::errors::ApiError;
    use crate::telegram::fake::{CallbackAnswer, Method};
    use crate::telegram::{api::Markup, MemberStatus, Nonce};

    const GROUP: i64 = -100_900;
    const OTHER_GROUP: i64 = -100_901;
    const ADMIN: u64 = 2_001;
    const ADMIN2: u64 = 2_002;
    const MEMBER: u64 = 2_003;
    const OWNER: u64 = 4_242;
    /// Synthetic record id that must never appear in logs.
    const PROBE_ID: i64 = 987_654_321;

    fn message_of(update: &Update) -> Message {
        match &update.kind {
            UpdateKind::Message(message) => message.clone(),
            _ => panic!("not a message"),
        }
    }

    fn query_of(update: &Update) -> CallbackQuery {
        match &update.kind {
            UpdateKind::CallbackQuery(query) => query.clone(),
            _ => panic!("not a callback query"),
        }
    }

    fn roles(h: &Harness) {
        h.fake
            .set_member_status(ChatId(GROUP), UserId(ADMIN), MemberStatus::Administrator);
        h.fake
            .set_member_status(ChatId(GROUP), UserId(ADMIN2), MemberStatus::Owner);
        h.fake
            .set_member_status(ChatId(GROUP), UserId(MEMBER), MemberStatus::Member);
    }

    async fn seed_record(h: &Harness, chat: i64) -> i64 {
        if h.chat_row(chat).await.is_none() {
            h.ensure_chat(chat).await;
        }
        let new = NewBirthday::from_input(
            PersonName::parse("Тестовый Персонаж").unwrap(),
            BirthDate::new(DayMonth::new(14, 3).unwrap(), None, 2026).unwrap(),
            None,
            None,
            BirthdaySource::Input,
            None,
            h.now(),
        );
        let mut tx = h.deps.db.begin().await.unwrap();
        let id = tx.insert_birthday(chat, &new, h.now()).await.unwrap();
        tx.commit().await.unwrap();
        id
    }

    fn answers(h: &Harness, update_id: u32) -> Vec<CallbackAnswer> {
        h.fake
            .callback_answers_for(&CallbackQueryId(format!("cbq{update_id}")))
    }

    /// The single answer of `update_id`, which must be an alert.
    fn single_alert(h: &Harness, update_id: u32) -> String {
        let answers = answers(h, update_id);
        assert_eq!(answers.len(), 1, "exactly one answer");
        assert!(answers[0].alert, "{answers:?}");
        answers[0].text.clone().unwrap_or_default()
    }

    fn text(key: Key) -> String {
        i18n::t(Lang::Ru, key, &[])
    }

    fn labels_and_data(keyboard: &InlineKeyboard) -> Vec<Vec<(String, String)>> {
        keyboard
            .rows()
            .iter()
            .map(|row| {
                row.iter()
                    .map(|b| (b.label().to_owned(), b.data().encode()))
                    .collect()
            })
            .collect()
    }

    fn pair(label: &str, data: &str) -> (String, String) {
        (label.to_owned(), data.to_owned())
    }

    // --- The main menu ----------------------------------------------------------

    #[test]
    fn menu_keyboard_snapshot() {
        assert_eq!(
            labels_and_data(&menu_keyboard(Lang::Ru)),
            vec![
                vec![
                    pair("➕ Добавить", "v1:add"),
                    pair("📋 Список", "v1:list:0")
                ],
                vec![
                    pair("🎂 Ближайшие", "v1:up"),
                    pair("⚙️ Настройки", "v1:set")
                ],
                vec![pair("📁 Импорт/экспорт", "v1:io")],
            ]
        );
        assert_eq!(
            labels_and_data(&menu_keyboard(Lang::En)),
            vec![
                vec![pair("➕ Add", "v1:add"), pair("📋 List", "v1:list:0")],
                vec![pair("🎂 Upcoming", "v1:up"), pair("⚙️ Settings", "v1:set")],
                vec![pair("📁 Import/export", "v1:io")],
            ]
        );
        assert_eq!(menu_text(Lang::Ru).render(), "<b>Главное меню</b>");
        assert_eq!(menu_text(Lang::En).plain_text(), "Main menu");
    }

    #[test]
    fn menu_reaches_every_screen_within_two_presses() {
        let keyboard = menu_keyboard(Lang::Ru);
        let data: Vec<&CallbackData> = keyboard.buttons().map(InlineButton::data).collect();
        for entry in [
            CallbackData::Add,
            CallbackData::List { page: 0 },
            CallbackData::Upcoming,
            CallbackData::Settings,
            CallbackData::ImportExport,
        ] {
            assert!(data.contains(&&entry), "{entry:?}");
        }
        for button in keyboard.buttons() {
            let encoded = button.data().encode();
            assert!(encoded.len() <= MAX_CALLBACK_DATA_LEN);
            assert_eq!(CallbackData::decode(&encoded).as_ref(), Ok(button.data()));
        }
    }

    #[tokio::test]
    async fn menu_button_edits_the_same_message() {
        let h = Harness::new().await;
        roles(&h);
        h.run(callback(1, group(GROUP), ADMIN, "v1:menu")).await;
        let edits = h.fake.edits();
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].chat, ChatId(GROUP));
        assert_eq!(edits[0].message_id, MessageId(5));
        assert_eq!(edits[0].text, text(Key::MenuTitle));
        assert_eq!(edits[0].keyboard, Some(menu_keyboard(Lang::Ru)));
        assert!(h.fake.sent().is_empty());
        let answers = answers(&h, 1);
        assert_eq!(answers.len(), 1);
        assert!(!answers[0].alert);
        assert_eq!(answers[0].text, None);
        // Reading creates no chat row.
        assert!(h.chat_row(GROUP).await.is_none());
    }

    #[tokio::test]
    async fn menu_button_of_private_owner_needs_no_role() {
        let h = Harness::new().await;
        let chat = i64::try_from(OWNER).unwrap();
        h.run(callback_from(
            1,
            private(OWNER),
            user_lang(OWNER, "en"),
            "v1:menu",
        ))
        .await;
        let edits = h.fake.edits();
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].chat, ChatId(chat));
        assert_eq!(edits[0].keyboard, Some(menu_keyboard(Lang::En)));
        assert_eq!(h.fake.get_chat_member_calls(), 0);
        assert_eq!(answers(&h, 1).len(), 1);
    }

    #[tokio::test]
    async fn menu_button_unchanged_message_is_quiet() {
        let h = Harness::new().await;
        roles(&h);
        h.fake.fail_next(
            Method::EditText,
            None,
            ApiError::permanent(codes::MESSAGE_NOT_MODIFIED),
            1,
        );
        h.run(callback(1, group(GROUP), ADMIN, "v1:menu")).await;
        assert!(h.fake.sent().is_empty());
        let answers = answers(&h, 1);
        assert_eq!(answers.len(), 1);
        assert!(!answers[0].alert);
    }

    #[tokio::test]
    async fn menu_button_on_uneditable_message_sends_the_menu() {
        let h = Harness::new().await;
        roles(&h);
        h.fake.fail_next(
            Method::EditText,
            None,
            ApiError::permanent(codes::MESSAGE_CANT_BE_EDITED),
            1,
        );
        h.run(callback(1, group(GROUP), ADMIN, "v1:menu")).await;
        let sent = h.fake.sent_to(ChatId(GROUP));
        assert_eq!(sent.len(), 1);
        assert_eq!(
            sent[0].options.markup,
            Markup::Inline(menu_keyboard(Lang::Ru))
        );
        assert_eq!(answers(&h, 1).len(), 1);
    }

    #[tokio::test]
    async fn menu_edit_failure_is_an_incident_alert() {
        let h = Harness::new().await;
        roles(&h);
        h.fake
            .fail_next(Method::EditText, None, ApiError::transient("network"), 1);
        h.run(callback(1, group(GROUP), ADMIN, "v1:menu")).await;
        let alert = single_alert(&h, 1);
        let prefix = text(Key::InternalError).replace("{incident_id}", "");
        assert!(alert.starts_with(&prefix), "{alert}");
        assert!(h.fake.sent().is_empty());
    }

    #[tokio::test]
    async fn member_menu_button_is_refused_without_edit() {
        let h = Harness::new().await;
        roles(&h);
        h.run(callback(1, group(GROUP), MEMBER, "v1:menu")).await;
        assert_eq!(single_alert(&h, 1), text(Key::AccessDenied));
        assert!(h.fake.edits().is_empty());
        assert!(h.fake.sent().is_empty());
    }

    // --- Record of the chat -----------------------------------------------------

    #[tokio::test]
    async fn record_of_another_chat_is_not_found() {
        let h = Harness::new().await;
        roles(&h);
        h.ensure_chat(GROUP).await;
        let foreign = seed_record(&h, OTHER_GROUP).await;
        let nonce = Nonce::from_bits(7);
        let presses = [
            format!("v1:card:{foreign}:0"),
            format!("v1:edit:{foreign}:name"),
            format!("v1:clr:{foreign}:year"),
            format!("v1:del:{foreign}"),
            format!("v1:dely:{foreign}:{}", nonce.as_str()),
        ];
        for (index, data) in presses.iter().enumerate() {
            let update_id = u32::try_from(index).unwrap() + 1;
            h.run(callback(update_id, group(GROUP), ADMIN, data)).await;
            assert_eq!(
                single_alert(&h, update_id),
                text(Key::RecordNotFound),
                "{data}"
            );
        }
        assert!(h.fake.edits().is_empty());
        assert!(h.fake.sent().is_empty());
        assert_eq!(h.count("birthdays").await, 1);
        assert_eq!(h.count("dialogs").await, 0);
    }

    #[tokio::test]
    async fn button_of_deleted_record_is_not_found() {
        let h = Harness::new().await;
        roles(&h);
        let id = seed_record(&h, GROUP).await;
        {
            let mut tx = h.deps.db.begin().await.unwrap();
            tx.delete_birthday(GROUP, id, None, h.now()).await.unwrap();
            tx.commit().await.unwrap();
        }
        h.run(callback(1, group(GROUP), ADMIN, &format!("v1:card:{id}:0")))
            .await;
        assert_eq!(single_alert(&h, 1), text(Key::RecordNotFound));
    }

    #[tokio::test]
    async fn record_of_the_chat_passes_to_the_flow() {
        let h = Harness::new().await;
        roles(&h);
        let id = seed_record(&h, GROUP).await;
        h.run(callback(1, group(GROUP), ADMIN, &format!("v1:card:{id}:0")))
            .await;
        let edits = h.fake.edits();
        assert_eq!(edits.len(), 1);
        assert!(edits[0].text.starts_with("Тестовый Персонаж"));
        let answers = answers(&h, 1);
        assert_eq!(answers.len(), 1);
        assert!(!answers[0].alert);
    }

    #[tokio::test]
    async fn rights_are_checked_before_the_record() {
        let h = Harness::new().await;
        roles(&h);
        // Rights are checked first, so a foreign id reveals nothing.
        let foreign = seed_record(&h, OTHER_GROUP).await;
        h.run(callback(
            1,
            group(GROUP),
            MEMBER,
            &format!("v1:del:{foreign}"),
        ))
        .await;
        assert_eq!(single_alert(&h, 1), text(Key::AccessDenied));
    }

    // --- Nonce and initiator ----------------------------------------------------

    #[tokio::test]
    async fn delete_confirmation_only_for_initiator_within_ttl() {
        let h = Harness::new().await;
        roles(&h);
        let id = seed_record(&h, GROUP).await;
        let other = seed_record(&h, GROUP).await;
        let key = DialogKey::user(GROUP, i64::try_from(ADMIN).unwrap());
        let active = h
            .start_dialog(key, Dialog::DeleteConfirm { birthday_id: id })
            .await;
        let stale = Nonce::from_bits(0x00AB_CDEF);
        assert_ne!(stale, active.nonce);
        let presses = [
            (ADMIN, format!("v1:dely:{id}:{}", stale.as_str())),
            (ADMIN2, format!("v1:dely:{id}:{}", active.nonce.as_str())),
            (ADMIN, format!("v1:dely:{other}:{}", active.nonce.as_str())),
        ];
        for (index, (presser, data)) in presses.iter().enumerate() {
            let update_id = u32::try_from(index).unwrap() + 1;
            h.run(callback(update_id, group(GROUP), *presser, data))
                .await;
            assert_eq!(
                single_alert(&h, update_id),
                text(Key::ButtonExpired),
                "{data}"
            );
        }
        assert_eq!(
            h.dialog(key).await.into_active().map(|d| d.nonce),
            Some(active.nonce)
        );
        h.clock.advance(Duration::from_secs(11 * 60));
        let data = format!("v1:dely:{id}:{}", active.nonce.as_str());
        h.run(callback(10, group(GROUP), ADMIN, &data)).await;
        assert_eq!(single_alert(&h, 10), text(Key::DialogExpired));
        assert_eq!(h.count("birthdays").await, 2);
        assert!(h.fake.edits().is_empty());
    }

    #[tokio::test]
    async fn matching_confirmation_is_handed_to_the_flow_unconsumed() {
        let h = Harness::new().await;
        roles(&h);
        let id = seed_record(&h, GROUP).await;
        let key = DialogKey::user(GROUP, i64::try_from(ADMIN).unwrap());
        let active = h
            .start_dialog(key, Dialog::DeleteConfirm { birthday_id: id })
            .await;
        let data = format!("v1:dely:{id}:{}", active.nonce.as_str());
        let update = callback(1, group(GROUP), ADMIN, &data);
        let query = query_of(&update);
        let expected = active.clone();
        guard(&update, &h.deps, |ctx| async move {
            let press = Press::new(&query, ChatId(GROUP), ChatKind::Supergroup);
            let data = CallbackData::decode(&data).unwrap();
            let checked = check_press(&ctx, &press, &data).await?.unwrap();
            assert_eq!(checked.record.map(|r| r.id), Some(id));
            assert_eq!(checked.dialog, Some(expected));
            Ok(())
        })
        .await
        .unwrap();
        // The router does not consume: the flow does, in its transaction.
        assert!(h.dialog(key).await.into_active().is_some());
        let answers = answers(&h, 1);
        assert_eq!(answers.len(), 1);
        assert!(!answers[0].alert);
    }

    /// Runs [`resolve_confirmation`] for `presser` with `data` in [`GROUP`].
    async fn resolve_as(
        h: &Harness,
        update_id: u32,
        presser: u64,
        data: &str,
    ) -> Option<DialogKey> {
        let update = callback(update_id, group(GROUP), presser, data);
        let query = query_of(&update);
        let data = CallbackData::decode(data).unwrap();
        let result = std::sync::Arc::new(std::sync::Mutex::new(None));
        let out = result.clone();
        guard(&update, &h.deps, |ctx| async move {
            let press = Press::new(&query, ChatId(GROUP), ChatKind::Supergroup);
            let request = confirmation_request(&data).unwrap();
            let found = resolve_confirmation(&ctx, &press, &request).await?;
            *out.lock().unwrap() = found.map(|d| d.key);
            Ok(())
        })
        .await
        .unwrap();
        let key = *result.lock().unwrap();
        key
    }

    #[tokio::test]
    async fn anonymous_admin_dialog_accepts_admins_only() {
        let h = Harness::new().await;
        roles(&h);
        h.ensure_chat(GROUP).await;
        let anonymous = DialogKey::anonymous_admin(GROUP);
        let active = h.start_dialog(anonymous, Dialog::ForgetConfirm).await;
        let data = format!("v1:fgt:y:{}", active.nonce.as_str());

        assert_eq!(resolve_as(&h, 1, ADMIN, &data).await, Some(anonymous));
        assert_eq!(answers(&h, 1).len(), 1);
        assert!(!answers(&h, 1)[0].alert);
        // Defence in depth: the rights check before the router refuses it
        // already.
        assert_eq!(resolve_as(&h, 2, MEMBER, &data).await, None);
        assert_eq!(single_alert(&h, 2), text(Key::AccessDenied));
        const FRESH: u64 = 2_099;
        h.fake.fail_always(
            Method::GetChatMember,
            Some(ChatId(GROUP)),
            ApiError::transient("server_error"),
        );
        assert_eq!(resolve_as(&h, 3, FRESH, &data).await, None);
        assert_eq!(single_alert(&h, 3), text(Key::PermissionCheckFailed));
        let stale = format!("v1:fgt:y:{}", Nonce::from_bits(3).as_str());
        assert_eq!(resolve_as(&h, 4, ADMIN, &stale).await, None);
        assert_eq!(single_alert(&h, 4), text(Key::ButtonExpired));
        assert!(h.dialog(anonymous).await.into_active().is_some());
    }

    #[tokio::test]
    async fn wizard_buttons_match_kind_and_step() {
        let h = Harness::new().await;
        roles(&h);
        h.ensure_chat(GROUP).await;
        let key = DialogKey::user(GROUP, i64::try_from(ADMIN).unwrap());
        let draft = dialog::AddDraft::default();
        h.start_dialog(key, Dialog::Add(AddStep::Name, draft.clone()))
            .await;
        assert_eq!(resolve_as(&h, 1, ADMIN, "v1:add:save").await, None);
        assert_eq!(single_alert(&h, 1), text(Key::ButtonExpired));
        assert_eq!(resolve_as(&h, 2, ADMIN, "v1:add:skip").await, None);
        h.start_dialog(key, Dialog::Add(AddStep::Year, draft.clone()))
            .await;
        assert_eq!(resolve_as(&h, 3, ADMIN, "v1:add:skip").await, Some(key));
        h.start_dialog(key, Dialog::Add(AddStep::Confirm, draft))
            .await;
        assert_eq!(resolve_as(&h, 4, ADMIN, "v1:add:dup").await, Some(key));
        assert_eq!(resolve_as(&h, 5, ADMIN2, "v1:add:save").await, None);
    }

    #[test]
    fn buttons_with_record_and_dialog() {
        let nonce = Nonce::from_bits(1);
        assert_eq!(record_id(&CallbackData::Card { id: 3, page: 1 }), Some(3));
        assert_eq!(
            record_id(&CallbackData::DeleteConfirm { id: 4, nonce }),
            Some(4)
        );
        assert_eq!(record_id(&CallbackData::Menu), None);
        assert_eq!(record_id(&CallbackData::List { page: 2 }), None);
        let confirm = CallbackData::DeleteConfirm { id: 4, nonce };
        let request = confirmation_request(&confirm).unwrap();
        assert_eq!(request.kind, DialogKind::DeleteConfirm);
        assert_eq!(request.birthday_id, Some(4));
        assert_eq!(request.nonce, Some(&nonce));
        assert!(confirmation_request(&CallbackData::Delete { id: 4 }).is_none());
        assert!(confirmation_request(&CallbackData::Add).is_none());
        assert_eq!(
            confirmation_request(&CallbackData::AddSave).map(|r| r.step),
            Some(StepRequirement::Exactly(AddStep::Confirm))
        );
    }

    // --- /start and /menu -------------------------------------------------------

    async fn run_command<F, Fut>(h: &Harness, update: Update, f: F)
    where
        F: FnOnce(Ctx<SqliteStorage>, Message) -> Fut,
        Fut: std::future::Future<Output = Result<(), AppError>>,
    {
        let message = message_of(&update);
        guard(&update, &h.deps, |ctx| f(ctx, message))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn start_in_private_shows_greeting_and_menu() {
        let h = Harness::new().await;
        let chat = i64::try_from(OWNER).unwrap();
        let update = message(1, private(OWNER), user(OWNER), "/start");
        run_command(
            &h,
            update,
            |ctx, m| async move { start_command(&ctx, &m).await },
        )
        .await;
        let sent = h.fake.sent_to(ChatId(chat));
        assert_eq!(sent.len(), 1);
        assert!(
            sent[0].text.starts_with(&text(Key::StartGreeting)),
            "{}",
            sent[0].text
        );
        assert!(
            sent[0].text.ends_with(&text(Key::MenuTitle)),
            "{}",
            sent[0].text
        );
        assert_eq!(
            sent[0].options.markup,
            Markup::Inline(menu_keyboard(Lang::Ru))
        );
        assert_eq!(sent[0].options.reply_to, None);
        assert_eq!(h.fake.get_chat_member_calls(), 0);
    }

    #[tokio::test]
    async fn menu_of_group_admin_is_a_reply_with_the_keyboard() {
        let h = Harness::new().await;
        roles(&h);
        let update = message(1, group(GROUP), user(ADMIN), "/menu");
        run_command(
            &h,
            update,
            |ctx, m| async move { menu_command(&ctx, &m).await },
        )
        .await;
        let sent = h.fake.sent_to(ChatId(GROUP));
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].text, text(Key::MenuTitle));
        assert_eq!(
            sent[0].options.markup,
            Markup::Inline(menu_keyboard(Lang::Ru))
        );
        assert_eq!(sent[0].options.reply_to, Some(MessageId(101)));
        assert!(h.chat_row(GROUP).await.is_none(), "no chat row");
    }

    #[tokio::test]
    async fn menu_of_anonymous_admin_needs_no_role_lookup() {
        let h = Harness::new().await;
        let update = anonymous_admin_message(1, GROUP, "/menu");
        run_command(
            &h,
            update,
            |ctx, m| async move { menu_command(&ctx, &m).await },
        )
        .await;
        let sent = h.fake.sent_to(ChatId(GROUP));
        assert_eq!(sent.len(), 1);
        assert_eq!(
            sent[0].options.markup,
            Markup::Inline(menu_keyboard(Lang::Ru))
        );
        assert_eq!(h.fake.get_chat_member_calls(), 0);
    }

    #[tokio::test]
    async fn start_of_group_admin_shows_greeting_and_menu_as_reply() {
        let h = Harness::new().await;
        roles(&h);
        let cases = [
            (message(1, group(GROUP), user(ADMIN), "/start"), 101, 1),
            (anonymous_admin_message(2, GROUP, "/start"), 102, 0),
        ];
        for (update, command_id, role_lookups) in cases {
            h.fake.clear_records();
            run_command(
                &h,
                update,
                |ctx, m| async move { start_command(&ctx, &m).await },
            )
            .await;
            let sent = h.fake.sent_to(ChatId(GROUP));
            assert_eq!(sent.len(), 1, "{command_id}");
            assert!(
                sent[0].text.starts_with(&text(Key::StartGreeting)),
                "{}",
                sent[0].text
            );
            assert_eq!(
                sent[0].options.markup,
                Markup::Inline(menu_keyboard(Lang::Ru))
            );
            assert_eq!(sent[0].options.reply_to, Some(MessageId(command_id)));
            assert_eq!(h.fake.get_chat_member_calls(), role_lookups, "{command_id}");
        }
    }

    #[tokio::test]
    async fn member_start_gets_short_help_without_menu() {
        let h = Harness::new().await;
        roles(&h);
        let update = message(1, group(GROUP), user(MEMBER), "/start");
        run_command(
            &h,
            update,
            |ctx, m| async move { start_command(&ctx, &m).await },
        )
        .await;
        let sent = h.fake.sent_to(ChatId(GROUP));
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].text, text(Key::StartMemberHelp));
        assert_eq!(sent[0].options.markup, Markup::None);
    }

    #[tokio::test]
    async fn member_menu_gets_hint_at_most_once_a_minute() {
        let h = Harness::new().await;
        roles(&h);
        for id in 1..=2 {
            let update = message(id, group(GROUP), user(MEMBER), "/menu");
            run_command(
                &h,
                update,
                |ctx, m| async move { menu_command(&ctx, &m).await },
            )
            .await;
        }
        let sent = h.fake.sent_to(ChatId(GROUP));
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].text, text(Key::MenuMemberHint));
        assert_eq!(sent[0].options.markup, Markup::None);
        h.fake
            .set_member_status(ChatId(GROUP), UserId(MEMBER + 10), MemberStatus::Restricted);
        let update = message(3, group(GROUP), user(MEMBER + 10), "/menu");
        run_command(
            &h,
            update,
            |ctx, m| async move { menu_command(&ctx, &m).await },
        )
        .await;
        let sent = h.fake.sent_to(ChatId(GROUP));
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[1].text, text(Key::MenuMemberHint));
    }

    #[tokio::test]
    async fn menu_with_failed_role_check_shows_no_menu() {
        let h = Harness::new().await;
        h.fake.fail_always(
            Method::GetChatMember,
            None,
            ApiError::transient("server_error"),
        );
        let update = message(1, group(GROUP), user(ADMIN), "/menu");
        run_command(
            &h,
            update,
            |ctx, m| async move { menu_command(&ctx, &m).await },
        )
        .await;
        let update = message(2, group(GROUP), user(ADMIN2), "/start");
        run_command(
            &h,
            update,
            |ctx, m| async move { start_command(&ctx, &m).await },
        )
        .await;
        let sent = h.fake.sent_to(ChatId(GROUP));
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].text, text(Key::PermissionCheckFailed));
        assert_eq!(sent[1].text, text(Key::StartMemberHelp));
        assert!(sent.iter().all(|m| m.options.markup == Markup::None));
    }

    #[tokio::test]
    async fn menu_role_comes_from_the_cache_of_authorize() {
        let h = Harness::new().await;
        roles(&h);
        let update = message(1, group(GROUP), user(ADMIN), "/menu");
        run_command(&h, update, |ctx, m| async move {
            let request = AuthRequest {
                chat_id: m.chat.id,
                kind: chat_kind(&m.chat),
                actor: actor_from_message(&m),
                action: Action::Read,
                is_maintainer: false,
            };
            assert!(ctx.authorize(&request).await.is_allowed());
            menu_command(&ctx, &m).await
        })
        .await;
        assert_eq!(h.fake.get_chat_member_calls(), 1);
        assert_eq!(h.fake.sent_to(ChatId(GROUP)).len(), 1);
    }

    // --- Dialogs started from a button -------------------------------------------

    async fn start_from_button(
        h: &Harness,
        update: Update,
        chat: ChatId,
        kind: ChatKind,
    ) -> Result<ActiveDialog, AppError> {
        let query = query_of(&update);
        let result = std::sync::Arc::new(std::sync::Mutex::new(None));
        let out = result.clone();
        guard(&update, &h.deps, |ctx| async move {
            let press = Press::new(&query, chat, kind);
            let started =
                start_button_dialog(&ctx, &press, Dialog::SettingsTz, &Html::text("prompt")).await;
            *out.lock().unwrap() = Some(started);
            Ok(())
        })
        .await
        .unwrap();
        let started = result.lock().unwrap().take().unwrap();
        started
    }

    #[tokio::test]
    async fn group_button_dialog_mentions_initiator_with_force_reply() {
        let h = Harness::new().await;
        let mut from = user_lang(ADMIN, "en");
        from["username"] = "admin_tester".into();
        let update = callback_from(1, group(GROUP), from, "v1:add");
        let active = start_from_button(&h, update, ChatId(GROUP), ChatKind::Supergroup)
            .await
            .unwrap();
        let sent = h.fake.sent_to(ChatId(GROUP));
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].text, "@admin_tester prompt");
        assert_eq!(sent[0].options.markup, Markup::ForceReply);
        assert_eq!(sent[0].options.reply_to, None, "not a reply to the bot");
        let key = DialogKey::user(GROUP, i64::try_from(ADMIN).unwrap());
        let stored = h.dialog(key).await.into_active().unwrap();
        assert_eq!(stored.prompt_message_id, Some(sent[0].message_id));
        assert_eq!(stored.nonce, active.nonce);
        // The chat row is created lazily with the presser's language.
        assert_eq!(h.chat_row(GROUP).await.unwrap().language, Lang::En);
    }

    #[tokio::test]
    async fn button_dialog_without_username_names_initiator_escaped() {
        let h = Harness::new().await;
        let mut from = user(ADMIN);
        from["first_name"] = "<b>Qw&zx</b>".into();
        let update = callback_from(1, group(GROUP), from, "v1:add");
        start_from_button(&h, update, ChatId(GROUP), ChatKind::Supergroup)
            .await
            .unwrap();
        let sent = h.fake.sent_to(ChatId(GROUP));
        assert_eq!(sent[0].text, "<b>Qw&zx</b> prompt");
        assert!(
            sent[0].html.starts_with("&lt;b&gt;Qw&amp;zx&lt;/b&gt;"),
            "{}",
            sent[0].html
        );
        assert_eq!(sent[0].options.markup, Markup::ForceReply);
    }

    #[tokio::test]
    async fn private_button_dialog_prompt_is_plain() {
        let h = Harness::new().await;
        let chat = ChatId(i64::try_from(OWNER).unwrap());
        let update = callback(1, private(OWNER), OWNER, "v1:add");
        start_from_button(&h, update, chat, ChatKind::Private)
            .await
            .unwrap();
        let sent = h.fake.sent_to(chat);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].text, "prompt");
        assert_eq!(sent[0].options, SendOptions::new());
    }

    #[tokio::test]
    async fn failed_button_prompt_discards_the_dialog() {
        let h = Harness::new().await;
        h.fake
            .fail_next(Method::SendText, None, ApiError::transient("network"), 1);
        let update = callback(1, group(GROUP), ADMIN, "v1:add");
        let result = start_from_button(&h, update, ChatId(GROUP), ChatKind::Supergroup).await;
        assert!(matches!(result, Err(AppError::Internal(_))), "{result:?}");
        assert!(matches!(
            h.dialog(DialogKey::user(GROUP, i64::try_from(ADMIN).unwrap()))
                .await,
            Lookup::None
        ));
    }

    // --- No personal data in logs -----------------------------------------------

    #[tokio::test]
    async fn router_logs_codes_not_ids_or_nonces() {
        let h = Harness::new().await;
        roles(&h);
        let nonce = Nonce::from_bits(0x0F0F_0F0F);
        let (capture, _guard) = capture_logs(LogFormat::Text);
        h.run(callback(
            1,
            group(GROUP),
            ADMIN,
            &format!("v1:card:{PROBE_ID}:0"),
        ))
        .await;
        h.run(callback(
            2,
            group(GROUP),
            ADMIN,
            &format!("v1:fgt:y:{}", nonce.as_str()),
        ))
        .await;
        let logs = capture.contents();
        assert!(logs.contains("callback_route"), "{logs}");
        assert!(logs.contains("record_not_found"), "{logs}");
        assert!(logs.contains("no_dialog"), "{logs}");
        assert!(!logs.contains(&PROBE_ID.to_string()), "{logs}");
        assert!(!logs.contains(nonce.as_str()), "{logs}");
        assert!(!logs.contains(USER_NAME), "{logs}");
    }
}
