//! Chats and their settings. A row is created lazily on the first mutation
//! or dialog; a chat without a row has default settings and no records.

use std::fmt;
use std::str::FromStr;

use chrono::NaiveDate;
use chrono_tz::Tz;
use thiserror::Error;

use crate::config::DefaultsConfig;
use crate::domain::Feb29Policy;
use crate::i18n::Lang;

/// Allowed "days before the birthday" offsets; mirrors the schema `CHECK`.
pub const NOTIFY_OFFSETS: [u8; 4] = [0, 1, 3, 7];

/// Type of a Telegram chat as stored in `chats.kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChatKind {
    /// Private chat with a user.
    Private,
    /// Basic group.
    Group,
    /// Supergroup.
    Supergroup,
    /// Channel; not served, so normally never stored.
    Channel,
}

/// Unknown value of an enum column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("unknown stored value")]
pub struct UnknownValue;

impl ChatKind {
    /// Value stored in `chats.kind`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Private => "private",
            Self::Group => "group",
            Self::Supergroup => "supergroup",
            Self::Channel => "channel",
        }
    }
}

impl FromStr for ChatKind {
    type Err = UnknownValue;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "private" => Ok(Self::Private),
            "group" => Ok(Self::Group),
            "supergroup" => Ok(Self::Supergroup),
            "channel" => Ok(Self::Channel),
            _ => Err(UnknownValue),
        }
    }
}

/// Lifecycle status of a chat (`chats.status`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChatStatus {
    /// The bot is in the chat.
    Active,
    /// The bot was removed or blocked; reminders stop.
    BotRemoved,
    /// The group became a supergroup; see `migrated_to`.
    Migrated,
}

impl ChatStatus {
    /// Value stored in `chats.status`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::BotRemoved => "bot_removed",
            Self::Migrated => "migrated",
        }
    }
}

impl FromStr for ChatStatus {
    type Err = UnknownValue;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "active" => Ok(Self::Active),
            "bot_removed" => Ok(Self::BotRemoved),
            "migrated" => Ok(Self::Migrated),
            _ => Err(UnknownValue),
        }
    }
}

/// Where a chat row came from (`chats.origin`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChatOrigin {
    /// Created by v2.
    V2,
    /// Imported from v1.
    Legacy,
}

impl FromStr for ChatOrigin {
    type Err = UnknownValue;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "v2" => Ok(Self::V2),
            "legacy" => Ok(Self::Legacy),
            _ => Err(UnknownValue),
        }
    }
}

/// Settings of a newly created chat (the `[defaults]` config section).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChatDefaults {
    /// Time zone.
    pub timezone: Tz,
    /// Local reminder time, minutes since midnight.
    pub notify_minute: u16,
    /// Used when the update carries no `language_code`.
    pub language: Lang,
}

impl Default for ChatDefaults {
    fn default() -> Self {
        Self::from_config(&DefaultsConfig::default())
    }
}

impl ChatDefaults {
    /// Builds the defaults from the `[defaults]` config section.
    pub fn from_config(config: &DefaultsConfig) -> Self {
        Self {
            timezone: config.timezone.tz(),
            notify_minute: config.notify_time.minutes_since_midnight(),
            language: config.language,
        }
    }
}

/// A row of `chats`. `Debug` hides `template`: it may contain names.
#[derive(Clone, PartialEq, Eq)]
pub struct Chat {
    /// Telegram chat id.
    pub chat_id: i64,
    /// Chat type.
    pub kind: ChatKind,
    /// Lifecycle status.
    pub status: ChatStatus,
    /// Reason code of the last status change.
    pub status_reason: Option<String>,
    /// When the status last changed, unix seconds.
    pub status_changed_at: Option<i64>,
    /// New chat id after a group migration.
    pub migrated_to: Option<i64>,
    /// `None` = never set, treated as off.
    pub notifications_enabled: Option<bool>,
    /// Time zone.
    pub timezone: Tz,
    /// Local reminder time, minutes since midnight.
    pub notify_minute: u16,
    /// Rule for 29 February in non-leap years.
    pub feb29_policy: Feb29Policy,
    /// Interface language.
    pub language: Lang,
    /// Custom greeting template.
    pub template: Option<String>,
    /// Last local date whose slots the scheduler fully processed.
    pub last_processed_date: Option<NaiveDate>,
    /// Where the row came from.
    pub origin: ChatOrigin,
    /// Bit mask of one-time hints already shown.
    pub hints_shown: i64,
    /// Unix seconds.
    pub created_at: i64,
    /// Last settings change, unix seconds.
    pub updated_at: i64,
}

impl Chat {
    /// Whether reminders are sent; only an explicit choice counts.
    pub fn is_notifications_on(&self) -> bool {
        self.notifications_enabled == Some(true)
    }
}

impl fmt::Debug for Chat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Chat")
            .field("chat_id", &self.chat_id)
            .field("kind", &self.kind)
            .field("status", &self.status)
            .field("status_reason", &self.status_reason)
            .field("migrated_to", &self.migrated_to)
            .field("notifications_enabled", &self.notifications_enabled)
            .field("timezone", &self.timezone)
            .field("notify_minute", &self.notify_minute)
            .field("feb29_policy", &self.feb29_policy)
            .field("language", &self.language)
            .field("template", &self.template.as_ref().map(|_| "<redacted>"))
            .field("last_processed_date", &self.last_processed_date)
            .field("origin", &self.origin)
            .finish_non_exhaustive()
    }
}

/// Row counts deleted by [`super::ChatRepository::forget_chat`]; safe to log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ForgetReport {
    /// Whether the chat had a row.
    pub chat_existed: bool,
    /// `birthdays` rows.
    pub birthdays: u64,
    /// `notify_offsets` rows.
    pub notify_offsets: u64,
    /// `dialogs` rows.
    pub dialogs: u64,
    /// `deliveries` rows.
    pub deliveries: u64,
    /// `delivery_items` rows.
    pub delivery_items: u64,
    /// `change_log` rows.
    pub change_log: u64,
    /// `migrated` tombstones that pointed to this chat.
    pub tombstones: u64,
}

/// What [`super::ChatRepository::migrate_chat`] did with the target chat's settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrateTarget {
    /// No target row: the old settings were copied.
    Created,
    /// The target row was untouched since creation: the old settings replaced it.
    ReplacedEmpty,
    /// The target had its own data or settings: they were kept and the
    /// conflict was logged.
    KeptExisting,
}

impl MigrateTarget {
    /// Stable code for logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::ReplacedEmpty => "replaced_empty",
            Self::KeptExisting => "kept_existing",
        }
    }
}

/// Result of [`super::ChatRepository::migrate_chat`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrateOutcome {
    /// The data were moved to the new id.
    Migrated {
        /// What happened to the target's settings.
        target: MigrateTarget,
        /// Records moved.
        birthdays: u64,
    },
    /// Repeated event: the old chat is already `migrated`; nothing changed.
    AlreadyMigrated {
        /// Target of the earlier migration.
        migrated_to: Option<i64>,
    },
    /// The old chat has no row; nothing written.
    SourceMissing,
    /// `old == new`; nothing changed.
    SameChat,
}

/// Number of chats in each status, for `/status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChatStatusCounts {
    /// `active` with reminders on.
    pub active: i64,
    /// `active` with reminders off or never chosen.
    pub disabled: i64,
    /// `bot_removed`.
    pub bot_removed: i64,
    /// `migrated`.
    pub migrated: i64,
}

/// A chat deleted by [`super::ChatRepository::delete_removed_chats`]; safe to log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovedChat {
    /// Telegram chat id.
    pub chat_id: i64,
    /// `bot_removed` or `migrated`.
    pub status: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_debug_hides_template() {
        let chat = Chat {
            chat_id: 1,
            kind: ChatKind::Group,
            status: ChatStatus::Active,
            status_reason: None,
            status_changed_at: None,
            migrated_to: None,
            notifications_enabled: None,
            timezone: chrono_tz::UTC,
            notify_minute: 0,
            feb29_policy: Feb29Policy::Feb28,
            language: Lang::Ru,
            template: Some("Zyxwvut".into()),
            last_processed_date: None,
            origin: ChatOrigin::V2,
            hints_shown: 0,
            created_at: 0,
            updated_at: 0,
        };
        assert!(!format!("{chat:?}").contains("Zyxwvut"));
    }

    #[test]
    fn enum_columns_round_trip() {
        for kind in [
            ChatKind::Private,
            ChatKind::Group,
            ChatKind::Supergroup,
            ChatKind::Channel,
        ] {
            assert_eq!(kind.as_str().parse::<ChatKind>(), Ok(kind));
        }
        for status in [
            ChatStatus::Active,
            ChatStatus::BotRemoved,
            ChatStatus::Migrated,
        ] {
            assert_eq!(status.as_str().parse::<ChatStatus>(), Ok(status));
        }
        assert!("x".parse::<ChatKind>().is_err());
    }

    #[test]
    fn migrate_target_codes_are_stable() {
        assert_eq!(MigrateTarget::Created.as_str(), "created");
        assert_eq!(MigrateTarget::ReplacedEmpty.as_str(), "replaced_empty");
        assert_eq!(MigrateTarget::KeptExisting.as_str(), "kept_existing");
    }
}
