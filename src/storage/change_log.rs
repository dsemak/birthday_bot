//! Change journal without personal data. Exactly one row is written per
//! user operation, in the same transaction as the change.

use std::str::FromStr;

use chrono::{DateTime, Utc};

use super::chats::UnknownValue;

/// Retention of journal rows in days.
pub const RETENTION_DAYS: i64 = 90;

/// Kind of a journaled operation (`change_log.action`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChangeAction {
    /// A record was added.
    Add,
    /// A record was edited.
    Edit,
    /// A record was deleted.
    Delete,
    /// A file import was confirmed.
    Import,
    /// A chat setting changed.
    Settings,
    /// Reminders were switched on or off.
    Notifications,
}

impl ChangeAction {
    /// Value stored in `change_log.action`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Add => "add",
            Self::Edit => "edit",
            Self::Delete => "delete",
            Self::Import => "import",
            Self::Settings => "settings",
            Self::Notifications => "notifications",
        }
    }
}

impl FromStr for ChangeAction {
    type Err = UnknownValue;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "add" => Ok(Self::Add),
            "edit" => Ok(Self::Edit),
            "delete" => Ok(Self::Delete),
            "import" => Ok(Self::Import),
            "settings" => Ok(Self::Settings),
            "notifications" => Ok(Self::Notifications),
            _ => Err(UnknownValue),
        }
    }
}

/// A row of `change_log`; holds no personal data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeLogEntry {
    /// Row id.
    pub id: i64,
    /// Commit time, unix seconds.
    pub ts: i64,
    /// Chat of the change.
    pub chat_id: i64,
    /// `None` for an anonymous admin or a host-side script.
    pub actor_user_id: Option<i64>,
    /// What was done.
    pub action: ChangeAction,
    /// Affected record id, if any.
    pub entity_id: Option<i64>,
}

/// `now` minus [`RETENTION_DAYS`].
pub fn retention_cutoff(now: DateTime<Utc>) -> DateTime<Utc> {
    now - chrono::Duration::days(RETENTION_DAYS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn actions_round_trip() {
        for action in [
            ChangeAction::Add,
            ChangeAction::Edit,
            ChangeAction::Delete,
            ChangeAction::Import,
            ChangeAction::Settings,
            ChangeAction::Notifications,
        ] {
            assert_eq!(action.as_str().parse::<ChangeAction>(), Ok(action));
        }
        assert!("forget".parse::<ChangeAction>().is_err());
    }
}
