//! Identity and lifetime of a dialog: who owns it and how long it lives.

use std::num::NonZeroU32;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};

use crate::config::LimitsConfig;

use super::GROUP_ANONYMOUS_BOT_ID;

/// Default dialog TTL in seconds.
const DEFAULT_TTL_SECONDS: u32 = 600;

/// Key of a dialog: a chat and the initiator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DialogKey {
    /// Chat id.
    pub chat_id: i64,
    /// Telegram user id of the initiator, [`GROUP_ANONYMOUS_BOT_ID`] for an
    /// anonymous admin.
    pub user_id: i64,
}

impl DialogKey {
    /// Key of a dialog started by the user `user_id`.
    pub const fn user(chat_id: i64, user_id: i64) -> Self {
        Self { chat_id, user_id }
    }

    /// Shared key of the anonymous admins of a group.
    pub const fn anonymous_admin(chat_id: i64) -> Self {
        Self {
            chat_id,
            user_id: GROUP_ANONYMOUS_BOT_ID,
        }
    }
}

/// Lifetime of a dialog after its last step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DialogTtl(Duration);

impl DialogTtl {
    /// TTL of `seconds` seconds.
    pub const fn from_seconds(seconds: NonZeroU32) -> Self {
        Self(Duration::from_secs(seconds.get() as u64))
    }

    /// Builds the lifetime from `limits.dialog_ttl_seconds`.
    pub fn from_limits(limits: &LimitsConfig) -> Self {
        Self::from_seconds(limits.dialog_ttl_seconds)
    }

    /// Expiry time of a dialog whose last step happened at `now`.
    ///
    /// Saturates at the maximum representable time.
    pub fn expires_at(self, now: DateTime<Utc>) -> DateTime<Utc> {
        TimeDelta::from_std(self.0)
            .ok()
            .and_then(|delta| now.checked_add_signed(delta))
            .unwrap_or(DateTime::<Utc>::MAX_UTC)
    }
}

impl Default for DialogTtl {
    fn default() -> Self {
        Self(Duration::from_secs(u64::from(DEFAULT_TTL_SECONDS)))
    }
}

#[cfg(test)]
mod tests {
    use crate::storage::test_util::now;

    use super::*;

    #[test]
    fn ttl_comes_from_config_and_saturates() {
        let limits = LimitsConfig::default();
        assert_eq!(
            DialogTtl::from_limits(&limits).0,
            Duration::from_secs(u64::from(limits.dialog_ttl_seconds.get()))
        );
        assert_eq!(DialogTtl::default().0, Duration::from_secs(600));
        assert_eq!(DialogTtl::from_limits(&limits), DialogTtl::default());
        assert_eq!(
            DialogTtl::default(),
            DialogTtl::from_seconds(NonZeroU32::new(600).unwrap())
        );
        assert_eq!(
            DialogTtl::default().expires_at(now()),
            now() + TimeDelta::minutes(10)
        );
        assert_eq!(
            DialogTtl::default().expires_at(DateTime::<Utc>::MAX_UTC),
            DateTime::<Utc>::MAX_UTC
        );
    }
}
