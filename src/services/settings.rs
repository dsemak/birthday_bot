//! Chat settings: reminders, time zone, time, language, 29 February rule, offsets, template.
//!
//! One operation is one transaction with exactly one `change_log` row; a no-op writes
//! nothing. Each column has its own setter, so a change never overwrites another setting
//! with a stale value. Switching reminders on resumes from now and never catches up.

use std::fmt;

use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use thiserror::Error;

pub use crate::services::birthdays::ChatTarget;

use crate::domain::{Feb29Policy, Template};
use crate::error::AppError;
use crate::i18n::Lang;
use crate::schedule::resume_last_processed;
use crate::storage::change_log::ChangeAction;
use crate::storage::chats::{Chat, ChatDefaults, NOTIFY_OFFSETS};
use crate::storage::{ChangeLogRepository, ChatRepository, Storage, StorageError, Transaction};

/// Step of the reminder time in minutes.
const NOTIFY_MINUTE_STEP: u16 = 5;

/// Minutes in a day; `notify_minute` is below this (`CHECK`).
const MINUTES_PER_DAY: u16 = 24 * 60;

/// Longest accepted time zone input in bytes (the `chats.timezone` `CHECK`).
const TIMEZONE_INPUT_MAX_BYTES: usize = 64;

/// The enabled "N days before" offsets, as a bit set so [`ChatSettings`] stays `Copy`.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct OffsetSet(u8);

impl OffsetSet {
    /// The offsets of a new chat: only "on the day".
    pub const DEFAULT: OffsetSet = OffsetSet(1);

    /// Bit of `days`, `None` for a value outside [`NOTIFY_OFFSETS`].
    fn bit(days: u8) -> Option<u8> {
        NOTIFY_OFFSETS
            .iter()
            .position(|&d| d == days)
            .and_then(|i| u32::try_from(i).ok())
            .map(|i| 1u8 << i)
    }

    /// The set of the given days; values outside [`NOTIFY_OFFSETS`] are ignored.
    pub fn from_days(days: &[u8]) -> Self {
        Self(
            days.iter()
                .filter_map(|&d| Self::bit(d))
                .fold(0, |a, b| a | b),
        )
    }

    /// Whether `days` is enabled.
    pub fn contains(self, days: u8) -> bool {
        Self::bit(days).is_some_and(|bit| self.0 & bit != 0)
    }

    /// The set with `days` switched on or off.
    #[must_use]
    pub fn with(self, days: u8, enabled: bool) -> Self {
        match Self::bit(days) {
            Some(bit) if enabled => Self(self.0 | bit),
            Some(bit) => Self(self.0 & !bit),
            None => self,
        }
    }

    /// Whether no offset is enabled.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// The enabled days, ascending.
    pub fn days(self) -> impl Iterator<Item = u8> {
        NOTIFY_OFFSETS
            .into_iter()
            .filter(move |&d| self.contains(d))
    }
}

impl Default for OffsetSet {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl fmt::Debug for OffsetSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.days()).finish()
    }
}

/// Settings of a chat as the settings screen shows them (no personal data).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChatSettings {
    /// Tri-state reminders flag: `None` = never set (treated as off).
    pub notifications_enabled: Option<bool>,
    /// Time zone.
    pub timezone: Tz,
    /// Local reminder time, minutes since midnight.
    pub notify_minute: u16,
    /// Rule for 29 February in non-leap years.
    pub feb29_policy: Feb29Policy,
    /// Interface language of the chat.
    pub language: Lang,
    /// Enabled "N days before" offsets.
    pub offsets: OffsetSet,
    /// Whether the chat has its own valid template; an invalid one counts as standard.
    pub custom_template: bool,
}

impl ChatSettings {
    /// Settings of a chat that has no row yet.
    pub fn defaults(defaults: &ChatDefaults, language: Lang) -> Self {
        Self {
            notifications_enabled: None,
            timezone: defaults.timezone,
            notify_minute: defaults.notify_minute,
            feb29_policy: Feb29Policy::Feb28,
            language,
            offsets: OffsetSet::DEFAULT,
            custom_template: false,
        }
    }

    /// Settings of a stored chat with its enabled `offsets`.
    fn from_chat(chat: &Chat, offsets: OffsetSet) -> Self {
        Self {
            notifications_enabled: chat.notifications_enabled,
            timezone: chat.timezone,
            notify_minute: chat.notify_minute,
            feb29_policy: chat.feb29_policy,
            language: chat.language,
            offsets,
            // Not logged here: the template readers log `template_invalid` already.
            custom_template: chat
                .template
                .as_deref()
                .is_some_and(|text| Template::parse(text).is_ok()),
        }
    }

    /// Whether reminders are sent: only an explicit `1` counts.
    pub fn is_notifications_on(&self) -> bool {
        self.notifications_enabled == Some(true)
    }
}

/// Settings of `chat_id` read from storage, `None` without a row.
async fn load_settings(
    conn: &mut impl ChatRepository,
    chat_id: i64,
) -> Result<Option<ChatSettings>, StorageError> {
    let Some(chat) = conn.get_chat(chat_id).await? else {
        return Ok(None);
    };
    let offsets = OffsetSet::from_days(&conn.get_chat_notify_offsets(chat_id).await?);
    Ok(Some(ChatSettings::from_chat(&chat, offsets)))
}

/// A change of one setting other than the reminders flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingChange {
    /// New time zone.
    Timezone(Tz),
    /// New local reminder time, minutes since midnight ([`validate_notify_minute`]).
    NotifyMinute(u16),
    /// New 29 February rule.
    Feb29(Feb29Policy),
    /// New interface language.
    Language(Lang),
    /// Switch the "N days before" offset `days` on or off.
    Offset {
        /// Days before the birthday.
        days: u8,
        /// `true` to switch on.
        enabled: bool,
    },
}

/// One user operation of the settings screen, a command or an alias.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    /// Switch reminders on or off. Journaled as `notifications`.
    Notifications(bool),
    /// Change one setting. Journaled as `settings`.
    Change(SettingChange),
}

impl Operation {
    /// Stable code for logs.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Notifications(true) => "notifications_on",
            Self::Notifications(false) => "notifications_off",
            Self::Change(SettingChange::Timezone(_)) => "timezone",
            Self::Change(SettingChange::NotifyMinute(_)) => "notify_time",
            Self::Change(SettingChange::Feb29(_)) => "feb29_policy",
            Self::Change(SettingChange::Language(_)) => "language",
            Self::Change(SettingChange::Offset { .. }) => "notify_offset",
        }
    }

    /// The journal action of the operation.
    pub const fn action(&self) -> ChangeAction {
        match self {
            Self::Notifications(_) => ChangeAction::Notifications,
            Self::Change(_) => ChangeAction::Settings,
        }
    }

    /// Whether the operation would change `current`.
    fn is_change_for(&self, current: &ChatSettings) -> bool {
        match *self {
            Self::Notifications(enabled) => current.notifications_enabled != Some(enabled),
            Self::Change(SettingChange::Timezone(tz)) => current.timezone != tz,
            Self::Change(SettingChange::NotifyMinute(minute)) => current.notify_minute != minute,
            Self::Change(SettingChange::Feb29(policy)) => current.feb29_policy != policy,
            Self::Change(SettingChange::Language(lang)) => current.language != lang,
            Self::Change(SettingChange::Offset { days, enabled }) => {
                current.offsets.contains(days) != enabled
            }
        }
    }
}

/// Result of an operation.
#[derive(Debug, Clone, Copy)]
pub struct Applied {
    /// Settings after the operation.
    pub settings: ChatSettings,
    /// `false` if the value was already set and nothing was written.
    pub changed: bool,
}

/// Error of an operation: invalid value or storage failure.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum SettingsError {
    /// The reminder time is out of range or not on the 5-minute step.
    #[error(transparent)]
    Time(TimeInputError),
    /// The offset cannot be changed this way.
    #[error(transparent)]
    Offset(OffsetError),
    /// The storage layer failed.
    #[error(transparent)]
    Storage(StorageError),
}

impl AppError {
    /// Maps a settings error; invalid time or offset values are internal.
    pub fn from_settings(error: SettingsError) -> Self {
        match error {
            SettingsError::Storage(storage) => AppError::from_storage(storage),
            SettingsError::Time(time) => AppError::internal("services.settings.time", time),
            SettingsError::Offset(offset) => AppError::internal("services.settings.offset", offset),
        }
    }
}

/// Why an offset change was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum OffsetError {
    /// The value is not one of [`NOTIFY_OFFSETS`].
    #[error("unknown notify offset")]
    Unknown,
    /// Switching off the only enabled offset would silently stop reminders.
    #[error("the last notify offset cannot be switched off")]
    LastOffset,
}

/// Applies `operation` on the caller's write transaction; the caller commits.
///
/// An invalid time or offset is an error and nothing is written.
pub async fn apply_in(
    conn: &mut (impl ChatRepository + ChangeLogRepository),
    target: &ChatTarget<'_>,
    actor_user_id: Option<i64>,
    operation: Operation,
    defaults: &ChatDefaults,
    now: DateTime<Utc>,
) -> Result<Applied, SettingsError> {
    if let Operation::Change(SettingChange::NotifyMinute(minute)) = operation {
        validate_notify_minute(minute).map_err(SettingsError::Time)?;
    }
    let chat_id = target.chat_id;
    let current = match load_settings(conn, chat_id)
        .await
        .map_err(SettingsError::Storage)?
    {
        Some(settings) => settings,
        None => ChatSettings::defaults(defaults, row_language(target, defaults)),
    };
    if let Operation::Change(SettingChange::Offset { days, enabled }) = operation {
        if !NOTIFY_OFFSETS.contains(&days) {
            return Err(SettingsError::Offset(OffsetError::Unknown));
        }
        if !enabled && current.offsets.with(days, false).is_empty() {
            return Err(SettingsError::Offset(OffsetError::LastOffset));
        }
    }
    if !operation.is_change_for(&current) {
        return Ok(Applied {
            settings: current,
            changed: false,
        });
    }
    conn.ensure_chat(chat_id, target.kind, target.language_code, defaults, now)
        .await
        .map_err(SettingsError::Storage)?;
    let chat = conn
        .get_chat(chat_id)
        .await
        .map_err(SettingsError::Storage)?
        .ok_or(SettingsError::Storage(StorageError::NotFound))?;
    match operation {
        Operation::Notifications(true) => {
            conn.set_chat_notifications_enabled(chat_id, true, now)
                .await
                .map_err(SettingsError::Storage)?;
            // A resume never catches up the time the reminders were off.
            let resume = resume_last_processed(now, chat.timezone, chat.notify_minute);
            conn.set_chat_last_processed_date(chat_id, resume)
                .await
                .map_err(SettingsError::Storage)?;
        }
        Operation::Notifications(false) => {
            conn.set_chat_notifications_enabled(chat_id, false, now)
                .await
                .map_err(SettingsError::Storage)?;
        }
        Operation::Change(SettingChange::Timezone(tz)) => {
            conn.set_chat_timezone(chat_id, tz, now)
                .await
                .map_err(SettingsError::Storage)?;
        }
        Operation::Change(SettingChange::NotifyMinute(minute)) => {
            conn.set_chat_notify_minute(chat_id, minute, now)
                .await
                .map_err(SettingsError::Storage)?;
        }
        Operation::Change(SettingChange::Feb29(policy)) => {
            conn.set_chat_feb29_policy(chat_id, policy, now)
                .await
                .map_err(SettingsError::Storage)?;
        }
        Operation::Change(SettingChange::Language(lang)) => {
            conn.set_chat_language(chat_id, lang, now)
                .await
                .map_err(SettingsError::Storage)?;
        }
        Operation::Change(SettingChange::Offset { days, enabled }) => {
            conn.set_chat_notify_offset(chat_id, days, enabled, now)
                .await
                .map_err(SettingsError::Storage)?;
        }
    }
    conn.record_change(chat_id, actor_user_id, operation.action(), None, now)
        .await
        .map_err(SettingsError::Storage)?;
    let after = load_settings(conn, chat_id)
        .await
        .map_err(SettingsError::Storage)?
        .ok_or(SettingsError::Storage(StorageError::NotFound))?;
    Ok(Applied {
        settings: after,
        changed: true,
    })
}

/// Sets (`Some`) or resets (`None`) the template on the caller's write transaction.
pub async fn apply_template_in(
    conn: &mut (impl ChatRepository + ChangeLogRepository),
    target: &ChatTarget<'_>,
    actor_user_id: Option<i64>,
    template: Option<&Template>,
    defaults: &ChatDefaults,
    now: DateTime<Utc>,
) -> Result<Applied, SettingsError> {
    let chat_id = target.chat_id;
    let stored = conn
        .get_chat(chat_id)
        .await
        .map_err(SettingsError::Storage)?;
    let new_text = template.map(Template::as_str);
    let unchanged = match &stored {
        Some(chat) => chat.template.as_deref() == new_text,
        None => new_text.is_none(),
    };
    if unchanged {
        let settings = match load_settings(conn, chat_id)
            .await
            .map_err(SettingsError::Storage)?
        {
            Some(settings) => settings,
            None => ChatSettings::defaults(defaults, row_language(target, defaults)),
        };
        return Ok(Applied {
            settings,
            changed: false,
        });
    }
    conn.ensure_chat(chat_id, target.kind, target.language_code, defaults, now)
        .await
        .map_err(SettingsError::Storage)?;
    conn.set_chat_template(chat_id, new_text, now)
        .await
        .map_err(SettingsError::Storage)?;
    conn.record_change(chat_id, actor_user_id, ChangeAction::Settings, None, now)
        .await
        .map_err(SettingsError::Storage)?;
    let after = load_settings(conn, chat_id)
        .await
        .map_err(SettingsError::Storage)?
        .ok_or(SettingsError::Storage(StorageError::NotFound))?;
    Ok(Applied {
        settings: after,
        changed: true,
    })
}

/// Language a lazily created row gets ([`ChatRepository::ensure_chat`]).
fn row_language(target: &ChatTarget<'_>, defaults: &ChatDefaults) -> Lang {
    target
        .language_code
        .and_then(Lang::from_language_code)
        .unwrap_or(defaults.language)
}

/// Service of chat settings. Cheap to clone (the storage handle is shared).
#[derive(Debug, Clone)]
pub struct SettingsService<S> {
    db: S,
    chat_defaults: ChatDefaults,
}

impl<S: Storage> SettingsService<S> {
    /// Creates the service; `chat_defaults` apply to lazily created chat rows.
    pub fn new(db: S, chat_defaults: ChatDefaults) -> Self {
        Self { db, chat_defaults }
    }

    /// Current settings of the chat; without a row, the defaults with `fallback_lang`.
    pub async fn get_settings(
        &self,
        chat_id: i64,
        fallback_lang: Lang,
    ) -> Result<ChatSettings, AppError> {
        let mut conn = self.db.session().await.map_err(AppError::from_storage)?;
        Ok(
            match load_settings(&mut conn, chat_id)
                .await
                .map_err(AppError::from_storage)?
            {
                Some(settings) => settings,
                None => ChatSettings::defaults(&self.chat_defaults, fallback_lang),
            },
        )
    }

    /// The chat's greeting template, `None` for the standard text.
    ///
    /// A stored text that no longer parses counts as the standard text and is logged.
    pub async fn template(&self, chat_id: i64) -> Result<Option<Template>, AppError> {
        let mut conn = self.db.session().await.map_err(AppError::from_storage)?;
        let stored = conn
            .get_chat(chat_id)
            .await
            .map_err(AppError::from_storage)?
            .and_then(|chat| chat.template);
        Ok(stored.and_then(|text| parse_stored_template(chat_id, &text)))
    }

    /// Sets or resets the template in its own transaction.
    pub async fn set_template(
        &self,
        target: &ChatTarget<'_>,
        actor_user_id: Option<i64>,
        template: Option<&Template>,
        now: DateTime<Utc>,
    ) -> Result<Applied, AppError> {
        let mut tx = self.db.begin().await.map_err(AppError::from_storage)?;
        let applied = apply_template_in(
            &mut tx,
            target,
            actor_user_id,
            template,
            &self.chat_defaults,
            now,
        )
        .await
        .map_err(AppError::from_settings)?;
        Transaction::commit(tx)
            .await
            .map_err(AppError::from_storage)?;
        log_template(target.chat_id, template.is_some(), &applied);
        Ok(applied)
    }

    /// Applies `operation` in its own transaction and commits it before returning.
    ///
    /// Callers validate input first, so an invalid reminder time is an internal error.
    pub async fn apply(
        &self,
        target: &ChatTarget<'_>,
        actor_user_id: Option<i64>,
        operation: Operation,
        now: DateTime<Utc>,
    ) -> Result<Applied, AppError> {
        let mut tx = self.db.begin().await.map_err(AppError::from_storage)?;
        let applied = apply_in(
            &mut tx,
            target,
            actor_user_id,
            operation,
            &self.chat_defaults,
            now,
        )
        .await
        .map_err(AppError::from_settings)?;
        Transaction::commit(tx)
            .await
            .map_err(AppError::from_storage)?;
        log_applied(target.chat_id, operation, &applied);
        Ok(applied)
    }
}

/// Parses a stored template; an invalid one is logged and treated as the standard text.
pub fn parse_stored_template(chat_id: i64, text: &str) -> Option<Template> {
    match Template::parse(text) {
        Ok(template) => Some(template),
        Err(error) => {
            tracing::warn!(
                event = "template_invalid",
                chat_id,
                error_code = error.code(),
                "stored template is not valid, the standard text is used"
            );
            None
        }
    }
}

/// Logs a template change: chat id and codes only, never the text.
pub fn log_template(chat_id: i64, set: bool, applied: &Applied) {
    tracing::info!(
        event = "settings_changed",
        chat_id,
        operation = if set {
            "template_set"
        } else {
            "template_reset"
        },
        changed = applied.changed,
        "chat settings operation"
    );
}

/// Logs an applied operation: chat id and codes only.
pub fn log_applied(chat_id: i64, operation: Operation, applied: &Applied) {
    tracing::info!(
        event = "settings_changed",
        chat_id,
        operation = operation.code(),
        changed = applied.changed,
        "chat settings operation"
    );
}

/// Why a time zone input was rejected. Carries no input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum TimezoneInputError {
    /// Nothing was typed.
    #[error("empty time zone")]
    Empty,
    /// Longer than [`TIMEZONE_INPUT_MAX_BYTES`].
    #[error("time zone input too long")]
    TooLong,
    /// Not an IANA name nor a `UTC±N[:MM]` offset.
    #[error("unknown time zone")]
    Unknown,
    /// A well-formed offset that no supported zone has.
    #[error("unsupported UTC offset")]
    UnsupportedOffset,
}

/// Fixed-offset zones for `UTC±N:MM` input (`Etc/GMT±N` covers whole hours only),
/// keyed by minutes east of UTC.
const HALF_HOUR_ZONES: [(i32, Tz); 8] = [
    (-9 * 60 - 30, Tz::Pacific__Marquesas),
    (3 * 60 + 30, Tz::Asia__Tehran),
    (4 * 60 + 30, Tz::Asia__Kabul),
    (5 * 60 + 30, Tz::Asia__Kolkata),
    (5 * 60 + 45, Tz::Asia__Kathmandu),
    (6 * 60 + 30, Tz::Asia__Yangon),
    (8 * 60 + 45, Tz::Australia__Eucla),
    (9 * 60 + 30, Tz::Australia__Darwin),
];

/// Parses a time zone typed by the user: an IANA name (case-insensitive) or `UTC±N[:MM]`.
pub fn parse_timezone(input: &str) -> Result<Tz, TimezoneInputError> {
    let input = input.trim();
    if input.is_empty() {
        return Err(TimezoneInputError::Empty);
    }
    if input.len() > TIMEZONE_INPUT_MAX_BYTES {
        return Err(TimezoneInputError::TooLong);
    }
    if let Some(offset) = offset_part(input) {
        return parse_offset(offset);
    }
    if let Ok(tz) = input.parse::<Tz>() {
        return Ok(tz);
    }
    chrono_tz::TZ_VARIANTS
        .iter()
        .copied()
        .find(|tz| tz.name().eq_ignore_ascii_case(input))
        .ok_or(TimezoneInputError::Unknown)
}

/// The part after `UTC`/`GMT` if `input` is an offset form, otherwise `None`.
fn offset_part(input: &str) -> Option<&str> {
    let prefix = input.get(..3)?;
    if !(prefix.eq_ignore_ascii_case("utc") || prefix.eq_ignore_ascii_case("gmt")) {
        return None;
    }
    let rest = input.get(3..)?.trim_start();
    let is_offset =
        rest.is_empty() || rest.starts_with('+') || rest.starts_with('-') || rest.starts_with('−');
    is_offset.then_some(rest)
}

/// Parses `±H[H][:MM]` (or empty for UTC) into a zone.
fn parse_offset(rest: &str) -> Result<Tz, TimezoneInputError> {
    if rest.is_empty() {
        return Ok(Tz::UTC);
    }
    let (negative, digits) = if let Some(digits) = rest.strip_prefix('+') {
        (false, digits)
    } else if let Some(digits) = rest.strip_prefix('-') {
        (true, digits)
    } else if let Some(digits) = rest.strip_prefix('−') {
        (true, digits)
    } else {
        return Err(TimezoneInputError::Unknown);
    };
    let digits = digits.trim_start();
    let (hours, minutes) = match digits.split_once(':') {
        Some((hours, minutes)) => (hours, Some(minutes)),
        None => (digits, None),
    };
    let hours = parse_small_number(hours, 2).ok_or(TimezoneInputError::Unknown)?;
    let minutes = match minutes {
        Some(minutes) if minutes.len() == 2 => {
            parse_small_number(minutes, 2).ok_or(TimezoneInputError::Unknown)?
        }
        Some(_) => return Err(TimezoneInputError::Unknown),
        None => 0,
    };
    if minutes >= 60 {
        return Err(TimezoneInputError::Unknown);
    }
    let max_hours = if negative { 12 } else { 14 };
    if hours > max_hours || (hours == max_hours && minutes > 0) {
        return Err(TimezoneInputError::UnsupportedOffset);
    }
    if minutes == 0 {
        if hours == 0 {
            return Ok(Tz::UTC);
        }
        // IANA `Etc/GMT±N` has the inverted sign: UTC+3 is `Etc/GMT-3`.
        let name = format!("Etc/GMT{}{hours}", if negative { '+' } else { '-' });
        return name
            .parse::<Tz>()
            .map_err(|_| TimezoneInputError::UnsupportedOffset);
    }
    let total = i32::from(hours) * 60 + i32::from(minutes);
    let total = if negative { -total } else { total };
    HALF_HOUR_ZONES
        .iter()
        .find(|(offset, _)| *offset == total)
        .map(|(_, tz)| *tz)
        .ok_or(TimezoneInputError::UnsupportedOffset)
}

/// Parses 1..=`max_len` ASCII digits.
fn parse_small_number(text: &str, max_len: usize) -> Option<u8> {
    if text.is_empty() || text.len() > max_len || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// Label of a time zone for the user; `Etc/GMT∓N` is shown as `UTC±N` (IANA inverts the sign).
pub fn timezone_label(tz: Tz) -> String {
    let name = tz.name();
    if matches!(
        name,
        "UTC" | "Etc/UTC" | "Etc/GMT" | "Etc/GMT0" | "Etc/GMT+0" | "Etc/GMT-0" | "GMT"
    ) {
        return "UTC".to_owned();
    }
    if let Some(rest) = name.strip_prefix("Etc/GMT") {
        if let Some(hours) = rest.strip_prefix('-') {
            return format!("UTC+{hours}");
        }
        if let Some(hours) = rest.strip_prefix('+') {
            return format!("UTC-{hours}");
        }
    }
    name.to_owned()
}

/// Why a reminder time was rejected. Carries no input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum TimeInputError {
    /// Not `HH:MM`.
    #[error("time is not in HH:MM format")]
    Format,
    /// Hour above 23 or minute above 59.
    #[error("time out of range")]
    Range,
    /// Minutes are not a multiple of [`NOTIFY_MINUTE_STEP`].
    #[error("time is not on the 5-minute step")]
    Step,
}

/// Parses a reminder time `HH:MM` into minutes since midnight, on the 5-minute step.
pub fn parse_notify_time(input: &str) -> Result<u16, TimeInputError> {
    let input = input.trim();
    let (hours, minutes) = input
        .split_once(':')
        .or_else(|| input.split_once('.'))
        .ok_or(TimeInputError::Format)?;
    if minutes.len() != 2 {
        return Err(TimeInputError::Format);
    }
    let hours = parse_small_number(hours, 2).ok_or(TimeInputError::Format)?;
    let minutes = parse_small_number(minutes, 2).ok_or(TimeInputError::Format)?;
    if hours > 23 || minutes > 59 {
        return Err(TimeInputError::Range);
    }
    validate_notify_minute(u16::from(hours) * 60 + u16::from(minutes))
}

/// Checks a reminder time in minutes since midnight, so forged button data is rejected too.
pub fn validate_notify_minute(minute: u16) -> Result<u16, TimeInputError> {
    if minute >= MINUTES_PER_DAY {
        return Err(TimeInputError::Range);
    }
    if !minute.is_multiple_of(NOTIFY_MINUTE_STEP) {
        return Err(TimeInputError::Step);
    }
    Ok(minute)
}

/// Formats minutes since midnight as `HH:MM`.
pub fn format_minute(minute: u16) -> String {
    format!("{:02}:{:02}", minute / 60, minute % 60)
}

#[cfg(test)]
mod tests {
    use chrono::{Duration, NaiveDate, TimeZone};

    use super::*;
    use crate::storage::chats::ChatKind;
    use crate::storage::sqlite::SqliteStorage;
    use crate::storage::test_util::{db, now};

    const CHAT: i64 = -1_005;
    const ACTOR: Option<i64> = Some(777);
    const TARGET: ChatTarget<'static> = ChatTarget {
        chat_id: CHAT,
        kind: ChatKind::Supergroup,
        language_code: Some("ru"),
    };

    fn service(db: &SqliteStorage) -> SettingsService<SqliteStorage> {
        SettingsService::new(db.clone(), ChatDefaults::default())
    }

    async fn journal(db: &SqliteStorage) -> Vec<(String, Option<i64>, Option<i64>)> {
        sqlx::query_as("SELECT action, actor_user_id, entity_id FROM change_log ORDER BY id")
            .fetch_all(db.pool())
            .await
            .unwrap()
    }

    async fn chat(db: &SqliteStorage) -> Chat {
        let mut conn = db.session().await.unwrap();
        conn.get_chat(CHAT).await.unwrap().unwrap()
    }

    async fn ensure(db: &SqliteStorage) {
        let mut tx = db.begin().await.unwrap();
        tx.ensure_chat(
            CHAT,
            ChatKind::Supergroup,
            Some("ru"),
            &ChatDefaults::default(),
            now(),
        )
        .await
        .unwrap();
        Transaction::commit(tx).await.unwrap();
    }

    fn change(change: SettingChange) -> Operation {
        Operation::Change(change)
    }

    /// Every field except `updated_at` and the field the change targets.
    fn others(chat: &Chat, operation: Operation) -> Chat {
        let mut copy = chat.clone();
        copy.updated_at = 0;
        match operation {
            Operation::Notifications(_) => {
                copy.notifications_enabled = None;
                copy.last_processed_date = None;
            }
            Operation::Change(SettingChange::Timezone(_)) => copy.timezone = Tz::UTC,
            Operation::Change(SettingChange::NotifyMinute(_)) => copy.notify_minute = 0,
            Operation::Change(SettingChange::Feb29(_)) => copy.feb29_policy = Feb29Policy::Feb28,
            Operation::Change(SettingChange::Language(_)) => copy.language = Lang::Ru,
            Operation::Change(SettingChange::Offset { .. }) => {}
        }
        copy
    }

    #[tokio::test]
    async fn settings_change_writes_exactly_one_row() {
        let db = db().await;
        let service = service(&db);
        let operations = [
            change(SettingChange::Timezone(Tz::Asia__Almaty)),
            change(SettingChange::NotifyMinute(15 * 60 + 30)),
            change(SettingChange::Feb29(Feb29Policy::Mar1)),
            change(SettingChange::Language(Lang::En)),
        ];
        for (index, operation) in operations.into_iter().enumerate() {
            let applied = service
                .apply(&TARGET, ACTOR, operation, now())
                .await
                .unwrap();
            assert!(applied.changed, "{operation:?}");
            let rows = journal(&db).await;
            assert_eq!(rows.len(), index + 1, "{operation:?}");
            assert_eq!(
                rows.last().unwrap(),
                &("settings".to_owned(), ACTOR, None),
                "{operation:?}"
            );
        }
    }

    #[tokio::test]
    async fn notifications_toggle_writes_exactly_one_row() {
        let db = db().await;
        let service = service(&db);
        service
            .apply(&TARGET, ACTOR, Operation::Notifications(true), now())
            .await
            .unwrap();
        assert_eq!(
            journal(&db).await,
            vec![("notifications".to_owned(), ACTOR, None)]
        );
        service
            .apply(&TARGET, None, Operation::Notifications(false), now())
            .await
            .unwrap();
        assert_eq!(
            journal(&db).await,
            vec![
                ("notifications".to_owned(), ACTOR, None),
                ("notifications".to_owned(), None, None),
            ]
        );
    }

    #[tokio::test]
    async fn unchanged_value_writes_nothing() {
        let db = db().await;
        let service = service(&db);
        // A chat without a row: the defaults are already Moscow and feb28.
        let applied = service
            .apply(
                &TARGET,
                ACTOR,
                change(SettingChange::Timezone(Tz::Europe__Moscow)),
                now(),
            )
            .await
            .unwrap();
        assert!(!applied.changed);
        let mut conn = db.session().await.unwrap();
        assert!(conn.get_chat(CHAT).await.unwrap().is_none());
        drop(conn);
        service
            .apply(&TARGET, ACTOR, Operation::Notifications(true), now())
            .await
            .unwrap();
        let before = chat(&db).await;
        let later = now() + Duration::hours(1);
        let applied = service
            .apply(&TARGET, ACTOR, Operation::Notifications(true), later)
            .await
            .unwrap();
        assert!(!applied.changed);
        assert_eq!(chat(&db).await, before);
        assert_eq!(journal(&db).await.len(), 1);
    }

    #[tokio::test]
    async fn rolled_back_operation_leaves_no_row() {
        let db = db().await;
        ensure(&db).await;
        let before = chat(&db).await;
        {
            let mut tx = db.begin().await.unwrap();
            let applied = apply_in(
                &mut tx,
                &TARGET,
                ACTOR,
                change(SettingChange::Language(Lang::En)),
                &ChatDefaults::default(),
                now(),
            )
            .await
            .unwrap();
            assert!(applied.changed);
            // Dropped without commit.
        }
        assert_eq!(chat(&db).await, before);
        assert!(journal(&db).await.is_empty());
    }

    #[tokio::test]
    async fn failed_journal_write_rolls_back_the_setting() {
        let db = db().await;
        ensure(&db).await;
        let before = chat(&db).await;
        sqlx::query(
            "CREATE TRIGGER fail_journal BEFORE INSERT ON change_log \
             BEGIN SELECT RAISE(ABORT, 'synthetic failure'); END",
        )
        .execute(db.pool())
        .await
        .unwrap();
        let service = service(&db);
        for operation in [
            change(SettingChange::NotifyMinute(8 * 60)),
            Operation::Notifications(true),
        ] {
            let result = service.apply(&TARGET, ACTOR, operation, now()).await;
            assert!(
                matches!(result, Err(AppError::Internal(_))),
                "{operation:?}"
            );
            assert_eq!(chat(&db).await, before, "{operation:?}");
        }
        assert!(journal(&db).await.is_empty());
    }

    #[tokio::test]
    async fn each_setting_round_trips_without_touching_others() {
        let db = db().await;
        let service = service(&db);
        // Non-default values first, so a reset to a default would be visible.
        let setup = [
            Operation::Notifications(true),
            change(SettingChange::Timezone(Tz::Asia__Vladivostok)),
            change(SettingChange::NotifyMinute(7 * 60 + 45)),
            change(SettingChange::Feb29(Feb29Policy::Mar1)),
            change(SettingChange::Language(Lang::En)),
        ];
        for operation in setup {
            service
                .apply(&TARGET, ACTOR, operation, now())
                .await
                .unwrap();
        }
        let operations = [
            Operation::Notifications(false),
            Operation::Notifications(true),
            change(SettingChange::Timezone(Tz::Europe__Berlin)),
            change(SettingChange::NotifyMinute(21 * 60 + 5)),
            change(SettingChange::Feb29(Feb29Policy::Feb28)),
            change(SettingChange::Language(Lang::Ru)),
        ];
        for operation in operations {
            let before = chat(&db).await;
            let applied = service
                .apply(&TARGET, ACTOR, operation, now())
                .await
                .unwrap();
            let after = chat(&db).await;
            assert_eq!(
                others(&after, operation),
                others(&before, operation),
                "{operation:?} touched another setting"
            );
            let offsets = OffsetSet::from_days(&{
                let mut conn = db.session().await.unwrap();
                conn.get_chat_notify_offsets(CHAT).await.unwrap()
            });
            assert_eq!(applied.settings, ChatSettings::from_chat(&after, offsets));
            // The changed field itself round-trips.
            let ok = match operation {
                Operation::Notifications(enabled) => after.notifications_enabled == Some(enabled),
                Operation::Change(SettingChange::Timezone(tz)) => after.timezone == tz,
                Operation::Change(SettingChange::NotifyMinute(m)) => after.notify_minute == m,
                Operation::Change(SettingChange::Feb29(p)) => after.feb29_policy == p,
                Operation::Change(SettingChange::Language(l)) => after.language == l,
                Operation::Change(SettingChange::Offset { days, enabled }) => {
                    offsets.contains(days) == enabled
                }
            };
            assert!(ok, "{operation:?} not stored: {:?}", applied.settings);
        }
    }

    #[tokio::test]
    async fn settings_keep_template_offsets_and_hints() {
        let db = db().await;
        ensure(&db).await;
        {
            let mut tx = db.begin().await.unwrap();
            tx.set_chat_template(CHAT, Some("tpl"), now())
                .await
                .unwrap();
            tx.set_chat_notify_offset(CHAT, 3, true, now())
                .await
                .unwrap();
            tx.mark_chat_hints_shown(CHAT, 1).await.unwrap();
            Transaction::commit(tx).await.unwrap();
        }
        let service = service(&db);
        for operation in [
            Operation::Notifications(true),
            change(SettingChange::Timezone(Tz::UTC)),
            change(SettingChange::NotifyMinute(0)),
            change(SettingChange::Feb29(Feb29Policy::Mar1)),
            change(SettingChange::Language(Lang::En)),
        ] {
            service
                .apply(&TARGET, ACTOR, operation, now())
                .await
                .unwrap();
        }
        let after = chat(&db).await;
        assert_eq!(after.template.as_deref(), Some("tpl"));
        assert_eq!(after.hints_shown, 1);
        let mut conn = db.session().await.unwrap();
        assert_eq!(
            conn.get_chat_notify_offsets(CHAT).await.unwrap(),
            vec![0, 3]
        );
    }

    #[tokio::test]
    async fn setting_in_chat_without_row_creates_it_with_language() {
        let db = db().await;
        let target = ChatTarget {
            chat_id: CHAT,
            kind: ChatKind::Supergroup,
            language_code: Some("en-US"),
        };
        service(&db)
            .apply(
                &target,
                ACTOR,
                change(SettingChange::NotifyMinute(9 * 60)),
                now(),
            )
            .await
            .unwrap();
        let row = chat(&db).await;
        assert_eq!(row.notify_minute, 9 * 60);
        assert_eq!(row.language, Lang::En);
        // Only an explicit switch changes the reminders flag.
        assert_eq!(row.notifications_enabled, None);
    }

    /// 2026-01-01 at `hour`:`minute` UTC.
    fn at(hour: u32, minute: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 1, 1, hour, minute, 0).unwrap()
    }

    fn date(day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 1, day).unwrap()
    }

    async fn set_lpd(db: &SqliteStorage, value: NaiveDate) {
        let mut tx = db.begin().await.unwrap();
        tx.set_chat_last_processed_date(CHAT, value).await.unwrap();
        Transaction::commit(tx).await.unwrap();
    }

    #[tokio::test]
    async fn enable_before_slot_resumes_from_yesterday() {
        let db = db().await;
        ensure(&db).await;
        // Disabled a week ago: the date is frozen.
        let service = service(&db);
        service
            .apply(&TARGET, ACTOR, Operation::Notifications(false), at(6, 0))
            .await
            .unwrap();
        set_lpd(&db, NaiveDate::from_ymd_opt(2025, 12, 24).unwrap()).await;
        // 06:00 UTC = 09:00 MSK, slot 10:00 MSK has not come yet.
        service
            .apply(&TARGET, ACTOR, Operation::Notifications(true), at(6, 0))
            .await
            .unwrap();
        let row = chat(&db).await;
        assert_eq!(row.notifications_enabled, Some(true));
        assert_eq!(
            row.last_processed_date,
            Some(NaiveDate::from_ymd_opt(2025, 12, 31).unwrap())
        );
    }

    #[tokio::test]
    async fn enable_after_slot_resumes_from_today() {
        let db = db().await;
        ensure(&db).await;
        set_lpd(&db, NaiveDate::from_ymd_opt(2025, 12, 1).unwrap()).await;
        // NULL → 1 at 11:00 MSK, after the 10:00 slot: no catch-up.
        service(&db)
            .apply(&TARGET, ACTOR, Operation::Notifications(true), at(8, 0))
            .await
            .unwrap();
        assert_eq!(chat(&db).await.last_processed_date, Some(date(1)));
    }

    #[tokio::test]
    async fn disable_and_reenable_of_enabled_chat_keeps_date_rules() {
        let db = db().await;
        let service = service(&db);
        service
            .apply(&TARGET, ACTOR, Operation::Notifications(true), at(8, 0))
            .await
            .unwrap();
        // Switching on an enabled chat is a no-op: the date is kept.
        set_lpd(&db, NaiveDate::from_ymd_opt(2025, 12, 30).unwrap()).await;
        service
            .apply(&TARGET, ACTOR, Operation::Notifications(true), at(9, 0))
            .await
            .unwrap();
        assert_eq!(
            chat(&db).await.last_processed_date,
            Some(NaiveDate::from_ymd_opt(2025, 12, 30).unwrap())
        );
        // Switching off keeps (freezes) the date.
        service
            .apply(&TARGET, ACTOR, Operation::Notifications(false), at(9, 0))
            .await
            .unwrap();
        let row = chat(&db).await;
        assert_eq!(row.notifications_enabled, Some(false));
        assert_eq!(
            row.last_processed_date,
            Some(NaiveDate::from_ymd_opt(2025, 12, 30).unwrap())
        );
    }

    #[tokio::test]
    async fn timezone_or_time_change_keeps_last_processed_date() {
        let db = db().await;
        let service = service(&db);
        service
            .apply(&TARGET, ACTOR, Operation::Notifications(true), at(8, 0))
            .await
            .unwrap();
        let before = chat(&db).await.last_processed_date;
        service
            .apply(
                &TARGET,
                ACTOR,
                change(SettingChange::Timezone(Tz::America__Los_Angeles)),
                at(8, 0),
            )
            .await
            .unwrap();
        service
            .apply(
                &TARGET,
                ACTOR,
                change(SettingChange::NotifyMinute(23 * 60)),
                at(8, 0),
            )
            .await
            .unwrap();
        assert_eq!(chat(&db).await.last_processed_date, before);
    }

    #[tokio::test]
    async fn time_change_moves_the_next_slot_at_once() {
        use crate::schedule::plan_slots;
        let db = db().await;
        let service = service(&db);
        // Enabled at 05:00 UTC (08:00 MSK): resume from yesterday.
        service
            .apply(&TARGET, ACTOR, Operation::Notifications(true), at(5, 0))
            .await
            .unwrap();
        service
            .apply(
                &TARGET,
                ACTOR,
                change(SettingChange::NotifyMinute(15 * 60)),
                at(5, 0),
            )
            .await
            .unwrap();
        let due = |row: &Chat, now| {
            plan_slots(
                now,
                row.timezone,
                row.notify_minute,
                row.last_processed_date,
                1,
            )
            .due
        };
        // 09:30 MSK: the 15:00 slot has not come.
        let row = chat(&db).await;
        assert!(due(&row, at(6, 30)).is_empty());
        // Change to 09:00: the slot of today is due on the very next tick.
        service
            .apply(
                &TARGET,
                ACTOR,
                change(SettingChange::NotifyMinute(9 * 60)),
                at(6, 30),
            )
            .await
            .unwrap();
        let row = chat(&db).await;
        assert_eq!(due(&row, at(6, 31)), vec![date(1)]);
        // A time zone change applies just as fast: Vladivostok (UTC+10)
        // at 06:31 UTC is 16:31, past its 09:00 slot.
        service
            .apply(
                &TARGET,
                ACTOR,
                change(SettingChange::Timezone(Tz::Asia__Vladivostok)),
                at(6, 31),
            )
            .await
            .unwrap();
        let row = chat(&db).await;
        assert_eq!(due(&row, at(6, 32)), vec![date(1)]);
    }

    #[tokio::test]
    async fn invalid_time_is_rejected_without_writes() {
        let db = db().await;
        let service = service(&db);
        for minute in [1_440, 603, 1_439] {
            let result = service
                .apply(
                    &TARGET,
                    ACTOR,
                    change(SettingChange::NotifyMinute(minute)),
                    now(),
                )
                .await;
            assert!(result.is_err(), "{minute}");
        }
        let mut conn = db.session().await.unwrap();
        assert!(conn.get_chat(CHAT).await.unwrap().is_none());
        drop(conn);
        assert!(journal(&db).await.is_empty());
    }

    #[tokio::test]
    async fn get_reads_defaults_without_creating_a_row() {
        let db = db().await;
        let service = service(&db);
        let settings = service.get_settings(CHAT, Lang::En).await.unwrap();
        assert_eq!(
            settings,
            ChatSettings::defaults(&ChatDefaults::default(), Lang::En)
        );
        assert_eq!(settings.timezone, Tz::Europe__Moscow);
        assert_eq!(settings.notify_minute, 600);
        assert!(!settings.is_notifications_on());
        let mut conn = db.session().await.unwrap();
        assert!(conn.get_chat(CHAT).await.unwrap().is_none());
    }

    #[test]
    fn parse_timezone_accepts_iana_names() {
        assert_eq!(parse_timezone("Europe/Moscow"), Ok(Tz::Europe__Moscow));
        assert_eq!(parse_timezone("  asia/tbilisi "), Ok(Tz::Asia__Tbilisi));
        assert_eq!(
            parse_timezone("AMERICA/SAO_PAULO"),
            Ok(Tz::America__Sao_Paulo)
        );
        assert_eq!(parse_timezone("Europe/Kyiv"), Ok(Tz::Europe__Kyiv));
    }

    #[test]
    fn parse_timezone_accepts_utc_offsets() {
        assert_eq!(parse_timezone("UTC"), Ok(Tz::UTC));
        assert_eq!(parse_timezone("utc+0"), Ok(Tz::UTC));
        assert_eq!(parse_timezone("UTC+3"), Ok(Tz::Etc__GMTMinus3));
        assert_eq!(parse_timezone("UTC +03:00"), Ok(Tz::Etc__GMTMinus3));
        assert_eq!(parse_timezone("GMT-5"), Ok(Tz::Etc__GMTPlus5));
        assert_eq!(parse_timezone("UTC−12"), Ok(Tz::Etc__GMTPlus12));
        assert_eq!(parse_timezone("UTC+14"), Ok(Tz::Etc__GMTMinus14));
        assert_eq!(parse_timezone("UTC+5:30"), Ok(Tz::Asia__Kolkata));
        assert_eq!(parse_timezone("UTC+05:45"), Ok(Tz::Asia__Kathmandu));
        assert_eq!(parse_timezone("UTC-9:30"), Ok(Tz::Pacific__Marquesas));
    }

    #[test]
    fn parse_timezone_rejects_unknown_input() {
        use TimezoneInputError::*;
        let cases: [(&str, TimezoneInputError); 14] = [
            ("", Empty),
            ("   ", Empty),
            ("Mars/Olympus", Unknown),
            ("Moscow", Unknown),
            ("Europe/Moscow; DROP TABLE chats", Unknown),
            ("UTC+", Unknown),
            ("UTC+3:5", Unknown),
            ("UTC+3:60", Unknown),
            ("UTC+abc", Unknown),
            ("UTC+15", UnsupportedOffset),
            ("UTC-13", UnsupportedOffset),
            ("UTC+14:30", UnsupportedOffset),
            ("UTC+3:15", UnsupportedOffset),
            ("UTC-3:30", UnsupportedOffset),
        ];
        for (input, expected) in cases {
            assert_eq!(parse_timezone(input), Err(expected), "{input:?}");
        }
        let long = "A".repeat(TIMEZONE_INPUT_MAX_BYTES + 1);
        assert_eq!(parse_timezone(&long), Err(TooLong));
    }

    #[test]
    fn half_hour_zones_have_their_fixed_offset_all_year() {
        use chrono::Offset;
        for (offset, tz) in HALF_HOUR_ZONES {
            for month in [1, 7] {
                let instant = Utc.with_ymd_and_hms(2026, month, 15, 12, 0, 0).unwrap();
                let actual = instant.with_timezone(&tz).offset().fix().local_minus_utc();
                assert_eq!(actual, offset * 60, "{} in month {month}", tz.name());
            }
        }
    }

    #[test]
    fn timezone_label_shows_utc_offsets_with_natural_sign() {
        assert_eq!(timezone_label(Tz::Etc__GMTMinus3), "UTC+3");
        assert_eq!(timezone_label(Tz::Etc__GMTPlus5), "UTC-5");
        assert_eq!(timezone_label(Tz::UTC), "UTC");
        assert_eq!(timezone_label(Tz::Etc__UTC), "UTC");
        assert_eq!(timezone_label(Tz::Europe__Moscow), "Europe/Moscow");
    }

    #[test]
    fn parse_notify_time_with_five_minute_step() {
        assert_eq!(parse_notify_time("09:30"), Ok(570));
        assert_eq!(parse_notify_time("9:30"), Ok(570));
        assert_eq!(parse_notify_time(" 23.55 "), Ok(23 * 60 + 55));
        assert_eq!(parse_notify_time("00:00"), Ok(0));
        assert_eq!(parse_notify_time("10:03"), Err(TimeInputError::Step));
        assert_eq!(parse_notify_time("24:00"), Err(TimeInputError::Range));
        assert_eq!(parse_notify_time("12:60"), Err(TimeInputError::Range));
        for bad in [
            "", "10", "10:5", "10:005", "123:00", "aa:bb", "-1:00", "10:3o",
        ] {
            assert_eq!(
                parse_notify_time(bad),
                Err(TimeInputError::Format),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn validate_and_format_minute() {
        assert_eq!(validate_notify_minute(0), Ok(0));
        assert_eq!(validate_notify_minute(1_435), Ok(1_435));
        assert_eq!(validate_notify_minute(1_440), Err(TimeInputError::Range));
        assert_eq!(validate_notify_minute(601), Err(TimeInputError::Step));
        assert_eq!(format_minute(0), "00:00");
        assert_eq!(format_minute(9 * 60 + 5), "09:05");
        assert_eq!(format_minute(23 * 60 + 55), "23:55");
    }

    #[test]
    fn errors_do_not_echo_input() {
        let secret = "Qwzxv/Zyxwvut";
        let error = parse_timezone(secret).unwrap_err();
        assert!(!format!("{error} {error:?}").contains("Qwzxv"));
        let error = parse_notify_time("Qwzxv").unwrap_err();
        assert!(!format!("{error} {error:?}").contains("Qwzxv"));
    }

    #[test]
    fn operation_actions_and_codes() {
        assert_eq!(
            Operation::Notifications(true).action(),
            ChangeAction::Notifications
        );
        assert_eq!(
            Operation::Notifications(false).action(),
            ChangeAction::Notifications
        );
        for change in [
            SettingChange::Timezone(Tz::UTC),
            SettingChange::NotifyMinute(0),
            SettingChange::Feb29(Feb29Policy::Mar1),
            SettingChange::Language(Lang::En),
        ] {
            assert_eq!(Operation::Change(change).action(), ChangeAction::Settings);
        }
        assert_eq!(Operation::Notifications(true).code(), "notifications_on");
        let offset = Operation::Change(SettingChange::Offset {
            days: 3,
            enabled: true,
        });
        assert_eq!(offset.action(), ChangeAction::Settings);
        assert_eq!(offset.code(), "notify_offset");
    }

    async fn offsets(db: &SqliteStorage) -> Vec<u8> {
        let mut conn = db.session().await.unwrap();
        conn.get_chat_notify_offsets(CHAT).await.unwrap()
    }

    fn offset(days: u8, enabled: bool) -> Operation {
        change(SettingChange::Offset { days, enabled })
    }

    #[test]
    fn offset_set_operations() {
        let set = OffsetSet::from_days(&[0, 3, 5]);
        assert!(set.contains(0) && set.contains(3));
        assert!(!set.contains(1) && !set.contains(5));
        assert_eq!(set.days().collect::<Vec<_>>(), vec![0, 3]);
        assert_eq!(set.with(7, true).days().collect::<Vec<_>>(), vec![0, 3, 7]);
        assert!(set.with(0, false).with(3, false).is_empty());
        assert_eq!(set.with(5, true), set);
        assert_eq!(OffsetSet::default().days().collect::<Vec<_>>(), vec![0]);
        assert_eq!(format!("{set:?}"), "[0, 3]");
    }

    #[tokio::test]
    async fn offset_toggle_writes_one_settings_row() {
        let db = db().await;
        let service = service(&db);
        let applied = service
            .apply(&TARGET, ACTOR, offset(3, true), now())
            .await
            .unwrap();
        assert!(applied.changed);
        assert_eq!(applied.settings.offsets, OffsetSet::from_days(&[0, 3]));
        assert_eq!(offsets(&db).await, vec![0, 3]);
        assert_eq!(
            journal(&db).await,
            vec![("settings".to_owned(), ACTOR, None)]
        );
        let applied = service
            .apply(&TARGET, ACTOR, offset(0, false), now())
            .await
            .unwrap();
        assert_eq!(applied.settings.offsets, OffsetSet::from_days(&[3]));
        assert_eq!(offsets(&db).await, vec![3]);
        assert_eq!(journal(&db).await.len(), 2);
        // An offset change bumps `updated_at` like any other setting.
        let row = chat(&db).await;
        assert!(row.updated_at > row.created_at);
    }

    #[tokio::test]
    async fn noop_offset_change_writes_nothing() {
        let db = db().await;
        let service = service(&db);
        // Offset 0 is on by default, even without a row.
        let applied = service
            .apply(&TARGET, ACTOR, offset(0, true), now())
            .await
            .unwrap();
        assert!(!applied.changed);
        assert_eq!(applied.settings.offsets, OffsetSet::DEFAULT);
        let mut conn = db.session().await.unwrap();
        assert!(conn.get_chat(CHAT).await.unwrap().is_none());
        drop(conn);
        assert!(journal(&db).await.is_empty());
    }

    #[tokio::test]
    async fn last_offset_cannot_be_switched_off() {
        let db = db().await;
        ensure(&db).await;
        let before = chat(&db).await;
        let mut tx = db.begin().await.unwrap();
        let result = apply_in(
            &mut tx,
            &TARGET,
            ACTOR,
            offset(0, false),
            &ChatDefaults::default(),
            now(),
        )
        .await;
        assert!(matches!(
            result,
            Err(SettingsError::Offset(OffsetError::LastOffset))
        ));
        let result = apply_in(
            &mut tx,
            &TARGET,
            ACTOR,
            offset(2, true),
            &ChatDefaults::default(),
            now(),
        )
        .await;
        assert!(matches!(
            result,
            Err(SettingsError::Offset(OffsetError::Unknown))
        ));
        Transaction::commit(tx).await.unwrap();
        assert_eq!(chat(&db).await, before);
        assert_eq!(offsets(&db).await, vec![0]);
        assert!(journal(&db).await.is_empty());
    }

    #[tokio::test]
    async fn template_set_and_reset_write_one_row_each() {
        let db = db().await;
        let service = service(&db);
        let template = Template::parse("Поздравьте {names}!").unwrap();
        let applied = service
            .set_template(&TARGET, ACTOR, Some(&template), now())
            .await
            .unwrap();
        assert!(applied.changed);
        assert!(applied.settings.custom_template);
        assert_eq!(
            chat(&db).await.template.as_deref(),
            Some("Поздравьте {names}!")
        );
        assert_eq!(
            service.template(CHAT).await.unwrap(),
            Some(template.clone())
        );
        assert_eq!(
            journal(&db).await,
            vec![("settings".to_owned(), ACTOR, None)]
        );
        // The same text again changes nothing.
        let applied = service
            .set_template(&TARGET, ACTOR, Some(&template), now())
            .await
            .unwrap();
        assert!(!applied.changed);
        assert_eq!(journal(&db).await.len(), 1);
        // Reset.
        let applied = service
            .set_template(&TARGET, None, None, now())
            .await
            .unwrap();
        assert!(applied.changed);
        assert!(!applied.settings.custom_template);
        assert_eq!(chat(&db).await.template, None);
        assert_eq!(service.template(CHAT).await.unwrap(), None);
        assert_eq!(journal(&db).await.len(), 2);
    }

    #[tokio::test]
    async fn template_reset_without_row_creates_nothing() {
        let db = db().await;
        let applied = service(&db)
            .set_template(&TARGET, ACTOR, None, now())
            .await
            .unwrap();
        assert!(!applied.changed);
        let mut conn = db.session().await.unwrap();
        assert!(conn.get_chat(CHAT).await.unwrap().is_none());
        drop(conn);
        assert!(journal(&db).await.is_empty());
    }

    #[tokio::test]
    async fn invalid_stored_template_counts_as_standard() {
        let db = db().await;
        ensure(&db).await;
        let mut tx = db.begin().await.unwrap();
        tx.set_chat_template(CHAT, Some("{bogus}"), now())
            .await
            .unwrap();
        Transaction::commit(tx).await.unwrap();
        assert_eq!(service(&db).template(CHAT).await.unwrap(), None);
        // The settings screen agrees with the template screen.
        let settings = service(&db).get_settings(CHAT, Lang::Ru).await.unwrap();
        assert!(!settings.custom_template);
    }

    #[tokio::test]
    async fn rolled_back_template_leaves_no_row() {
        let db = db().await;
        let template = Template::parse("x").unwrap();
        {
            let mut tx = db.begin().await.unwrap();
            let applied = apply_template_in(
                &mut tx,
                &TARGET,
                ACTOR,
                Some(&template),
                &ChatDefaults::default(),
                now(),
            )
            .await
            .unwrap();
            assert!(applied.changed);
        }
        let mut conn = db.session().await.unwrap();
        assert!(conn.get_chat(CHAT).await.unwrap().is_none());
        drop(conn);
        assert!(journal(&db).await.is_empty());
    }
}
