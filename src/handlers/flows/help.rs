//! Contextual `/help`, `/checkcontrol` and the v1 command aliases.
//!
//! What a user sees depends on their [`Persona`] in the chat, taken from the
//! role cache that authorization just filled; a failed lookup is
//! fail-closed. `/help` lists exactly the persona's menu set, so members
//! never see admin commands. Logs carry only the persona code.

use teloxide::types::{ChatId, Message, UserId};

use crate::auth::actor::chat_kind;
use crate::auth::{Action, Actor, ChatKind, Decision, DenyReason, Role, RoleLookup};
use crate::error::AppError;
use crate::handlers::Ctx;
use crate::i18n::{self, Key, Lang};
use crate::storage::{ChatRepository, Storage, StorageError, Transaction};
use crate::telegram::commands::MenuSet;
use crate::telegram::{Html, SendOptions};

/// Bit of `chats.hints_shown`: the one-time v1 alias hint was shown.
const HINT_V1_ALIAS: i64 = 1;

/// Who asks, as far as help and the menu are concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Persona {
    /// Owner of a private chat.
    PrivateOwner,
    /// A maintainer in their own private chat.
    Maintainer,
    /// Creator or administrator of a group, or its anonymous admin.
    GroupAdmin,
    /// Ordinary or restricted member of a group: reading only.
    GroupMember,
}

impl Persona {
    /// The menu set shown to this persona (same as `setMyCommands`).
    const fn menu_set(self) -> MenuSet {
        match self {
            Self::PrivateOwner => MenuSet::Private,
            Self::Maintainer => MenuSet::Maintainer,
            Self::GroupAdmin => MenuSet::GroupAdmin,
            Self::GroupMember => MenuSet::Group,
        }
    }

    /// `true` when the persona may manage the chat.
    pub const fn is_manager(self) -> bool {
        match self {
            Self::PrivateOwner | Self::Maintainer | Self::GroupAdmin => true,
            Self::GroupMember => false,
        }
    }

    /// Stable code for logs.
    pub const fn code(self) -> &'static str {
        match self {
            Self::PrivateOwner => "private_owner",
            Self::Maintainer => "maintainer",
            Self::GroupAdmin => "group_admin",
            Self::GroupMember => "group_member",
        }
    }

    const fn intro_key(self) -> Key {
        match self {
            Self::PrivateOwner | Self::Maintainer => Key::HelpIntroPrivate,
            Self::GroupAdmin => Key::HelpIntroGroupAdmin,
            Self::GroupMember => Key::HelpIntroGroupMember,
        }
    }

    const fn data_key(self) -> Key {
        if self.is_manager() {
            Key::HelpDataManager
        } else {
            Key::HelpDataMember
        }
    }

    const fn check_control_key(self) -> Key {
        match self {
            Self::PrivateOwner | Self::Maintainer => Key::CheckControlPrivate,
            Self::GroupAdmin => Key::CheckControlAdmin,
            Self::GroupMember => Key::CheckControlMember,
        }
    }
}

/// Determines the [`Persona`] of `actor`; call only after `authorize`.
///
/// # Errors
///
/// The decision to show instead: [`Decision::RetryLater`] when
/// `getChatMember` failed, a silent `Deny` for non-members, channels and
/// unknown senders.
async fn resolve_persona<S: Storage>(
    ctx: &Ctx<S>,
    message: &Message,
    actor: &Actor,
) -> Result<Persona, Decision> {
    match chat_kind(&message.chat) {
        ChatKind::Channel => Err(Decision::Deny(DenyReason::Channel)),
        ChatKind::Private => match actor {
            Actor::User(_) if ctx.deps.is_maintainer(actor) => Ok(Persona::Maintainer),
            Actor::User(_) => Ok(Persona::PrivateOwner),
            Actor::AnonymousAdmin => Err(Decision::Deny(DenyReason::UnsupportedActor)),
            Actor::ForeignChannel => Err(Decision::Deny(DenyReason::ForeignChannel)),
            Actor::Unknown => Err(Decision::Deny(DenyReason::UnknownActor)),
        },
        ChatKind::Group | ChatKind::Supergroup => match actor {
            Actor::AnonymousAdmin => Ok(Persona::GroupAdmin),
            Actor::User(user) => resolve_group_member(ctx, message.chat.id, *user).await,
            Actor::ForeignChannel => Err(Decision::Deny(DenyReason::ForeignChannel)),
            Actor::Unknown => Err(Decision::Deny(DenyReason::UnknownActor)),
        },
    }
}

/// The persona of `user` in the group `chat`.
async fn resolve_group_member<S: Storage>(
    ctx: &Ctx<S>,
    chat: ChatId,
    user: UserId,
) -> Result<Persona, Decision> {
    let lookup = ctx
        .deps
        .roles
        .lookup(ctx.deps.telegram.as_ref(), chat, user)
        .await;
    match lookup {
        RoleLookup::Known(Role::Owner | Role::Admin) => Ok(Persona::GroupAdmin),
        RoleLookup::Known(Role::Member | Role::Restricted) => Ok(Persona::GroupMember),
        RoleLookup::Known(Role::Left) => Err(Decision::Deny(DenyReason::NotMember)),
        RoleLookup::Failed => Err(Decision::RetryLater),
        RoleLookup::NotRequested => Err(Decision::Deny(DenyReason::RoleNotChecked)),
    }
}

/// The `/help` text of `persona`: intro, commands of its menu set, "Data".
pub fn help_text(lang: Lang, persona: Persona) -> Html {
    let mut html = Html::text(&i18n::t(lang, persona.intro_key(), &[]));
    html.newline().newline();
    html.push_bold(&i18n::t(lang, Key::HelpCommandsHeader, &[]));
    for command in persona.menu_set().commands() {
        html.newline().push_text(&command.help_line(lang));
    }
    html.newline().newline();
    html.push_text(&i18n::t(lang, persona.data_key(), &[]));
    html
}

/// `/help`: the help of the actor's persona, or the matching refusal.
///
/// # Errors
///
/// A failed `sendMessage` is an internal error.
pub async fn handle_help<S: Storage>(
    ctx: &Ctx<S>,
    message: &Message,
    actor: &Actor,
) -> Result<(), AppError> {
    match resolve_persona(ctx, message, actor).await {
        Ok(persona) => {
            tracing::debug!(event = "help", persona = persona.code(), "help shown");
            let text = help_text(ctx.lang().await, persona);
            send_html(ctx, message.chat.id, &text).await
        }
        Err(decision) => {
            ctx.refuse_for(Action::Read, decision).await;
            Ok(())
        }
    }
}

/// `/checkcontrol`: answers honestly whether the actor can manage the chat.
///
/// In a group a member's answer is rate-limited like a refusal. Returns the
/// persona, or `None` when refused, so the caller needs no second lookup.
///
/// # Errors
///
/// A failed `sendMessage` is an internal error.
pub async fn check_control<S: Storage>(
    ctx: &Ctx<S>,
    message: &Message,
    actor: &Actor,
) -> Result<Option<Persona>, AppError> {
    match resolve_persona(ctx, message, actor).await {
        Ok(persona) => {
            tracing::debug!(
                event = "check_control",
                persona = persona.code(),
                "control check answered"
            );
            match persona {
                Persona::GroupMember => ctx.refuse(persona.check_control_key(), &[]).await,
                Persona::PrivateOwner | Persona::Maintainer | Persona::GroupAdmin => {
                    ctx.reply(persona.check_control_key()).await?;
                }
            }
            Ok(Some(persona))
        }
        Err(decision) => {
            ctx.refuse_for(Action::Read, decision).await;
            Ok(None)
        }
    }
}

/// The hint that goes with the list opened by `/remove`.
///
/// # Errors
///
/// A failed `sendMessage` is an internal error.
pub async fn remove_hint<S: Storage>(ctx: &Ctx<S>) -> Result<(), AppError> {
    ctx.reply(Key::AliasRemoveHint).await
}

/// Sends the one-time alias hint unless the chat has seen it. A chat without
/// a row may see it again: reading never creates a row.
///
/// The bit is set before sending: a failed send loses the hint rather than
/// repeating it.
///
/// # Errors
///
/// Storage failures and a failed `sendMessage`.
pub async fn alias_hint_once<S: Storage>(ctx: &Ctx<S>, chat: ChatId) -> Result<(), AppError> {
    let row = {
        let mut conn = ctx
            .deps
            .db
            .session()
            .await
            .map_err(AppError::from_storage)?;
        conn.get_chat(chat.0)
            .await
            .map_err(AppError::from_storage)?
    };
    if let Some(row) = row {
        let is_hint_shown = row.hints_shown & HINT_V1_ALIAS != 0;
        if is_hint_shown {
            return Ok(());
        }
        let mut tx = ctx.deps.db.begin().await.map_err(AppError::from_storage)?;
        match tx.mark_chat_hints_shown(chat.0, HINT_V1_ALIAS).await {
            Ok(()) => Transaction::commit(tx)
                .await
                .map_err(AppError::from_storage)?,
            // The row disappeared meanwhile (`/forget`, retention): nothing
            // to remember, the hint is still shown.
            Err(StorageError::NotFound) => {}
            Err(error) => return Err(AppError::from_storage(error)),
        }
    }
    tracing::debug!(event = "alias_hint", "alias hint shown");
    ctx.reply(Key::AliasHint).await
}

async fn send_html<S: Storage>(ctx: &Ctx<S>, chat: ChatId, text: &Html) -> Result<(), AppError> {
    ctx.deps
        .telegram
        .send_text(chat, text, SendOptions::new())
        .await
        .map(|_| ())
        .map_err(|error| AppError::internal("flows.help.send", error))
}

#[cfg(test)]
mod tests {
    use teloxide::types::{UpdateKind, UserId};
    use teloxide::utils::command::BotCommands;

    use super::*;
    use crate::auth::actor::actor_from_message;
    use crate::handlers::guard;
    use crate::handlers::testkit::*;
    use crate::handlers::Command;
    use crate::logging::LogFormat;
    use crate::storage::sqlite::SqliteStorage;
    use crate::telegram::errors::ApiError;
    use crate::telegram::fake::Method;
    use crate::telegram::MemberStatus;

    const GROUP: i64 = -100_700;
    const ADMIN: u64 = 2_001;
    const MEMBER: u64 = 2_002;
    const LEFT: u64 = 2_003;
    const BANNED: u64 = 2_004;
    const OWNER: u64 = 4_242;
    const MAINTAINER: u64 = 7_777;

    type Flow = for<'a> fn(
        &'a Ctx<SqliteStorage>,
        &'a Message,
        &'a Actor,
    ) -> futures_util::future::BoxFuture<'a, Result<(), AppError>>;

    fn help_flow<'a>(
        ctx: &'a Ctx<SqliteStorage>,
        message: &'a Message,
        actor: &'a Actor,
    ) -> futures_util::future::BoxFuture<'a, Result<(), AppError>> {
        Box::pin(handle_help(ctx, message, actor))
    }

    fn check_flow<'a>(
        ctx: &'a Ctx<SqliteStorage>,
        message: &'a Message,
        actor: &'a Actor,
    ) -> futures_util::future::BoxFuture<'a, Result<(), AppError>> {
        Box::pin(async move { check_control(ctx, message, actor).await.map(|_| ()) })
    }

    /// Runs `flow` for the message of `update` inside [`guard`].
    async fn run(h: &Harness, update: teloxide::types::Update, flow: Flow) {
        let UpdateKind::Message(message) = update.kind.clone() else {
            panic!("not a message update");
        };
        guard(&update, &h.deps, |ctx| async move {
            let actor = actor_from_message(&message);
            flow(&ctx, &message, &actor).await
        })
        .await
        .unwrap();
    }

    async fn harness() -> Harness {
        let h = Harness::with_maintainers(&[MAINTAINER]).await;
        h.fake
            .set_member_status(ChatId(GROUP), UserId(ADMIN), MemberStatus::Administrator);
        h.fake
            .set_member_status(ChatId(GROUP), UserId(MEMBER), MemberStatus::Member);
        h.fake
            .set_member_status(ChatId(GROUP), UserId(LEFT), MemberStatus::Left);
        h
    }

    fn command_lines(text: &str) -> Vec<&str> {
        text.lines().filter(|line| line.starts_with('/')).collect()
    }

    #[test]
    fn help_snapshot_private_owner() {
        insta::assert_snapshot!(help_text(Lang::Ru, Persona::PrivateOwner).render(), @r"
        Я напоминаю о днях рождения из вашего личного списка в выбранное время. Добавить запись одной строкой: /add Иван Иванов, 15.03

        <b>Команды:</b>
        /start — Начать и открыть меню
        /help — Справка
        /menu — Главное меню
        /add — Добавить день рождения
        /list — Список дней рождения
        /upcoming — Ближайшие дни рождения
        /find — Найти запись
        /settings — Настройки чата
        /import — Импорт из файла
        /export — Выгрузить список в файл
        /cancel — Отменить текущее действие
        /forget — Удалить все данные чата

        Данные. Я храню то, что добавили в этот чат: имена, даты рождения (и год, если его указали), username, заметки и настройки чата; журнал доставок поздравлений; журнал изменений с id пользователя Telegram, без имён и дат (90 дней); незавершённые диалоги (до их истечения); для чатов, перенесённых со старой версии бота, — исходную копию записи до её удаления. Команда /forget удаляет все данные этого чата. Удалённые данные остаются в резервных копиях до 14 дней при штатной работе резервного копирования, а в архиве переноса со старой версии бота — до 30 дней после переноса. В логах персональных данных нет. Если ваши данные хранит чужой чат, обратитесь к его администраторам или к владельцу бота (контакт — в описании бота). Каналы не поддерживаются.
        ");
    }

    #[test]
    fn help_snapshot_maintainer() {
        insta::assert_snapshot!(help_text(Lang::Ru, Persona::Maintainer).render(), @r"
        Я напоминаю о днях рождения из вашего личного списка в выбранное время. Добавить запись одной строкой: /add Иван Иванов, 15.03

        <b>Команды:</b>
        /start — Начать и открыть меню
        /help — Справка
        /menu — Главное меню
        /add — Добавить день рождения
        /list — Список дней рождения
        /upcoming — Ближайшие дни рождения
        /find — Найти запись
        /settings — Настройки чата
        /import — Импорт из файла
        /export — Выгрузить список в файл
        /cancel — Отменить текущее действие
        /forget — Удалить все данные чата
        /status — Статус бота
        /backup — Резервная копия базы

        Данные. Я храню то, что добавили в этот чат: имена, даты рождения (и год, если его указали), username, заметки и настройки чата; журнал доставок поздравлений; журнал изменений с id пользователя Telegram, без имён и дат (90 дней); незавершённые диалоги (до их истечения); для чатов, перенесённых со старой версии бота, — исходную копию записи до её удаления. Команда /forget удаляет все данные этого чата. Удалённые данные остаются в резервных копиях до 14 дней при штатной работе резервного копирования, а в архиве переноса со старой версии бота — до 30 дней после переноса. В логах персональных данных нет. Если ваши данные хранит чужой чат, обратитесь к его администраторам или к владельцу бота (контакт — в описании бота). Каналы не поддерживаются.
        ");
    }

    #[test]
    fn help_snapshot_group_admin() {
        insta::assert_snapshot!(help_text(Lang::Ru, Persona::GroupAdmin).render(), @r"
        Я напоминаю этому чату о днях рождения в выбранное время. Вы администратор и можете управлять списком. Добавить запись одной строкой: /add Иван Иванов, 15.03

        <b>Команды:</b>
        /start — Начать и открыть меню
        /help — Справка
        /menu — Главное меню
        /add — Добавить день рождения
        /list — Список дней рождения
        /upcoming — Ближайшие дни рождения
        /find — Найти запись
        /settings — Настройки чата
        /import — Импорт из файла
        /export — Выгрузить список в файл
        /cancel — Отменить текущее действие
        /forget — Удалить все данные чата

        Данные. Я храню то, что добавили в этот чат: имена, даты рождения (и год, если его указали), username, заметки и настройки чата; журнал доставок поздравлений; журнал изменений с id пользователя Telegram, без имён и дат (90 дней); незавершённые диалоги (до их истечения); для чатов, перенесённых со старой версии бота, — исходную копию записи до её удаления. Команда /forget удаляет все данные этого чата. Удалённые данные остаются в резервных копиях до 14 дней при штатной работе резервного копирования, а в архиве переноса со старой версии бота — до 30 дней после переноса. В логах персональных данных нет. Если ваши данные хранит чужой чат, обратитесь к его администраторам или к владельцу бота (контакт — в описании бота). Каналы не поддерживаются.
        ");
    }

    #[test]
    fn help_snapshot_group_member() {
        insta::assert_snapshot!(help_text(Lang::Ru, Persona::GroupMember).render(), @r"
        Я напоминаю этому чату о днях рождения в выбранное время. Управлять списком могут только администраторы чата.

        <b>Команды:</b>
        /help — Справка
        /upcoming — Ближайшие дни рождения

        Данные. Я храню то, что добавили в этот чат: имена, даты рождения (и год, если его указали), username, заметки и настройки чата; журнал доставок поздравлений; журнал изменений с id пользователя Telegram, без имён и дат (90 дней); незавершённые диалоги (до их истечения); для чатов, перенесённых со старой версии бота, — исходную копию записи до её удаления. Удалить все данные этого чата могут его администраторы. Удалённые данные остаются в резервных копиях до 14 дней при штатной работе резервного копирования, а в архиве переноса со старой версии бота — до 30 дней после переноса. В логах персональных данных нет. Если ваши данные хранит чужой чат, обратитесь к его администраторам или к владельцу бота (контакт — в описании бота). Каналы не поддерживаются.
        ");
    }

    #[test]
    fn member_help_shows_no_admin_commands_in_any_language() {
        let admin_only = [
            "/start",
            "/menu",
            "/add",
            "/list",
            "/find",
            "/settings",
            "/import",
            "/export",
            "/cancel",
            "/forget",
            "/status",
            "/backup",
        ];
        for lang in Lang::ALL {
            let text = help_text(lang, Persona::GroupMember).plain_text();
            for command in admin_only {
                let mentioned = text
                    .split(|c: char| c.is_whitespace() || c == ',' || c == '.')
                    .any(|word| word == command);
                assert!(!mentioned, "{lang}: {command} in member help");
            }
            assert_eq!(
                command_lines(&text).len(),
                2,
                "{lang}: member sees /help and /upcoming"
            );
        }
    }

    #[test]
    fn only_maintainer_help_lists_service_commands() {
        for lang in Lang::ALL {
            for persona in [
                Persona::PrivateOwner,
                Persona::GroupAdmin,
                Persona::GroupMember,
            ] {
                let text = help_text(lang, persona).plain_text();
                assert!(!text.contains("/status"), "{lang} {persona:?}");
                assert!(!text.contains("/backup"), "{lang} {persona:?}");
            }
            let text = help_text(lang, Persona::Maintainer).plain_text();
            assert!(
                text.contains("/status") && text.contains("/backup"),
                "{lang}"
            );
        }
    }

    #[test]
    fn help_discloses_backup_and_archive_retention_for_every_persona() {
        for lang in Lang::ALL {
            for persona in [
                Persona::PrivateOwner,
                Persona::Maintainer,
                Persona::GroupAdmin,
                Persona::GroupMember,
            ] {
                let text = help_text(lang, persona).plain_text();
                assert!(text.contains("14"), "{lang} {persona:?}: backups");
                assert!(text.contains("30"), "{lang} {persona:?}: switch archive");
                assert!(text.contains("90"), "{lang} {persona:?}: change log");
                assert_eq!(
                    text.contains("/forget"),
                    persona.is_manager(),
                    "{lang} {persona:?}"
                );
            }
        }
    }

    #[test]
    fn help_lists_every_kind_of_stored_data() {
        let expected = [
            (
                Lang::Ru,
                [
                    "год",
                    "username",
                    "заметки",
                    "журнал доставок",
                    "id пользователя Telegram",
                    "незавершённые диалоги",
                    "исходную копию записи",
                ],
            ),
            (
                Lang::En,
                [
                    "year",
                    "usernames",
                    "notes",
                    "log of greeting deliveries",
                    "Telegram user ids",
                    "unfinished dialogs",
                    "original copy of a record",
                ],
            ),
        ];
        for (lang, words) in expected {
            for persona in [
                Persona::PrivateOwner,
                Persona::Maintainer,
                Persona::GroupAdmin,
                Persona::GroupMember,
            ] {
                let text = help_text(lang, persona).plain_text();
                for word in words {
                    assert!(text.contains(word), "{lang} {persona:?}: {word}");
                }
                // The list is complete, so it is not called exhaustive.
                assert!(!text.contains("только то"), "{lang} {persona:?}");
                assert!(!text.contains("store only"), "{lang} {persona:?}");
            }
        }
    }

    #[test]
    fn help_lines_follow_menu_sets_in_english() {
        let text = help_text(Lang::En, Persona::GroupAdmin).plain_text();
        let lines = command_lines(&text);
        assert_eq!(lines.len(), MenuSet::GroupAdmin.commands().len());
        assert_eq!(lines[0], "/start — Start and open the menu");
        assert!(text.starts_with("I remind this chat"), "{text}");
        assert!(text.contains("Channels are not supported."), "{text}");
    }

    #[test]
    fn help_fits_one_message() {
        for lang in Lang::ALL {
            let html = help_text(lang, Persona::Maintainer);
            assert!(html.utf16_len() < crate::telegram::MAX_MESSAGE_UTF16);
            assert!(crate::telegram::api::check_text(&html).is_ok());
        }
    }

    #[test]
    fn every_menu_command_parses_and_is_not_an_alias() {
        for command in MenuSet::Maintainer.commands() {
            let parsed = Command::parse(&format!("/{}", command.name()), BOT_USERNAME)
                .unwrap_or_else(|_| panic!("{} does not parse", command.name()));
            assert_eq!(parsed.name(), command.name());
        }
    }

    #[tokio::test]
    async fn help_by_persona_end_to_end() {
        let h = harness().await;
        let cases = [
            (
                message(1, private(OWNER), user(OWNER), "/help"),
                OWNER as i64,
                Persona::PrivateOwner,
            ),
            (
                message(2, private(MAINTAINER), user(MAINTAINER), "/help"),
                MAINTAINER as i64,
                Persona::Maintainer,
            ),
            (
                message(3, group(GROUP), user(ADMIN), "/help"),
                GROUP,
                Persona::GroupAdmin,
            ),
            (
                anonymous_admin_message(4, GROUP, "/help"),
                GROUP,
                Persona::GroupAdmin,
            ),
            (
                message(5, group(GROUP), user(MEMBER), "/help"),
                GROUP,
                Persona::GroupMember,
            ),
        ];
        for (update, chat, persona) in cases {
            h.fake.clear_records();
            run(&h, update, help_flow).await;
            let sent = h.fake.sent_to(ChatId(chat));
            assert_eq!(sent.len(), 1, "{persona:?}");
            assert_eq!(
                sent[0].html,
                help_text(Lang::Ru, persona).render(),
                "{persona:?}"
            );
        }
        // Reading creates no chat row.
        assert!(h.chat_row(GROUP).await.is_none());
        assert!(h.chat_row(OWNER as i64).await.is_none());
    }

    #[tokio::test]
    async fn help_uses_language_of_the_user_without_chat_row() {
        let h = harness().await;
        run(
            &h,
            message(1, private(OWNER), user_lang(OWNER, "en"), "/help"),
            help_flow,
        )
        .await;
        let sent = h.fake.sent_to(ChatId(OWNER as i64));
        assert_eq!(
            sent[0].html,
            help_text(Lang::En, Persona::PrivateOwner).render()
        );
    }

    #[tokio::test]
    async fn help_reuses_cached_role_and_fails_closed() {
        let h = harness().await;
        h.cache_role(ChatId(GROUP), UserId(MEMBER), MemberStatus::Member)
            .await;
        h.fake.clear_records();
        run(
            &h,
            message(1, group(GROUP), user(MEMBER), "/help"),
            help_flow,
        )
        .await;
        assert_eq!(h.fake.get_chat_member_calls(), 0);
        h.fake.fail_always(
            Method::GetChatMember,
            None,
            ApiError::transient("server_error"),
        );
        h.fake.clear_records();
        run(
            &h,
            message(2, group(GROUP), user(ADMIN), "/help"),
            help_flow,
        )
        .await;
        let sent = h.fake.sent_to(ChatId(GROUP));
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].text, h.text(Lang::Ru, Key::PermissionCheckFailed));
    }

    #[tokio::test]
    async fn help_and_checkcontrol_for_left_or_banned_are_silent() {
        let h = harness().await;
        h.fake
            .set_member_status(ChatId(GROUP), UserId(BANNED), MemberStatus::Banned);
        let mut update = 1;
        for who in [LEFT, BANNED] {
            for flow in [help_flow as Flow, check_flow as Flow] {
                h.clock.advance(std::time::Duration::from_secs(61));
                run(&h, message(update, group(GROUP), user(who), "/help"), flow).await;
                update += 1;
            }
        }
        assert!(
            h.fake.sent_to(ChatId(GROUP)).is_empty(),
            "{:?}",
            h.fake.sent()
        );
    }

    #[tokio::test]
    async fn checkcontrol_answers_honestly() {
        let h = harness().await;
        let cases = [
            (
                message(1, private(OWNER), user(OWNER), "/checkcontrol"),
                OWNER as i64,
                Key::CheckControlPrivate,
            ),
            (
                message(2, group(GROUP), user(ADMIN), "/checkcontrol"),
                GROUP,
                Key::CheckControlAdmin,
            ),
            (
                anonymous_admin_message(3, GROUP, "/checkcontrol"),
                GROUP,
                Key::CheckControlAdmin,
            ),
            (
                message(4, group(GROUP), user(MEMBER), "/checkcontrol"),
                GROUP,
                Key::CheckControlMember,
            ),
        ];
        for (update, chat, key) in cases {
            h.fake.clear_records();
            run(&h, update, check_flow).await;
            let sent = h.fake.sent_to(ChatId(chat));
            assert_eq!(sent.len(), 1, "{key:?}");
            assert_eq!(sent[0].text, h.text(Lang::Ru, key));
        }
    }

    #[tokio::test]
    async fn alias_hint_is_shown_once_per_chat() {
        let h = harness().await;
        h.ensure_chat(GROUP).await;
        let updated_at = h.chat_row(GROUP).await.unwrap().updated_at;
        for id in 1..=3 {
            let update = message(id, group(GROUP), user(ADMIN), "/active");
            let UpdateKind::Message(message) = update.kind.clone() else {
                panic!("not a message");
            };
            guard(&update, &h.deps, |ctx| async move {
                alias_hint_once(&ctx, message.chat.id).await
            })
            .await
            .unwrap();
        }
        let sent = h.fake.sent_to(ChatId(GROUP));
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].text, h.text(Lang::Ru, Key::AliasHint));
        let row = h.chat_row(GROUP).await.unwrap();
        assert_eq!(row.hints_shown & HINT_V1_ALIAS, HINT_V1_ALIAS);
        // A hint is not a user mutation: no change_log row, no updated_at.
        assert_eq!(row.updated_at, updated_at);
        assert_eq!(h.count("change_log").await, 0);
        h.ensure_chat(OWNER as i64).await;
        let update = message(4, private(OWNER), user(OWNER), "/file");
        guard(&update, &h.deps, |ctx| async move {
            alias_hint_once(&ctx, ChatId(OWNER as i64)).await
        })
        .await
        .unwrap();
        assert_eq!(h.fake.sent_to(ChatId(OWNER as i64)).len(), 1);
    }

    #[tokio::test]
    async fn alias_hint_without_chat_row_writes_nothing() {
        let h = harness().await;
        for id in 1..=2 {
            let update = message(id, private(OWNER), user(OWNER), "/checkcontrol");
            guard(&update, &h.deps, |ctx| async move {
                alias_hint_once(&ctx, ChatId(OWNER as i64)).await
            })
            .await
            .unwrap();
        }
        assert!(h.chat_row(OWNER as i64).await.is_none());
        assert_eq!(h.count("chats").await, 0);
        let sent = h.fake.sent_to(ChatId(OWNER as i64));
        assert_eq!(sent.len(), 2);
        assert!(sent
            .iter()
            .all(|m| m.text == h.text(Lang::Ru, Key::AliasHint)));
    }

    #[tokio::test]
    async fn remove_hint_text() {
        let h = harness().await;
        let update = message(1, private(OWNER), user(OWNER), "/remove");
        guard(
            &update,
            &h.deps,
            |ctx| async move { remove_hint(&ctx).await },
        )
        .await
        .unwrap();
        assert_eq!(
            h.fake.sent_to(ChatId(OWNER as i64))[0].text,
            h.text(Lang::Ru, Key::AliasRemoveHint)
        );
    }

    #[tokio::test]
    async fn help_logs_no_personal_data() {
        let h = harness().await;
        let (capture, _guard) = capture_logs(LogFormat::Text);
        run(
            &h,
            message(1, group(GROUP), user(MEMBER), "/help"),
            help_flow,
        )
        .await;
        let logs = capture.contents();
        assert!(logs.contains("group_member"), "{logs}");
        assert!(!logs.contains(USER_NAME), "{logs}");
        assert!(!logs.contains("Данные"), "{logs}");
    }
}
