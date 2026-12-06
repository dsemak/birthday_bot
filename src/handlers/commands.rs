//! Commands: parsing, authorization and routing into flows.
//!
//! [`handle`] takes the chat quota, then checks the access policy (only now
//! calling `getChatMember`), and only then routes. A maintainer command from
//! anyone else looks like an unknown command. Command arguments are personal
//! data and are never logged.

use std::fmt;

use teloxide::types::Message;
use teloxide::utils::command::BotCommands;

use super::{cancel_dialog, Ctx};
use crate::auth::actor::{actor_from_message, chat_kind};
use crate::auth::{Action, Actor, AuthRequest, ChatKind, Decision, DenyReason};
use crate::dialog::CancelOutcome;
use crate::error::AppError;
use crate::i18n::Key;
use crate::storage::Storage;

/// Commands of the bot. A command addressed to another bot does not parse.
/// `Debug` prints only the name: arguments may contain personal data.
#[derive(Clone, PartialEq, Eq, BotCommands)]
#[command(rename_rule = "lowercase")]
pub enum Command {
    /// Greeting and menu; the argument is the deep-link payload.
    Start(String),
    /// Contextual help.
    Help,
    /// Main menu.
    Menu,
    /// Add a record: the wizard without an argument, at once with one.
    Add(String),
    /// Paginated list.
    List,
    /// Five upcoming birthdays.
    Upcoming,
    /// Search.
    Find(String),
    /// Chat settings.
    Settings,
    /// Wait for an import file.
    Import,
    /// Export a file.
    Export,
    /// Leave the own dialog.
    Cancel,
    /// Delete all data of the chat.
    Forget,
    /// Maintainer status.
    Status,
    /// Maintainer online backup.
    Backup,
    /// v1 alias of /import.
    AddMany,
    /// v1 alias: the list with a hint.
    Remove,
    /// v1 alias: enable reminders.
    Active,
    /// v1 alias: disable reminders.
    Disable,
    /// v1 alias: import template.
    File,
    /// v1 alias: can the user manage the chat.
    CheckControl,
}

impl fmt::Debug for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// What a command needs from the authorization layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandAccess {
    /// Checked with the access policy for this action.
    Action(Action),
    /// Touches only the actor's own dialog (`/cancel`); no role is looked up.
    OwnDialog,
}

impl Command {
    /// Stable command name for logs, without arguments.
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Start(_) => "start",
            Self::Help => "help",
            Self::Menu => "menu",
            Self::Add(_) => "add",
            Self::List => "list",
            Self::Upcoming => "upcoming",
            Self::Find(_) => "find",
            Self::Settings => "settings",
            Self::Import => "import",
            Self::Export => "export",
            Self::Cancel => "cancel",
            Self::Forget => "forget",
            Self::Status => "status",
            Self::Backup => "backup",
            Self::AddMany => "addmany",
            Self::Remove => "remove",
            Self::Active => "active",
            Self::Disable => "disable",
            Self::File => "file",
            Self::CheckControl => "checkcontrol",
        }
    }

    /// The authorization a command needs.
    ///
    /// `Read` commands let group members through and carry no role, so their
    /// flows take the role from the cache. The full list and search disclose
    /// every record and need `Export`. Aliases need what their target needs.
    pub const fn access(&self) -> CommandAccess {
        let action = match self {
            Self::Start(_) | Self::Help | Self::Menu | Self::Upcoming | Self::CheckControl => {
                Action::Read
            }
            Self::Add(_) | Self::Remove => Action::Mutate,
            Self::List | Self::Find(_) | Self::Export => Action::Export,
            Self::Settings | Self::Active | Self::Disable => Action::Settings,
            Self::Import | Self::AddMany | Self::File => Action::Import,
            Self::Forget => Action::Forget,
            Self::Status | Self::Backup => Action::Maintainer,
            Self::Cancel => return CommandAccess::OwnDialog,
        };
        CommandAccess::Action(action)
    }

    /// Whether the command is ignored in a chat of `kind` without any gate,
    /// quota or answer: maintainer commands outside private chats.
    pub const fn is_silent_in(&self, kind: ChatKind) -> bool {
        matches!(self.access(), CommandAccess::Action(Action::Maintainer))
            && !matches!(kind, ChatKind::Private)
    }
}

/// Handles a parsed command: chat quota → authorization → route.
///
/// # Errors
///
/// Storage and Telegram failures of the routed command.
pub async fn handle<S: Storage>(
    ctx: &Ctx<S>,
    message: &Message,
    command: Command,
) -> Result<(), AppError> {
    let kind = chat_kind(&message.chat);
    if command.is_silent_in(kind) {
        // Before any quota, so it is indistinguishable from an unknown
        // command even under the rate limit.
        tracing::debug!(event = "command_ignored", command = command.name());
        return Ok(());
    }
    if !ctx.admit_chat().await {
        return Ok(());
    }
    let chat = message.chat.id;
    let actor = actor_from_message(message);
    let decision = match command.access() {
        CommandAccess::Action(action) => {
            let request = AuthRequest {
                chat_id: chat,
                kind,
                actor,
                action,
                is_maintainer: ctx.deps.is_maintainer(&actor),
            };
            ctx.authorize(&request).await
        }
        CommandAccess::OwnDialog => own_dialog_access(kind, &actor),
    };
    tracing::debug!(event = "command", command = command.name());
    match decision {
        Decision::Allow => route(ctx, message, &actor, command).await,
        Decision::Deny(DenyReason::NotMaintainer) => {
            // The command looks unknown, so it does not reveal itself.
            match kind {
                ChatKind::Private => ctx.reply(Key::UnknownInputPrivate).await,
                ChatKind::Group | ChatKind::Supergroup | ChatKind::Channel => Ok(()),
            }
        }
        Decision::Deny(_) | Decision::RetryLater => {
            match command.access() {
                CommandAccess::Action(action) => ctx.refuse_for(action, decision).await,
                CommandAccess::OwnDialog => ctx.refuse_decision(decision).await,
            }
            Ok(())
        }
    }
}

/// Access to the own dialog: the actor must be able to own a dialog and the
/// chat must not be a channel.
fn own_dialog_access(kind: ChatKind, actor: &Actor) -> Decision {
    match kind {
        ChatKind::Channel => Decision::Deny(DenyReason::Channel),
        ChatKind::Private | ChatKind::Group | ChatKind::Supergroup => match actor {
            Actor::User(_) | Actor::AnonymousAdmin => Decision::Allow,
            Actor::ForeignChannel => Decision::Deny(DenyReason::ForeignChannel),
            Actor::Unknown => Decision::Deny(DenyReason::UnknownActor),
        },
    }
}

/// Runs an allowed command.
async fn route<S: Storage>(
    ctx: &Ctx<S>,
    message: &Message,
    actor: &Actor,
    command: Command,
) -> Result<(), AppError> {
    match command {
        Command::Start(_) => super::callbacks::start_command(ctx, message).await,
        Command::Menu => super::callbacks::menu_command(ctx, message).await,
        Command::Help => super::flows::help::handle_help(ctx, message, actor).await,
        Command::CheckControl => {
            // The hint points to /menu, which only managers can use, so
            // members and refused actors get no hint.
            match super::flows::help::check_control(ctx, message, actor).await? {
                Some(persona) if persona.is_manager() => {
                    super::flows::help::alias_hint_once(ctx, message.chat.id).await
                }
                Some(_) | None => Ok(()),
            }
        }
        Command::Cancel => match cancel_dialog(ctx, message.chat.id, actor).await? {
            CancelOutcome::Cancelled => ctx.reply(Key::DialogCancelled).await,
            CancelOutcome::NothingToCancel => match chat_kind(&message.chat) {
                ChatKind::Private => ctx.reply(Key::NothingToCancel).await,
                // No role is looked up for /cancel, so the answer is
                // rate-limited like a refusal.
                ChatKind::Group | ChatKind::Supergroup | ChatKind::Channel => {
                    ctx.refuse(Key::NothingToCancel, &[]).await;
                    Ok(())
                }
            },
        },
        Command::Add(args) => super::flows::add::handle_command(ctx, message, actor, &args).await,
        Command::List => super::flows::list::list_command(ctx, message).await,
        Command::Remove => super::flows::list::remove_alias(ctx, message).await,
        Command::Settings => super::flows::settings::settings_command(ctx, message).await,
        Command::Active => super::flows::settings::alias_command(ctx, message, actor, true).await,
        Command::Disable => super::flows::settings::alias_command(ctx, message, actor, false).await,
        Command::Import => super::flows::io::handle_import_command(ctx, message, actor).await,
        Command::AddMany => super::flows::io::handle_addmany_alias(ctx, message, actor).await,
        Command::Export => super::flows::io::handle_export_command(ctx, message).await,
        Command::File => super::flows::io::handle_file_alias(ctx, message).await,
        Command::Forget => super::flows::forget::forget_command(ctx, message, actor).await,
        Command::Status | Command::Backup => {
            match super::maintainer::MaintainerCommand::from_command(&command) {
                Some(cmd) => {
                    super::maintainer::handle(ctx, message, cmd, &ctx.deps.maintainer).await
                }
                None => Ok(()),
            }
        }
        Command::Upcoming => super::flows::upcoming::upcoming_command(ctx, message).await,
        Command::Find(query) => super::flows::search::find_command(ctx, message, &query).await,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use teloxide::types::{ChatId, UserId};

    use super::*;
    use crate::dialog::{self, Dialog, DialogKey};
    use crate::handlers::flows::help;
    use crate::handlers::testkit::*;
    use crate::i18n::Lang;
    use crate::logging::LogFormat;
    use crate::storage::{ChatRepository, Storage, Transaction as _};
    use crate::telegram::errors::ApiError;
    use crate::telegram::fake::Method;
    use crate::telegram::MemberStatus;

    const GROUP: i64 = -100_500;
    const ADMIN: u64 = 1_001;
    const MEMBER: u64 = 1_002;
    const OWNER: u64 = 42;
    const MAINTAINER: u64 = 77;

    fn parse(text: &str) -> Option<Command> {
        Command::parse(text, BOT_USERNAME).ok()
    }

    #[test]
    fn command_access_table() {
        use Action::*;
        let table: [(&str, CommandAccess); 20] = [
            ("/start", CommandAccess::Action(Read)),
            ("/help", CommandAccess::Action(Read)),
            ("/menu", CommandAccess::Action(Read)),
            ("/add", CommandAccess::Action(Mutate)),
            ("/list", CommandAccess::Action(Export)),
            ("/upcoming", CommandAccess::Action(Read)),
            ("/find x", CommandAccess::Action(Export)),
            ("/settings", CommandAccess::Action(Settings)),
            ("/import", CommandAccess::Action(Import)),
            ("/export", CommandAccess::Action(Export)),
            ("/cancel", CommandAccess::OwnDialog),
            ("/forget", CommandAccess::Action(Forget)),
            ("/status", CommandAccess::Action(Maintainer)),
            ("/backup", CommandAccess::Action(Maintainer)),
            ("/addmany", CommandAccess::Action(Import)),
            ("/remove", CommandAccess::Action(Mutate)),
            ("/active", CommandAccess::Action(Settings)),
            ("/disable", CommandAccess::Action(Settings)),
            ("/file", CommandAccess::Action(Import)),
            ("/checkcontrol", CommandAccess::Action(Read)),
        ];
        for (text, access) in table {
            let command = parse(text).unwrap();
            assert_eq!(command.access(), access, "{text}");
            assert_eq!(
                format!("/{}", command.name()),
                text.split(' ').next().unwrap()
            );
        }
    }

    #[test]
    fn command_debug_hides_arguments() {
        let command = parse(&format!("/add {SECRET_TEXT}")).unwrap();
        assert_eq!(command, Command::Add(SECRET_TEXT.to_owned()));
        assert_eq!(format!("{command:?}"), "add");
        let start = parse("/start").unwrap();
        assert_eq!(start, Command::Start(String::new()));
        assert!(parse("/unknown").is_none());
        assert!(parse("/help@other_bot").is_none());
        assert_eq!(parse(&format!("/help@{BOT_USERNAME}")), Some(Command::Help));
    }

    #[tokio::test]
    async fn cancel_removes_own_dialog_only() {
        let h = Harness::new().await;
        h.ensure_chat(GROUP).await;
        let admin_key = DialogKey::user(GROUP, ADMIN as i64);
        let other_key = DialogKey::user(GROUP, MEMBER as i64);
        h.start_dialog(admin_key, Dialog::SettingsTz).await;
        h.start_dialog(other_key, Dialog::SettingsTime).await;
        let enabled_before = h.chat_row(GROUP).await.unwrap().notifications_enabled;

        h.run(message(1, group(GROUP), user(ADMIN), "/cancel"))
            .await;
        h.run(message(2, group(GROUP), user(ADMIN), "/cancel"))
            .await;

        let sent = h.fake.sent_to(ChatId(GROUP));
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].text, h.text(Lang::Ru, Key::DialogCancelled));
        assert_eq!(sent[1].text, h.text(Lang::Ru, Key::NothingToCancel));
        assert!(h.dialog(admin_key).await.into_active().is_none());
        assert!(h.dialog(other_key).await.into_active().is_some());
        // No side effects on records or notifications; no role lookup.
        assert_eq!(
            h.chat_row(GROUP).await.unwrap().notifications_enabled,
            enabled_before
        );
        assert_eq!(h.fake.get_chat_member_calls(), 0);
    }

    #[tokio::test]
    async fn cancel_without_chat_row_creates_none() {
        let h = Harness::new().await;
        h.run(message(1, private(OWNER), user(OWNER), "/cancel"))
            .await;
        assert_eq!(
            h.fake.sent_to(ChatId(OWNER as i64))[0].text,
            h.text(Lang::Ru, Key::NothingToCancel)
        );
        assert!(h.chat_row(OWNER as i64).await.is_none());
    }

    #[tokio::test]
    async fn anonymous_admin_cancels_shared_dialog() {
        let h = Harness::new().await;
        h.ensure_chat(GROUP).await;
        let key = DialogKey::anonymous_admin(GROUP);
        h.start_dialog(key, Dialog::SettingsTz).await;
        h.run(anonymous_admin_message(1, GROUP, "/cancel")).await;
        assert!(h.dialog(key).await.into_active().is_none());
        assert_eq!(
            h.fake.sent_to(ChatId(GROUP))[0].text,
            h.text(Lang::Ru, Key::DialogCancelled)
        );
    }

    #[tokio::test]
    async fn member_mutation_is_refused_once_per_minute() {
        let h = Harness::new().await;
        h.fake
            .set_member_status(ChatId(GROUP), UserId(MEMBER), MemberStatus::Member);
        let (capture, _guard) = capture_logs(LogFormat::Text);
        h.run(message(1, group(GROUP), user(MEMBER), "/add X, 01.01"))
            .await;
        h.run(message(2, group(GROUP), user(MEMBER), "/remove"))
            .await;
        let sent = h.fake.sent_to(ChatId(GROUP));
        assert_eq!(sent.len(), 1, "second refusal must be suppressed");
        assert_eq!(sent[0].text, h.text(Lang::Ru, Key::AccessDenied));
        assert_eq!(
            sent[0].options.reply_to,
            Some(teloxide::types::MessageId(101))
        );
        // No chat row, no record.
        assert!(h.chat_row(GROUP).await.is_none());
        h.clock.advance(Duration::from_secs(61));
        h.run(message(3, group(GROUP), user(MEMBER), "/disable"))
            .await;
        assert_eq!(h.fake.sent_to(ChatId(GROUP)).len(), 2);
        let logs = capture.contents();
        assert!(logs.contains("not_admin"), "{logs}");
        assert!(!logs.contains("01.01"), "{logs}");
    }

    #[tokio::test]
    async fn member_is_refused_every_management_command() {
        let h = Harness::new().await;
        h.fake
            .set_member_status(ChatId(GROUP), UserId(MEMBER), MemberStatus::Member);
        for (id, text) in [
            "/add",
            "/list",
            "/find x",
            "/settings",
            "/import",
            "/export",
            "/forget",
            "/addmany",
            "/remove",
            "/active",
            "/disable",
            "/file",
        ]
        .into_iter()
        .enumerate()
        {
            let (capture, _guard) = capture_logs(LogFormat::Text);
            h.clock.advance(Duration::from_secs(61));
            h.run(message(id as u32 + 1, group(GROUP), user(MEMBER), text))
                .await;
            let logs = capture.contents();
            assert!(logs.contains("not_admin"), "{text}: {logs}");
            assert!(!logs.contains("command_unrouted"), "{text}: {logs}");
        }
        let sent = h.fake.sent_to(ChatId(GROUP));
        assert_eq!(sent.len(), 12);
        assert!(sent
            .iter()
            .all(|m| m.text == h.text(Lang::Ru, Key::AccessDenied)));
    }

    fn member_help() -> String {
        help::help_text(Lang::Ru, help::Persona::GroupMember).plain_text()
    }

    #[tokio::test]
    async fn member_reads_upcoming_and_admin_passes() {
        let h = Harness::new().await;
        h.fake
            .set_member_status(ChatId(GROUP), UserId(MEMBER), MemberStatus::Member);
        h.fake
            .set_member_status(ChatId(GROUP), UserId(ADMIN), MemberStatus::Administrator);
        let (capture, _guard) = capture_logs(LogFormat::Text);
        h.run(message(1, group(GROUP), user(MEMBER), "/upcoming"))
            .await;
        h.run(message(2, group(GROUP), user(ADMIN), "/add")).await;
        h.run(message(3, group(GROUP), user(MEMBER), "/help")).await;
        let logs = capture.contents();
        assert_eq!(logs.matches("command_unrouted").count(), 0, "{logs}");
        assert!(logs.contains("upcoming_shown"), "{logs}");
        assert!(logs.contains("add_wizard_started"), "{logs}");
        assert!(!logs.contains("access_denied"), "{logs}");
        let sent = h.fake.sent_to(ChatId(GROUP));
        assert_eq!(sent.len(), 3);
        assert!(sent[0]
            .text
            .starts_with(&h.text(Lang::Ru, Key::UpcomingTitle)));
        assert_eq!(sent[1].text, h.text(Lang::Ru, Key::AddPromptName));
        assert_eq!(sent[2].text, member_help());
    }

    #[tokio::test]
    async fn api_error_refuses_and_executes_nothing() {
        let h = Harness::new().await;
        h.fake.fail_always(
            Method::GetChatMember,
            None,
            ApiError::transient("server_error"),
        );
        let (capture, _guard) = capture_logs(LogFormat::Text);
        h.run(message(1, group(GROUP), user(ADMIN), "/add X, 01.01"))
            .await;
        let sent = h.fake.sent_to(ChatId(GROUP));
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].text, h.text(Lang::Ru, Key::PermissionCheckFailed));
        let logs = capture.contents();
        assert!(logs.contains("access_check_failed"), "{logs}");
        assert!(!logs.contains("command_unrouted"), "{logs}");
        assert!(h.chat_row(GROUP).await.is_none());
        // The refusal feeds the `auth_retry_later` counter of /status.
        assert_eq!(h.deps.maintainer.metrics.counters(0).auth_retry_later, 1);
    }

    #[tokio::test]
    async fn anonymous_admin_needs_no_role_lookup() {
        let h = Harness::new().await;
        let (capture, _guard) = capture_logs(LogFormat::Text);
        h.run(anonymous_admin_message(1, GROUP, "/settings")).await;
        assert_eq!(h.fake.get_chat_member_calls(), 0);
        assert!(!capture.contents().contains("access_denied"));
        assert_eq!(h.fake.sent_to(ChatId(GROUP)).len(), 1);
    }

    #[tokio::test]
    async fn foreign_channel_command_is_ignored() {
        let h = Harness::new().await;
        h.run(foreign_channel_message(1, GROUP, -100_999, "/add X, 01.01"))
            .await;
        h.run(foreign_channel_message(2, GROUP, -100_999, "/help"))
            .await;
        assert!(h.fake.calls().is_empty(), "{:?}", h.fake.calls());
    }

    #[tokio::test]
    async fn maintainer_commands_look_unknown_to_others() {
        let h = Harness::with_maintainers(&[MAINTAINER]).await;
        let (capture, _guard) = capture_logs(LogFormat::Text);
        h.run(message(1, private(OWNER), user(OWNER), "/status"))
            .await;
        assert_eq!(
            h.fake.sent_to(ChatId(OWNER as i64))[0].text,
            h.text(Lang::Ru, Key::UnknownInputPrivate)
        );
        // In a group even the maintainer gets silence.
        h.run(message(2, group(GROUP), user(MAINTAINER), "/backup"))
            .await;
        assert!(h.fake.sent_to(ChatId(GROUP)).is_empty());
        assert_eq!(h.fake.get_chat_member_calls(), 0);
        h.run(message(3, private(MAINTAINER), user(MAINTAINER), "/status"))
            .await;
        assert_eq!(h.fake.sent_to(ChatId(MAINTAINER as i64)).len(), 1);
        assert_eq!(capture.contents().matches("command_unrouted").count(), 0);
    }

    #[tokio::test]
    async fn group_member_cancel_without_dialog_replies_at_most_once_per_minute() {
        let h = Harness::new().await;
        for id in 1..=5 {
            h.run(message(id, group(GROUP), user(MEMBER), "/cancel"))
                .await;
        }
        let sent = h.fake.sent_to(ChatId(GROUP));
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].text, h.text(Lang::Ru, Key::NothingToCancel));
        assert_eq!(h.fake.get_chat_member_calls(), 0);
        h.clock.advance(Duration::from_secs(61));
        h.run(message(6, group(GROUP), user(MEMBER), "/cancel"))
            .await;
        assert_eq!(h.fake.sent_to(ChatId(GROUP)).len(), 2);
        for id in 7..=8 {
            h.run(message(id, private(OWNER), user(OWNER), "/cancel"))
                .await;
        }
        assert_eq!(h.fake.sent_to(ChatId(OWNER as i64)).len(), 2);
    }

    #[tokio::test]
    async fn member_checkcontrol_answers_at_most_once_a_minute() {
        let h = Harness::new().await;
        h.fake
            .set_member_status(ChatId(GROUP), UserId(MEMBER), MemberStatus::Member);
        for id in 1..=2 {
            h.run(message(id, group(GROUP), user(MEMBER), "/checkcontrol"))
                .await;
        }
        let sent = h.fake.sent_to(ChatId(GROUP));
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].text, h.text(Lang::Ru, Key::CheckControlMember));
        assert!(h.chat_row(GROUP).await.is_none());
        h.clock.advance(Duration::from_secs(61));
        h.run(message(3, group(GROUP), user(MEMBER), "/checkcontrol"))
            .await;
        assert_eq!(h.fake.sent_to(ChatId(GROUP)).len(), 2);
    }

    #[tokio::test]
    async fn admin_checkcontrol_answers_and_hints_with_one_role_lookup() {
        let h = Harness::new().await;
        h.fake
            .set_member_status(ChatId(GROUP), UserId(ADMIN), MemberStatus::Administrator);
        h.run(message(1, group(GROUP), user(ADMIN), "/checkcontrol"))
            .await;
        let sent = h.fake.sent_to(ChatId(GROUP));
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].text, h.text(Lang::Ru, Key::CheckControlAdmin));
        assert_eq!(sent[1].text, h.text(Lang::Ru, Key::AliasHint));
        assert_eq!(h.fake.get_chat_member_calls(), 1);
    }

    #[tokio::test]
    async fn checkcontrol_with_failed_role_check_looks_up_once_and_shows_no_hint() {
        let h = Harness::new().await;
        h.fake.fail_always(
            Method::GetChatMember,
            None,
            ApiError::transient("server_error"),
        );
        h.run(message(1, group(GROUP), user(ADMIN), "/checkcontrol"))
            .await;
        assert_eq!(h.fake.get_chat_member_calls(), 1);
        let sent = h.fake.sent_to(ChatId(GROUP));
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].text, h.text(Lang::Ru, Key::PermissionCheckFailed));
        assert!(h.chat_row(GROUP).await.is_none());
    }

    #[tokio::test]
    async fn group_status_under_rate_limit_is_silent_like_unknown_command() {
        let h = Harness::with_maintainers(&[MAINTAINER]).await;
        // Exhaust the chat quota with other senders, so OWNER's refusal
        // notice is still unused.
        for id in 1..=60 {
            h.run(message(
                id,
                group(GROUP),
                user(5_000 + u64::from(id)),
                "/help",
            ))
            .await;
        }
        h.fake.clear_records();
        for (id, text) in [(61, "/status"), (62, "/foo"), (63, "/backup")] {
            h.run(message(id, group(GROUP), user(OWNER), text)).await;
        }
        h.run(message(64, group(GROUP), user(MAINTAINER), "/status"))
            .await;
        assert!(h.fake.calls().is_empty(), "{:?}", h.fake.calls());
        // The maintainer command does not consume the chat quota either.
        let h = Harness::with_maintainers(&[MAINTAINER]).await;
        h.fake
            .set_member_status(ChatId(GROUP), UserId(ADMIN), MemberStatus::Member);
        for id in 1..=60 {
            h.run(message(
                id,
                group(GROUP),
                user(1_000 + u64::from(id)),
                "/status",
            ))
            .await;
        }
        h.run(message(61, group(GROUP), user(ADMIN), "/help")).await;
        assert_eq!(h.fake.sent_to(ChatId(GROUP))[0].text, member_help());
    }

    #[tokio::test]
    async fn command_flood_is_cut_with_one_notice() {
        let h = Harness::new().await;
        for id in 1..=40 {
            h.run(message(id, private(OWNER), user(OWNER), "/help"))
                .await;
        }
        let sent = h.fake.sent_to(ChatId(OWNER as i64));
        let help = help::help_text(Lang::Ru, help::Persona::PrivateOwner).plain_text();
        let answered = sent.iter().filter(|m| m.text == help).count();
        let notices: Vec<_> = sent.iter().filter(|m| m.text != help).collect();
        assert_eq!(answered, 10, "burst of the per-user quota");
        assert_eq!(notices.len(), 1);
        assert!(notices[0].text.contains("60"), "{}", notices[0].text);
    }

    #[tokio::test]
    async fn cancel_keeps_notifications_flag() {
        let h = Harness::new().await;
        h.ensure_chat(OWNER as i64).await;
        {
            let mut tx = h.deps.db.begin().await.unwrap();
            tx.set_chat_notifications_enabled(OWNER as i64, false, now())
                .await
                .unwrap();
            tx.commit().await.unwrap();
        }
        let key = DialogKey::user(OWNER as i64, OWNER as i64);
        h.start_dialog(key, Dialog::SettingsTime).await;
        h.run(message(1, private(OWNER), user(OWNER), "/cancel"))
            .await;
        assert_eq!(
            h.chat_row(OWNER as i64)
                .await
                .unwrap()
                .notifications_enabled,
            Some(false)
        );
        assert!(matches!(h.dialog(key).await, dialog::Lookup::None));
    }
}
