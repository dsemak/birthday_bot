//! Command menus (`setMyCommands`) by scope, registered once at start.
//!
//! The same sets drive the `/help` command list, so menu and help never disagree. Legacy
//! aliases are in no set, and `/status`/`/backup` appear only in maintainers' private chats so
//! their existence is not revealed. Registration is best effort; maintainer ids are never logged.

use teloxide::types::{BotCommand, BotCommandScope, ChatId, Recipient, UserId};

use super::api::TelegramApi;
use crate::i18n::{self, Key, Lang};

/// A command shown in a menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MenuCommand {
    /// `/start`.
    Start,
    /// `/help`.
    Help,
    /// `/menu`.
    Menu,
    /// `/add`.
    Add,
    /// `/list`.
    List,
    /// `/upcoming`.
    Upcoming,
    /// `/find`.
    Find,
    /// `/settings`.
    Settings,
    /// `/import`.
    Import,
    /// `/export`.
    Export,
    /// `/cancel`.
    Cancel,
    /// `/forget`.
    Forget,
    /// `/status` (maintainer only).
    Status,
    /// `/backup` (maintainer only).
    Backup,
}

/// Commands of a private chat and of group administrators, in menu order.
const MANAGER_COMMANDS: [MenuCommand; 12] = [
    MenuCommand::Start,
    MenuCommand::Help,
    MenuCommand::Menu,
    MenuCommand::Add,
    MenuCommand::List,
    MenuCommand::Upcoming,
    MenuCommand::Find,
    MenuCommand::Settings,
    MenuCommand::Import,
    MenuCommand::Export,
    MenuCommand::Cancel,
    MenuCommand::Forget,
];

/// Commands of a group member.
const MEMBER_COMMANDS: [MenuCommand; 2] = [MenuCommand::Help, MenuCommand::Upcoming];

/// The private set plus the maintainer commands.
const MAINTAINER_COMMANDS: [MenuCommand; 14] = [
    MenuCommand::Start,
    MenuCommand::Help,
    MenuCommand::Menu,
    MenuCommand::Add,
    MenuCommand::List,
    MenuCommand::Upcoming,
    MenuCommand::Find,
    MenuCommand::Settings,
    MenuCommand::Import,
    MenuCommand::Export,
    MenuCommand::Cancel,
    MenuCommand::Forget,
    MenuCommand::Status,
    MenuCommand::Backup,
];

impl MenuCommand {
    /// The command without the slash, lowercase as the parser expects.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Help => "help",
            Self::Menu => "menu",
            Self::Add => "add",
            Self::List => "list",
            Self::Upcoming => "upcoming",
            Self::Find => "find",
            Self::Settings => "settings",
            Self::Import => "import",
            Self::Export => "export",
            Self::Cancel => "cancel",
            Self::Forget => "forget",
            Self::Status => "status",
            Self::Backup => "backup",
        }
    }

    /// Catalog key of the menu description.
    const fn description_key(self) -> Key {
        match self {
            Self::Start => Key::CmdStart,
            Self::Help => Key::CmdHelp,
            Self::Menu => Key::CmdMenu,
            Self::Add => Key::CmdAdd,
            Self::List => Key::CmdList,
            Self::Upcoming => Key::CmdUpcoming,
            Self::Find => Key::CmdFind,
            Self::Settings => Key::CmdSettings,
            Self::Import => Key::CmdImport,
            Self::Export => Key::CmdExport,
            Self::Cancel => Key::CmdCancel,
            Self::Forget => Key::CmdForget,
            Self::Status => Key::CmdStatus,
            Self::Backup => Key::CmdBackup,
        }
    }

    /// Localized menu description.
    pub fn description(self, lang: Lang) -> String {
        i18n::t(lang, self.description_key(), &[])
    }

    /// The `/help` line `/name — description`.
    pub fn help_line(self, lang: Lang) -> String {
        format!("/{} — {}", self.name(), self.description(lang))
    }
}

/// A command set: what one kind of user sees in the menu and in `/help`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MenuSet {
    /// Owner of a private chat: everything except maintainer commands.
    Private,
    /// Group member: reading only.
    Group,
    /// Group administrator: the full group set.
    GroupAdmin,
    /// A maintainer in their private chat: the private set plus `/status` and `/backup`.
    Maintainer,
}

impl MenuSet {
    /// Commands of the set, in menu order.
    pub const fn commands(self) -> &'static [MenuCommand] {
        match self {
            Self::Private | Self::GroupAdmin => &MANAGER_COMMANDS,
            Self::Group => &MEMBER_COMMANDS,
            Self::Maintainer => &MAINTAINER_COMMANDS,
        }
    }

    fn bot_commands(self, lang: Lang) -> Vec<BotCommand> {
        self.commands()
            .iter()
            .map(|command| BotCommand::new(command.name(), command.description(lang)))
            .collect()
    }
}

/// A `setMyCommands` scope with its command set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum MenuScope {
    /// `all_private_chats`.
    AllPrivateChats,
    /// `all_group_chats`.
    AllGroupChats,
    /// `all_chat_administrators`.
    AllChatAdministrators,
    /// The private chat of one maintainer.
    Maintainer(UserId),
}

impl MenuScope {
    /// Command set shown in this scope.
    pub const fn set(self) -> MenuSet {
        match self {
            Self::AllPrivateChats => MenuSet::Private,
            Self::AllGroupChats => MenuSet::Group,
            Self::AllChatAdministrators => MenuSet::GroupAdmin,
            Self::Maintainer(_) => MenuSet::Maintainer,
        }
    }

    /// Stable scope code for logs (no ids).
    pub const fn code(self) -> &'static str {
        match self {
            Self::AllPrivateChats => "all_private_chats",
            Self::AllGroupChats => "all_group_chats",
            Self::AllChatAdministrators => "all_chat_administrators",
            Self::Maintainer(_) => "maintainer_chat",
        }
    }

    /// Bot API scope, or `None` for a maintainer id above `i64::MAX`.
    fn bot_scope(self) -> Option<BotCommandScope> {
        match self {
            Self::AllPrivateChats => Some(BotCommandScope::AllPrivateChats),
            Self::AllGroupChats => Some(BotCommandScope::AllGroupChats),
            Self::AllChatAdministrators => Some(BotCommandScope::AllChatAdministrators),
            // A user's private chat has the user's id.
            Self::Maintainer(user) => i64::try_from(user.0).ok().map(|id| BotCommandScope::Chat {
                chat_id: Recipient::Id(ChatId(id)),
            }),
        }
    }

    /// Common scopes, then one per maintainer (deduplicated, config order kept).
    pub fn all(maintainers: &[u64]) -> Vec<Self> {
        let mut scopes = vec![
            Self::AllPrivateChats,
            Self::AllGroupChats,
            Self::AllChatAdministrators,
        ];
        for id in maintainers {
            let scope = Self::Maintainer(UserId(*id));
            if !scopes.contains(&scope) {
                scopes.push(scope);
            }
        }
        scopes
    }
}

/// Counts of `setMyCommands` calls made by [`register_menus`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RegisterReport {
    /// Calls that succeeded.
    pub set: usize,
    /// Calls that failed; each is logged.
    pub failed: usize,
}

/// Sets the menus of every scope, once without a language (in `default_lang`) and once per
/// catalog language. A failed call is logged and does not stop the rest.
pub async fn register_menus(
    api: &dyn TelegramApi,
    maintainers: &[u64],
    default_lang: Lang,
) -> RegisterReport {
    let mut report = RegisterReport::default();
    let scopes = MenuScope::all(maintainers);
    let languages = std::iter::once((None, default_lang))
        .chain(Lang::ALL.into_iter().map(|lang| (Some(lang), lang)))
        .collect::<Vec<_>>();
    for scope in &scopes {
        let Some(bot_scope) = scope.bot_scope() else {
            tracing::warn!(
                event = "bot_commands_failed",
                scope = scope.code(),
                error_code = "invalid_chat_id",
                "maintainer id is not a valid chat id"
            );
            report.failed = report.failed.saturating_add(languages.len());
            continue;
        };
        for (language, texts) in &languages {
            let commands = scope.set().bot_commands(*texts);
            match api
                .set_my_commands(bot_scope.clone(), *language, &commands)
                .await
            {
                Ok(()) => report.set = report.set.saturating_add(1),
                Err(error) => {
                    report.failed = report.failed.saturating_add(1);
                    tracing::warn!(
                        event = "bot_commands_failed",
                        scope = scope.code(),
                        lang = language.map(Lang::code),
                        error_code = error.code(),
                        "setMyCommands failed: {error}"
                    );
                }
            }
        }
    }
    tracing::info!(
        event = "bot_commands_registered",
        set = report.set,
        failed = report.failed,
        maintainer_scopes = scopes.len().saturating_sub(3),
        "command menus registered"
    );
    report
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::logging::{LogCapture, LogFormat};
    use crate::telegram::errors::ApiError;
    use crate::telegram::fake::{FakeTelegram, Method};

    const MAINTAINER: u64 = 7_700_001;

    fn names(set: MenuSet) -> Vec<&'static str> {
        set.commands().iter().map(|c| c.name()).collect()
    }

    #[test]
    fn scope_sets_match_documented_sets() {
        let manager = vec![
            "start", "help", "menu", "add", "list", "upcoming", "find", "settings", "import",
            "export", "cancel", "forget",
        ];
        assert_eq!(names(MenuSet::Private), manager);
        assert_eq!(names(MenuSet::GroupAdmin), manager);
        assert_eq!(names(MenuSet::Group), vec!["help", "upcoming"]);
        let mut maintainer = manager.clone();
        maintainer.extend(["status", "backup"]);
        assert_eq!(names(MenuSet::Maintainer), maintainer);
        assert_eq!(MenuScope::AllPrivateChats.set(), MenuSet::Private);
        assert_eq!(MenuScope::AllGroupChats.set(), MenuSet::Group);
        assert_eq!(MenuScope::AllChatAdministrators.set(), MenuSet::GroupAdmin);
        assert_eq!(
            MenuScope::Maintainer(UserId(MAINTAINER)).set(),
            MenuSet::Maintainer
        );
    }

    #[test]
    fn maintainer_commands_only_in_maintainer_set() {
        for set in [MenuSet::Private, MenuSet::Group, MenuSet::GroupAdmin] {
            let names = names(set);
            assert!(!names.contains(&"status"), "{set:?}");
            assert!(!names.contains(&"backup"), "{set:?}");
        }
    }

    #[test]
    fn aliases_are_hidden_from_every_set() {
        let aliases = [
            "addmany",
            "remove",
            "active",
            "disable",
            "file",
            "checkcontrol",
        ];
        for command in MAINTAINER_COMMANDS {
            assert!(!aliases.contains(&command.name()), "{command:?}");
        }
    }

    #[test]
    fn bot_commands_are_valid_for_the_bot_api() {
        let all: BTreeSet<_> = MAINTAINER_COMMANDS.iter().map(|c| c.name()).collect();
        assert_eq!(all.len(), MAINTAINER_COMMANDS.len(), "duplicate command");
        for lang in Lang::ALL {
            for set in [
                MenuSet::Private,
                MenuSet::Group,
                MenuSet::GroupAdmin,
                MenuSet::Maintainer,
            ] {
                for command in set.bot_commands(lang) {
                    // Bot API: 1–32 chars of a-z, 0-9, _; description 1–256.
                    assert!((1..=32).contains(&command.command.len()));
                    assert!(command
                        .command
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'));
                    let len = command.description.chars().count();
                    assert!((1..=256).contains(&len), "{lang}: {}", command.command);
                }
            }
        }
        let ru = MenuSet::Group.bot_commands(Lang::Ru);
        assert_eq!(ru[0], BotCommand::new("help", "Справка"));
        let en = MenuSet::Group.bot_commands(Lang::En);
        assert_eq!(en[0], BotCommand::new("help", "Help"));
    }

    #[test]
    fn scopes_include_each_maintainer_once() {
        let scopes = MenuScope::all(&[MAINTAINER, 5, MAINTAINER]);
        assert_eq!(
            scopes,
            vec![
                MenuScope::AllPrivateChats,
                MenuScope::AllGroupChats,
                MenuScope::AllChatAdministrators,
                MenuScope::Maintainer(UserId(MAINTAINER)),
                MenuScope::Maintainer(UserId(5)),
            ]
        );
        assert_eq!(
            MenuScope::Maintainer(UserId(MAINTAINER)).bot_scope(),
            Some(BotCommandScope::Chat {
                chat_id: Recipient::Id(ChatId(MAINTAINER as i64))
            })
        );
        assert_eq!(MenuScope::Maintainer(UserId(u64::MAX)).bot_scope(), None);
        assert_eq!(MenuScope::all(&[]).len(), 3);
    }

    #[tokio::test]
    async fn register_sets_every_scope_in_every_language() {
        let fake = FakeTelegram::shared();
        let report = register_menus(fake.as_ref(), &[MAINTAINER], Lang::Ru).await;
        assert_eq!(report, RegisterReport { set: 12, failed: 0 });
        assert_eq!(report.failed, 0);
        let sets = fake.commands();
        assert_eq!(sets.len(), 12);
        let expected_scopes = [
            (BotCommandScope::AllPrivateChats, MenuSet::Private),
            (BotCommandScope::AllGroupChats, MenuSet::Group),
            (BotCommandScope::AllChatAdministrators, MenuSet::GroupAdmin),
            (
                BotCommandScope::Chat {
                    chat_id: Recipient::Id(ChatId(MAINTAINER as i64)),
                },
                MenuSet::Maintainer,
            ),
        ];
        for (index, (scope, set)) in expected_scopes.into_iter().enumerate() {
            let calls = &sets[index * 3..index * 3 + 3];
            assert!(calls.iter().all(|call| call.scope == scope));
            // Default (no language) in the configured language, then ru, en.
            assert_eq!(calls[0].lang, None);
            assert_eq!(calls[0].commands, set.bot_commands(Lang::Ru));
            assert_eq!(calls[1].lang, Some(Lang::Ru));
            assert_eq!(calls[1].commands, set.bot_commands(Lang::Ru));
            assert_eq!(calls[2].lang, Some(Lang::En));
            assert_eq!(calls[2].commands, set.bot_commands(Lang::En));
        }
    }

    #[tokio::test]
    async fn register_default_language_follows_config() {
        let fake = FakeTelegram::shared();
        register_menus(fake.as_ref(), &[], Lang::En).await;
        let sets = fake.commands();
        assert_eq!(sets.len(), 9);
        assert_eq!(sets[0].lang, None);
        assert_eq!(sets[0].commands, MenuSet::Private.bot_commands(Lang::En));
    }

    #[tokio::test]
    async fn register_failure_continues_and_logs_without_ids() {
        let fake = FakeTelegram::shared();
        fake.fail_next(
            Method::SetMyCommands,
            None,
            ApiError::transient("server_error"),
            2,
        );
        let capture = LogCapture::new();
        let report = {
            let _guard = capture.set_default(LogFormat::Text, tracing::Level::TRACE);
            register_menus(fake.as_ref(), &[MAINTAINER], Lang::Ru).await
        };
        assert_eq!(report, RegisterReport { set: 10, failed: 2 });
        assert_ne!(report.failed, 0);
        assert_eq!(fake.commands().len(), 10);
        assert_eq!(fake.call_count(Method::SetMyCommands), 12);
        let logs = capture.contents();
        assert_eq!(logs.matches("bot_commands_failed").count(), 2, "{logs}");
        assert!(logs.contains("server_error"), "{logs}");
        assert!(logs.contains("bot_commands_registered"), "{logs}");
        assert!(!logs.contains(&MAINTAINER.to_string()), "{logs}");
    }
}
