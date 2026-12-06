//! Messages that are not commands: dialog input, the `/help` hint and
//! silence.
//!
//! In a group only a reply to the bot's message is looked at, so ordinary
//! traffic costs no quota, storage or Telegram call. Input reaches only the
//! dialog of its own author, and in a group only as a reply to the current
//! prompt. Text is never interpreted on its own.

use teloxide::types::{Document, Me, Message};

use super::{dialog_key, Ctx};
use crate::auth::actor::{actor_from_message, chat_kind};
use crate::auth::{Action, Actor, AuthRequest, ChatKind, Decision};
use crate::dialog::{
    self, ActiveDialog, Dialog, DialogError, DialogKind, InputContext, InputDecision,
    InputExpectation,
};
use crate::error::{AppError, InternalError, UserError};
use crate::i18n::Key;
use crate::storage::{ChatRepository, Storage, Transaction};
use crate::telegram::{Html, SendOptions};

/// Content of a message passed to a dialog step. `Debug` hides the text.
#[derive(Clone, Copy)]
pub enum Content<'a> {
    /// A text message.
    Text(&'a str),
    /// A document (an import file).
    Document(&'a Document),
    /// Anything else (a sticker, a photo, …).
    Other,
}

impl std::fmt::Debug for Content<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Text(_) => "Text(..)",
            Self::Document(_) => "Document(..)",
            Self::Other => "Other",
        })
    }
}

impl<'a> Content<'a> {
    /// Classifies `message`.
    pub fn of(message: &'a Message) -> Self {
        if let Some(text) = message.text() {
            Self::Text(text)
        } else if let Some(document) = message.document() {
            Self::Document(document)
        } else {
            Self::Other
        }
    }

    /// `true` if the content is what a step expecting `expected` takes.
    const fn is_accepted_by(&self, expected: InputExpectation) -> bool {
        matches!(
            (self, expected),
            (Self::Text(_), InputExpectation::Text)
                | (Self::Document(_), InputExpectation::Document)
        )
    }
}

/// Input for the current step of a live dialog, after the rights check.
#[derive(Debug)]
pub struct DialogInput<'a> {
    /// The dialog with its key, nonce and prompt.
    pub dialog: ActiveDialog,
    /// The message carrying the input.
    pub message: &'a Message,
    /// Its content.
    pub content: Content<'a>,
    /// Who sent it.
    pub actor: Actor,
}

/// `true` when the message is meant for the bot: any private message, or a
/// reply to the bot in a group. No storage access.
pub fn is_addressed(message: &Message, me: &Me) -> bool {
    match chat_kind(&message.chat) {
        ChatKind::Private => true,
        ChatKind::Group | ChatKind::Supergroup => is_reply_to_bot(message, me),
        ChatKind::Channel => false,
    }
}

fn is_reply_to_bot(message: &Message, me: &Me) -> bool {
    message
        .reply_to_message()
        .and_then(|replied| replied.from.as_ref())
        .is_some_and(|author| author.id == me.id)
}

fn is_command_like(message: &Message) -> bool {
    message.text().is_some_and(|text| text.starts_with('/'))
}

/// The action whose rights dialog input needs.
const fn dialog_action(kind: DialogKind) -> Action {
    match kind {
        DialogKind::Add | DialogKind::Edit | DialogKind::DeleteConfirm => Action::Mutate,
        DialogKind::ImportWait | DialogKind::ImportConfirm => Action::Import,
        DialogKind::SettingsTz | DialogKind::SettingsTime | DialogKind::SettingsTemplate => {
            Action::Settings
        }
        DialogKind::ForgetConfirm => Action::Forget,
    }
}

/// Handles a message that did not parse as a command.
///
/// # Errors
///
/// Storage and Telegram failures.
pub async fn handle<S: Storage>(ctx: &Ctx<S>, message: &Message, me: &Me) -> Result<(), AppError> {
    if !is_addressed(message, me) {
        return Ok(());
    }
    if !ctx.admit_chat().await {
        return Ok(());
    }
    let private = matches!(chat_kind(&message.chat), ChatKind::Private);
    if is_command_like(message) {
        return send_hint(ctx, private).await;
    }
    let actor = actor_from_message(message);
    let Some(key) = dialog_key(message.chat.id, &actor) else {
        return Ok(());
    };
    let now = ctx.deps.clock.now_utc();
    let lookup = {
        let mut conn = ctx
            .deps
            .db
            .session()
            .await
            .map_err(AppError::from_storage)?;
        dialog::load(&mut conn, key, now)
            .await
            .map_err(AppError::from_dialog)?
    };
    let context = InputContext {
        private_chat: private,
        reply_to_message_id: message.reply_to_message().map(|replied| replied.id),
    };
    match dialog::classify_input(&lookup, context) {
        InputDecision::Accept => match lookup.into_active() {
            Some(active) => accept_input(ctx, message, actor, active).await,
            None => send_hint(ctx, private).await,
        },
        InputDecision::Expired => {
            let mut tx = ctx.deps.db.begin().await.map_err(AppError::from_storage)?;
            dialog::finish(&mut tx, key)
                .await
                .map_err(AppError::from_dialog)?;
            Transaction::commit(tx)
                .await
                .map_err(AppError::from_storage)?;
            tracing::debug!(event = "dialog_expired_input");
            // Shown by the guard as a reply to the input.
            Err(AppError::User(UserError::DialogExpired))
        }
        InputDecision::Ignore => send_hint(ctx, private).await,
    }
}

/// The `/help` hint in a private chat; silence in a group.
async fn send_hint<S: Storage>(ctx: &Ctx<S>, private: bool) -> Result<(), AppError> {
    if private {
        ctx.reply(Key::UnknownInputPrivate).await
    } else {
        Ok(())
    }
}

/// Input for a live dialog: rights for the dialog's action, then the step.
async fn accept_input<S: Storage>(
    ctx: &Ctx<S>,
    message: &Message,
    actor: Actor,
    active: ActiveDialog,
) -> Result<(), AppError> {
    let content = Content::of(message);
    let expected = active.dialog.input_expected();
    if matches!(expected, InputExpectation::Buttons) {
        // A confirmation step takes only buttons; text is not input.
        tracing::debug!(
            event = "dialog_input_ignored",
            kind = active.dialog.kind().as_str()
        );
        return Ok(());
    }
    let request = AuthRequest {
        chat_id: message.chat.id,
        kind: chat_kind(&message.chat),
        actor,
        action: dialog_action(active.dialog.kind()),
        is_maintainer: ctx.deps.is_maintainer(&actor),
    };
    let decision = ctx.authorize(&request).await;
    if !matches!(decision, Decision::Allow) {
        ctx.refuse_decision(decision).await;
        return Ok(());
    }
    dialog_input(
        ctx,
        DialogInput {
            dialog: active,
            message,
            content,
            actor,
        },
    )
    .await
}

/// Routes accepted input to the flow of the dialog kind; never logs the
/// content.
///
/// # Errors
///
/// Failures of the flow.
pub async fn dialog_input<S: Storage>(
    ctx: &Ctx<S>,
    input: DialogInput<'_>,
) -> Result<(), AppError> {
    let kind = input.dialog.dialog.kind();
    tracing::debug!(
        event = "dialog_input",
        kind = kind.as_str(),
        step = input.dialog.dialog.step(),
        fits = input
            .content
            .is_accepted_by(input.dialog.dialog.input_expected()),
    );
    match kind {
        DialogKind::Add => super::flows::add::handle_input(ctx, input).await,
        DialogKind::Edit => super::flows::card::edit_input(ctx, input).await,
        DialogKind::ImportWait | DialogKind::ImportConfirm => {
            super::flows::io::handle_input(ctx, input).await
        }
        DialogKind::SettingsTz | DialogKind::SettingsTime | DialogKind::SettingsTemplate => {
            super::flows::settings::dialog_input(ctx, input).await
        }
        // Confirmations are pressed, not typed.
        DialogKind::DeleteConfirm | DialogKind::ForgetConfirm => {
            tracing::debug!(
                event = "dialog_input_unrouted",
                kind = kind.as_str(),
                step = input.dialog.dialog.step(),
                fits = input
                    .content
                    .is_accepted_by(input.dialog.dialog.input_expected()),
            );
            Ok(())
        }
    }
}

/// Starts `dialog` for `actor`, creating the chat row lazily, and sends
/// `prompt`; in a group as a selective `ForceReply` to `origin`.
///
/// `origin` must be the initiator's own message, never the bot's: buttons
/// use [`super::callbacks::start_button_dialog`].
///
/// # Errors
///
/// Storage and Telegram failures; an actor that cannot own a dialog is an
/// internal error. If the prompt cannot be sent or stored, the dialog is
/// removed again.
pub async fn start_dialog<S: Storage>(
    ctx: &Ctx<S>,
    origin: &Message,
    actor: &Actor,
    dialog: Dialog,
    prompt: &Html,
) -> Result<ActiveDialog, AppError> {
    if actor_from_message(origin) != *actor {
        // A bot message as `origin` would aim the selective ForceReply at
        // the bot.
        return Err(AppError::Internal(InternalError::message(
            "handlers.prompt_origin_not_initiator",
        )));
    }
    let chat = origin.chat.id;
    let kind = chat_kind(&origin.chat);
    let key = dialog_key(chat, actor)
        .ok_or_else(|| AppError::Internal(InternalError::message("handlers.dialog_without_key")))?;
    let deps = &ctx.deps;
    let language_code = origin
        .from
        .as_ref()
        .and_then(|user| user.language_code.as_deref());
    let mut active = {
        let now = deps.clock.now_utc();
        let mut tx = deps.db.begin().await.map_err(AppError::from_storage)?;
        tx.ensure_chat(chat.0, kind.into(), language_code, &deps.chat_defaults, now)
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
    let options = match kind {
        ChatKind::Private => SendOptions::new(),
        ChatKind::Group | ChatKind::Supergroup | ChatKind::Channel => {
            SendOptions::new().force_reply().reply_to(origin.id)
        }
    };
    let sent = match deps.telegram.send_text(chat, prompt, options).await {
        Ok(id) => id,
        Err(error) => {
            discard_dialog(ctx, &active).await;
            return Err(AppError::internal("handlers.send_prompt", error));
        }
    };
    // `Ok(false)`: the dialog is gone; `Err`: it may still exist.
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
            // Replaced or cancelled while the prompt was on its way: the
            // newer state wins.
            tracing::debug!(event = "dialog_replaced_before_prompt");
            return Err(AppError::from_dialog(DialogError::Gone));
        }
        Err(error) => {
            // A dialog without a stored prompt would silently ignore every
            // reply in a group until its TTL.
            discard_dialog(ctx, &active).await;
            return Err(error);
        }
    }
    tracing::debug!(
        event = "dialog_started",
        kind = active.dialog.kind().as_str()
    );
    Ok(active)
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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use teloxide::types::{ChatId, MessageId, Update, UpdateKind, UserId};

    use super::*;
    use crate::dialog::{DialogKey, Lookup};
    use crate::handlers::guard;
    use crate::handlers::testkit::*;
    use crate::i18n::Lang;
    use crate::logging::LogFormat;
    use crate::storage::sqlite::SqliteStorage;
    use crate::telegram::errors::ApiError;
    use crate::telegram::fake::Method;
    use crate::telegram::{api::Markup, MemberStatus};

    const GROUP: i64 = -100_700;
    const ADMIN_A: u64 = 2_001;
    const ADMIN_B: u64 = 2_002;
    const MEMBER: u64 = 2_003;
    const OWNER: u64 = 4_242;

    fn message_of(update: &Update) -> Message {
        match &update.kind {
            UpdateKind::Message(message) => message.clone(),
            _ => panic!("not a message"),
        }
    }

    fn document(update_id: u32, chat: serde_json::Value, from: serde_json::Value) -> Update {
        let mut json = message_json(update_id, chat, from);
        json["document"] = document_json("file-1", "u1", "import.json", 10);
        wrap(update_id, json)
    }

    async fn admins(h: &Harness) {
        for id in [ADMIN_A, ADMIN_B] {
            h.fake
                .set_member_status(ChatId(GROUP), UserId(id), MemberStatus::Administrator);
        }
        h.fake
            .set_member_status(ChatId(GROUP), UserId(MEMBER), MemberStatus::Member);
    }

    /// Starts `dialog` from `origin` through the guard; returns it as stored.
    async fn start_from(h: &Harness, origin: Update, dialog: Dialog) -> ActiveDialog {
        let message = message_of(&origin);
        let actor = actor_from_message(&message);
        let slot = std::sync::Arc::new(std::sync::Mutex::new(None));
        let out = slot.clone();
        guard(&origin, &h.deps, |ctx| async move {
            let prompt = Html::text("prompt");
            let active = start_dialog(&ctx, &message, &actor, dialog, &prompt).await?;
            *out.lock().unwrap() = Some(active);
            Ok(())
        })
        .await
        .unwrap();
        let active = slot.lock().unwrap().take();
        active.expect("dialog was not started")
    }

    fn prompt_id(active: &ActiveDialog) -> i32 {
        active.prompt_message_id.unwrap().0
    }

    #[tokio::test]
    async fn hundred_group_messages_cost_nothing() {
        let h = Harness::new().await;
        admins(&h).await;
        for id in 1..=100_u32 {
            let from = user(10_000 + u64::from(id % 7));
            let text = if id % 2 == 0 {
                "meeting 12.05 at the office"
            } else {
                SECRET_TEXT
            };
            h.run(message(id, group(GROUP), from, text)).await;
        }
        h.run(reply(
            101,
            group(GROUP),
            user(MEMBER),
            "12.05",
            7,
            user(ADMIN_A),
        ))
        .await;
        assert!(h.fake.calls().is_empty(), "{:?}", h.fake.calls());
        assert_eq!(h.count("chats").await, 0);
        assert_eq!(h.count("birthdays").await, 0);
        assert_eq!(h.count("dialogs").await, 0);
        h.run(message(102, group(GROUP), user(ADMIN_A), "/help"))
            .await;
        assert_eq!(h.fake.sent_to(ChatId(GROUP)).len(), 1);
    }

    #[tokio::test]
    async fn private_text_without_dialog_saves_nothing() {
        let h = Harness::new().await;
        h.run(message(
            1,
            private(OWNER),
            user(OWNER),
            "meeting 12.05 at the office",
        ))
        .await;
        let sent = h.fake.sent_to(ChatId(OWNER as i64));
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].text, h.text(Lang::Ru, Key::UnknownInputPrivate));
        assert_eq!(h.count("chats").await, 0);
        assert_eq!(h.count("birthdays").await, 0);
    }

    #[tokio::test]
    async fn start_dialog_creates_chat_row_and_force_reply_prompt() {
        let h = Harness::new().await;
        assert!(h.chat_row(GROUP).await.is_none());
        let origin = message(1, group(GROUP), user_lang(ADMIN_A, "en"), "/add");
        let active = start_from(&h, origin, Dialog::SettingsTemplate).await;
        let row = h.chat_row(GROUP).await.unwrap();
        assert_eq!(row.notifications_enabled, None);
        assert_eq!(row.language, Lang::En);
        assert_eq!(h.count("notify_offsets").await, 1);
        let sent = h.fake.sent_to(ChatId(GROUP));
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].options.markup, Markup::ForceReply);
        assert_eq!(sent[0].options.reply_to, Some(MessageId(101)));
        assert_eq!(active.prompt_message_id, Some(sent[0].message_id));
        let stored = h.dialog(DialogKey::user(GROUP, ADMIN_A as i64)).await;
        assert_eq!(stored.into_active().as_ref(), Some(&active));
    }

    #[tokio::test]
    async fn private_prompt_is_plain_and_any_text_is_input() {
        let h = Harness::new().await;
        let origin = message(1, private(OWNER), user(OWNER), "/settings");
        start_from(&h, origin, Dialog::SettingsTemplate).await;
        assert_eq!(
            h.fake.sent_to(ChatId(OWNER as i64))[0].options.markup,
            Markup::None
        );
        let (capture, _guard) = capture_logs(LogFormat::Text);
        h.run(message(2, private(OWNER), user(OWNER), "10:30"))
            .await;
        let logs = capture.contents();
        assert!(logs.contains("template_input"), "{logs}");
        assert!(logs.contains("settings_template"), "{logs}");
        assert!(!logs.contains("10:30"), "{logs}");
        assert_eq!(h.fake.get_chat_member_calls(), 0);
    }

    #[tokio::test]
    async fn reply_of_another_admin_does_not_touch_dialog() {
        let h = Harness::new().await;
        admins(&h).await;
        let origin = message(1, group(GROUP), user(ADMIN_A), "/add");
        let active = start_from(&h, origin, Dialog::SettingsTemplate).await;
        let prompt = prompt_id(&active);
        h.fake.clear_records();
        let (capture, _guard) = capture_logs(LogFormat::Text);

        h.run(reply(
            2,
            group(GROUP),
            user(ADMIN_B),
            "Europe/Berlin",
            prompt,
            bot_user(),
        ))
        .await;
        // B has no dialog: no answer, no role lookup, A's dialog unchanged.
        assert!(h.fake.calls().is_empty(), "{:?}", h.fake.calls());
        let key = DialogKey::user(GROUP, ADMIN_A as i64);
        assert_eq!(h.dialog(key).await.into_active().as_ref(), Some(&active));
        assert!(!capture.contents().contains("template_input"));

        h.run(message(3, group(GROUP), user(ADMIN_A), "Europe/Berlin"))
            .await;
        h.run(reply(
            4,
            group(GROUP),
            user(ADMIN_A),
            "Europe/Berlin",
            9,
            bot_user(),
        ))
        .await;
        assert!(h.fake.calls().is_empty(), "{:?}", h.fake.calls());

        h.run(reply(
            5,
            group(GROUP),
            user(ADMIN_A),
            "Europe/Berlin",
            prompt,
            bot_user(),
        ))
        .await;
        assert_eq!(h.fake.get_chat_member_calls(), 1);
        assert!(capture.contents().contains("template_input"));
    }

    #[tokio::test]
    async fn reply_after_ttl_gets_expired_notice_and_saves_nothing() {
        let h = Harness::new().await;
        admins(&h).await;
        let origin = message(1, group(GROUP), user(ADMIN_A), "/add");
        let active = start_from(&h, origin, Dialog::SettingsTemplate).await;
        h.clock.advance(Duration::from_secs(10 * 60 + 1));
        h.fake.clear_records();
        h.run(reply(
            2,
            group(GROUP),
            user(ADMIN_A),
            "Europe/Berlin",
            prompt_id(&active),
            bot_user(),
        ))
        .await;
        let sent = h.fake.sent_to(ChatId(GROUP));
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].text, h.text(Lang::Ru, Key::DialogExpired));
        assert_eq!(sent[0].options.reply_to, Some(MessageId(102)));
        assert_eq!(h.count("dialogs").await, 0);
        assert_eq!(h.count("birthdays").await, 0);
        assert_eq!(h.fake.get_chat_member_calls(), 0);
    }

    #[tokio::test]
    async fn dialog_survives_restart() {
        let h = Harness::new().await;
        let origin = message(1, private(OWNER), user(OWNER), "/settings");
        start_from(&h, origin, Dialog::SettingsTemplate).await;
        // A "restarted" process: fresh caches and limiters, same database.
        let restarted = crate::handlers::Deps::new(
            h.deps.telegram.clone(),
            h.deps.db.clone(),
            h.clock.shared(),
            Lang::Ru,
        );
        let (capture, _guard) = capture_logs(LogFormat::Text);
        let update = message(2, private(OWNER), user(OWNER), "Europe/Berlin");
        let result = crate::handlers::schema::<SqliteStorage>()
            .dispatch(teloxide::dptree::deps![update, restarted, me()])
            .await;
        assert!(matches!(result, std::ops::ControlFlow::Break(Ok(()))));
        assert!(capture.contents().contains("template_input"));
    }

    #[tokio::test]
    async fn anonymous_admin_input_uses_shared_key_without_role_lookup() {
        let h = Harness::new().await;
        let origin = anonymous_admin_message(1, GROUP, "/add");
        let active = start_from(&h, origin, Dialog::SettingsTemplate).await;
        assert_eq!(active.key, DialogKey::anonymous_admin(GROUP));
        let (capture, _guard) = capture_logs(LogFormat::Text);
        let mut input = message_json(2, group(GROUP), anonymous_admin());
        input["sender_chat"] = group(GROUP);
        input["text"] = "Europe/Berlin".into();
        input["reply_to_message"] = prompt_json(prompt_id(&active), group(GROUP), bot_user());
        h.run(wrap(2, input)).await;
        assert!(capture.contents().contains("template_input"));
        assert_eq!(h.fake.get_chat_member_calls(), 0);
    }

    #[tokio::test]
    async fn demoted_admin_input_is_refused() {
        let h = Harness::new().await;
        admins(&h).await;
        let origin = message(1, group(GROUP), user(ADMIN_A), "/add");
        let active = start_from(&h, origin, Dialog::SettingsTemplate).await;
        h.fake
            .set_member_status(ChatId(GROUP), UserId(ADMIN_A), MemberStatus::Member);
        h.fake.clear_records();
        let (capture, _guard) = capture_logs(LogFormat::Text);
        h.run(reply(
            2,
            group(GROUP),
            user(ADMIN_A),
            "Europe/Berlin",
            prompt_id(&active),
            bot_user(),
        ))
        .await;
        let sent = h.fake.sent_to(ChatId(GROUP));
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].text, h.text(Lang::Ru, Key::AccessDenied));
        assert!(!capture.contents().contains("template_input"));
    }

    #[tokio::test]
    async fn confirmation_step_ignores_text_and_commands_are_not_input() {
        let h = Harness::new().await;
        h.ensure_chat(OWNER as i64).await;
        let key = DialogKey::user(OWNER as i64, OWNER as i64);
        let active = h.start_dialog(key, Dialog::ForgetConfirm).await;
        let (capture, _guard) = capture_logs(LogFormat::Text);
        h.run(message(1, private(OWNER), user(OWNER), "yes")).await;
        assert!(h.fake.sent().is_empty());
        assert!(capture.contents().contains("dialog_input_ignored"));
        h.run(message(2, private(OWNER), user(OWNER), "/unknown"))
            .await;
        assert_eq!(
            h.fake.sent_to(ChatId(OWNER as i64))[0].text,
            h.text(Lang::Ru, Key::UnknownInputPrivate)
        );
        assert_eq!(h.dialog(key).await.into_active().as_ref(), Some(&active));
    }

    #[tokio::test]
    async fn document_reaches_import_dialog() {
        let h = Harness::new().await;
        h.ensure_chat(OWNER as i64).await;
        let key = DialogKey::user(OWNER as i64, OWNER as i64);
        h.start_dialog(key, Dialog::ImportWait).await;
        let (capture, _guard) = capture_logs(LogFormat::Text);
        h.run(document(1, private(OWNER), user(OWNER))).await;
        let logs = capture.contents();
        assert!(logs.contains("import_wait"), "{logs}");
        assert!(logs.contains("fits=true"), "{logs}");
        assert!(!logs.contains("import.json"), "{logs}");
    }

    #[tokio::test]
    async fn failed_prompt_discards_dialog() {
        let h = Harness::new().await;
        h.fake
            .fail_next(Method::SendText, None, ApiError::transient("network"), 1);
        let origin = message(1, private(OWNER), user(OWNER), "/settings");
        let message = message_of(&origin);
        let actor = actor_from_message(&message);
        guard(&origin, &h.deps, |ctx| async move {
            let result = start_dialog(
                &ctx,
                &message,
                &actor,
                Dialog::SettingsTemplate,
                &Html::text("p"),
            )
            .await;
            assert!(matches!(result, Err(AppError::Internal(_))));
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(h.count("dialogs").await, 0);
    }

    #[tokio::test]
    async fn unstored_prompt_id_discards_dialog() {
        let h = Harness::new().await;
        admins(&h).await;
        {
            let mut conn = h.deps.db.pool().acquire().await.unwrap();
            sqlx::query(
                "CREATE TRIGGER fail_prompt BEFORE UPDATE OF prompt_message_id ON dialogs \
                 BEGIN SELECT RAISE(ABORT, 'synthetic'); END",
            )
            .execute(&mut *conn)
            .await
            .unwrap();
        }
        let origin = message(1, group(GROUP), user(ADMIN_A), "/add");
        let message = message_of(&origin);
        let actor = actor_from_message(&message);
        guard(&origin, &h.deps, |ctx| async move {
            let result = start_dialog(
                &ctx,
                &message,
                &actor,
                Dialog::SettingsTemplate,
                &Html::text("p"),
            )
            .await;
            assert!(matches!(result, Err(AppError::Internal(_))), "{result:?}");
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(
            h.fake.sent_to(ChatId(GROUP)).len(),
            1,
            "the prompt went out"
        );
        assert!(matches!(
            h.dialog(DialogKey::user(GROUP, ADMIN_A as i64)).await,
            Lookup::None
        ));
    }

    #[tokio::test]
    async fn prompt_origin_must_be_initiator_message() {
        let h = Harness::new().await;
        // A button press: the only message at hand is the bot's own.
        let origin = message(1, group(GROUP), bot_user(), "menu");
        let message = message_of(&origin);
        let initiator = Actor::User(UserId(ADMIN_A));
        guard(&origin, &h.deps, |ctx| async move {
            let result = start_dialog(
                &ctx,
                &message,
                &initiator,
                Dialog::SettingsTemplate,
                &Html::text("p"),
            )
            .await;
            assert!(matches!(result, Err(AppError::Internal(_))), "{result:?}");
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(h.count("dialogs").await, 0);
        assert_eq!(h.count("chats").await, 0);
        assert!(h.fake.sent_to(ChatId(GROUP)).iter().all(|m| m.text != "p"));
    }

    #[test]
    fn dialog_actions() {
        assert_eq!(dialog_action(DialogKind::Add), Action::Mutate);
        assert_eq!(dialog_action(DialogKind::Edit), Action::Mutate);
        assert_eq!(dialog_action(DialogKind::DeleteConfirm), Action::Mutate);
        assert_eq!(dialog_action(DialogKind::ImportWait), Action::Import);
        assert_eq!(dialog_action(DialogKind::ImportConfirm), Action::Import);
        assert_eq!(dialog_action(DialogKind::SettingsTz), Action::Settings);
        assert_eq!(dialog_action(DialogKind::SettingsTime), Action::Settings);
        assert_eq!(
            dialog_action(DialogKind::SettingsTemplate),
            Action::Settings
        );
        assert_eq!(dialog_action(DialogKind::ForgetConfirm), Action::Forget);
    }

    #[test]
    fn content_debug_hides_text() {
        let update = message(1, private(OWNER), user(OWNER), SECRET_TEXT);
        let message = message_of(&update);
        let content = Content::of(&message);
        assert_eq!(format!("{content:?}"), "Text(..)");
        assert!(content.is_accepted_by(InputExpectation::Text));
        assert!(!content.is_accepted_by(InputExpectation::Document));
        assert!(!content.is_accepted_by(InputExpectation::Buttons));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn dialog_scenario_logs_no_personal_data() {
        let h = Harness::new().await;
        admins(&h).await;
        let (capture, _guard) = capture_logs(LogFormat::Json);
        let origin = message(
            1,
            group(GROUP),
            user(ADMIN_A),
            &format!("/add {SECRET_TEXT}"),
        );
        h.run(origin.clone()).await;
        let active = start_from(&h, origin, Dialog::SettingsTemplate).await;
        h.run(reply(
            2,
            group(GROUP),
            user(ADMIN_A),
            SECRET_TEXT,
            prompt_id(&active),
            bot_user(),
        ))
        .await;
        h.run(reply(
            3,
            group(GROUP),
            user(ADMIN_B),
            SECRET_TEXT,
            prompt_id(&active),
            bot_user(),
        ))
        .await;
        h.clock.advance(Duration::from_secs(601));
        h.run(reply(
            4,
            group(GROUP),
            user(ADMIN_A),
            SECRET_TEXT,
            prompt_id(&active),
            bot_user(),
        ))
        .await;
        let logs = capture.contents();
        assert!(logs.contains("template_input"), "{logs}");
        assert!(!logs.contains("Zyxwvut"), "{logs}");
        assert!(!logs.contains(USER_NAME), "{logs}");
        assert!(matches!(
            h.dialog(DialogKey::user(GROUP, ADMIN_A as i64)).await,
            Lookup::None
        ));
    }
}
