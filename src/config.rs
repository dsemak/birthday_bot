//! Typed configuration: a TOML file plus `BB__SECTION__KEY` environment
//! overrides.
//!
//! Unknown keys fail the start, so typos are not silently ignored. The bot
//! token never lives in TOML: it comes from `BOT_TOKEN` or a `0600` token
//! file and is kept in a [`SecretString`]. `maintainers` has no default.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::File;
use std::io::Read;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use secrecy::zeroize::Zeroizing;
use secrecy::SecretString;
use serde::{Deserialize, Deserializer};

use crate::domain::limits;

/// Default config locations, tried in order when `--config` is not given.
const DEFAULT_CONFIG_PATHS: [&str; 2] = ["/etc/birthday_bot/config.toml", "./config.toml"];

/// Prefix of environment variables that override config keys.
const ENV_OVERRIDE_PREFIX: &str = "BB__";

/// Separator between path segments of an override variable name.
const ENV_OVERRIDE_SEPARATOR: &str = "__";

/// Bot token variable; takes priority over `telegram.token_file`.
const BOT_TOKEN_ENV: &str = "BOT_TOKEN";

/// Maximum config file size; guards against `--config` on a huge file.
const MAX_CONFIG_FILE_BYTES: u64 = 1024 * 1024;

/// Maximum token file size.
const MAX_TOKEN_FILE_BYTES: u64 = 4096;

/// Upper bound of `scheduler.catch_up_days`.
const MAX_CATCH_UP_DAYS: u8 = 3;

/// Upper bound of `scheduler.tick_seconds`; larger ticks break the
/// delivery latency target.
const MAX_TICK_SECONDS: u32 = 300;

/// Permission bits a token file may have: owner read and write.
#[cfg(unix)]
const TOKEN_FILE_ALLOWED_MODE: u32 = 0o600;

/// Error of loading or validating the configuration.
///
/// Printed to stderr as is, so operator-provided text goes through
/// [`redact_tokens`] in case the token was put into the wrong key; `Debug`
/// is redacted too.
#[derive(thiserror::Error)]
#[non_exhaustive]
pub enum ConfigError {
    /// No `--config` given and no default file exists.
    #[error("конфиг не найден: укажите --config (проверены пути: {})", display_paths(.searched))]
    NotFound {
        /// Paths that were checked.
        searched: Vec<PathBuf>,
    },
    /// Config file cannot be read.
    #[error("не удалось прочитать конфиг {}: {source}", redacted_path(.path))]
    Read {
        /// Config file path.
        path: PathBuf,
        /// I/O error.
        #[source]
        source: std::io::Error,
    },
    /// Config file exceeds [`MAX_CONFIG_FILE_BYTES`].
    #[error("конфиг {} больше {limit} байт", redacted_path(.path))]
    TooLarge {
        /// Config file path.
        path: PathBuf,
        /// Size limit in bytes.
        limit: u64,
    },
    /// Invalid TOML.
    #[error("синтаксическая ошибка TOML{}: {}", display_line(*.line), redact_tokens(.message))]
    Syntax {
        /// 1-based line, when known.
        line: Option<usize>,
        /// Parser message without the source snippet.
        message: String,
    },
    /// Malformed `BB__…` variable.
    #[error("переменная окружения {}: {}", redact_tokens(.key), redact_tokens(.reason))]
    Env {
        /// Variable name (lossy UTF-8).
        key: String,
        /// What is wrong.
        reason: String,
    },
    /// Unknown or missing key, or a value of the wrong type or format.
    #[error("ошибка в конфиге: {}", redact_tokens(.0))]
    Schema(String),
    /// Value violates a semantic constraint.
    #[error("недопустимое значение {field}: {}", redact_tokens(.reason))]
    Invalid {
        /// Dotted key path, e.g. `scheduler.catch_up_days`.
        field: &'static str,
        /// Why the value is rejected.
        reason: String,
    },
    /// Neither `BOT_TOKEN` nor `telegram.token_file` is set.
    #[error("токен бота не задан: установите BOT_TOKEN или telegram.token_file")]
    TokenMissing,
    /// Token is empty or not shaped like `<digits>:<[A-Za-z0-9_-]+>`.
    #[error("токен бота из {source_kind} пуст или имеет неверный формат")]
    TokenMalformed {
        /// Token origin.
        source_kind: TokenSource,
    },
    /// Token file cannot be opened or read.
    #[error("не удалось прочитать файл токена {}: {source}", redacted_path(.path))]
    TokenFileRead {
        /// Token file path.
        path: PathBuf,
        /// I/O error.
        #[source]
        source: std::io::Error,
    },
    /// Token file is not a regular file.
    #[error("файл токена {} не является обычным файлом", redacted_path(.path))]
    TokenFileNotRegular {
        /// Token file path.
        path: PathBuf,
    },
    /// Token file permissions are wider than `0600`.
    #[error(
        "права файла токена {} — {mode:04o}, допустимо не шире 0600 (chmod 600)",
        redacted_path(.path)
    )]
    TokenFilePermissions {
        /// Token file path.
        path: PathBuf,
        /// Permission bits (`mode & 0o7777`).
        mode: u32,
    },
    /// Token file exceeds [`MAX_TOKEN_FILE_BYTES`].
    #[error("файл токена {} больше {limit} байт", redacted_path(.path))]
    TokenFileTooLarge {
        /// Token file path.
        path: PathBuf,
        /// Size limit in bytes.
        limit: u64,
    },
    /// Permissions cannot be checked on this platform, so token files are
    /// refused; use `BOT_TOKEN`.
    #[cfg(not(unix))]
    #[error(
        "проверка прав файла токена не поддерживается на этой платформе: используйте BOT_TOKEN"
    )]
    TokenFileUnsupported,
}

impl fmt::Debug for ConfigError {
    // The derived `Debug` would print paths and values unredacted.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ConfigError({self})")
    }
}

fn display_paths(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|p| redacted_path(p))
        .collect::<Vec<_>>()
        .join(", ")
}

fn redacted_path(path: &Path) -> String {
    redact_tokens(&path.display().to_string())
}

/// Minimum secret part length for [`redact_tokens`]; real tokens have 35.
const REDACT_MIN_SECRET_LEN: usize = 20;

/// Replaces substrings shaped like a bot token (`\d+:[A-Za-z0-9_-]{20,}`)
/// with [`crate::logging::REDACTED`].
fn redact_tokens(text: &str) -> String {
    let bytes = text.as_bytes();
    let is_secret = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-';
    let mut out = String::with_capacity(text.len());
    let mut copied = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes.get(i) != Some(&b':') {
            i += 1;
            continue;
        }
        let digits = bytes.get(copied..i).map_or(0, |head| {
            head.iter().rev().take_while(|b| b.is_ascii_digit()).count()
        });
        let secret = bytes
            .get(i + 1..)
            .map_or(0, |tail| tail.iter().take_while(|b| is_secret(b)).count());
        if digits > 0 && secret >= REDACT_MIN_SECRET_LEN {
            // ASCII boundaries are always char boundaries.
            out.push_str(text.get(copied..i - digits).unwrap_or_default());
            out.push_str(crate::logging::REDACTED);
            i += 1 + secret;
            copied = i;
        } else {
            i += 1;
        }
    }
    out.push_str(text.get(copied..).unwrap_or_default());
    out
}

fn display_line(line: Option<usize>) -> String {
    line.map(|l| format!(" в строке {l}")).unwrap_or_default()
}

/// Origin of the bot token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum TokenSource {
    /// `BOT_TOKEN` variable.
    Env,
    /// `telegram.token_file`.
    File,
}

impl fmt::Display for TokenSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Env => f.write_str(BOT_TOKEN_ENV),
            Self::File => f.write_str("telegram.token_file"),
        }
    }
}

/// Immutable copy of the environment, so tests need not touch the real one.
#[derive(Clone)]
pub struct EnvSnapshot {
    vars: Vec<(OsString, OsString)>,
}

impl fmt::Debug for EnvSnapshot {
    // Values may hold secrets (`BOT_TOKEN`): only names are printed.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list()
            .entries(self.vars.iter().map(|(k, _)| k))
            .finish()
    }
}

impl EnvSnapshot {
    /// Captures the process environment.
    pub fn from_process() -> Self {
        Self {
            vars: std::env::vars_os().collect(),
        }
    }

    /// Builds a snapshot from explicit pairs.
    #[cfg(test)]
    pub fn from_pairs<I, K, V>(pairs: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<OsString>,
        V: Into<OsString>,
    {
        Self {
            vars: pairs
                .into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect(),
        }
    }

    /// Value of `key`; the last occurrence wins.
    pub fn get(&self, key: &str) -> Option<&OsStr> {
        self.vars
            .iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_os_str())
    }

    fn iter(&self) -> impl Iterator<Item = (&OsStr, &OsStr)> {
        self.vars
            .iter()
            .map(|(k, v)| (k.as_os_str(), v.as_os_str()))
    }
}

/// Telegram user ids allowed to use maintainer functions; an empty list
/// disables them explicitly.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct Maintainers(Vec<u64>);

impl fmt::Debug for Maintainers {
    // Prints only the number of ids, not the list itself.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Maintainers")
            .field("count", &self.0.len())
            .finish()
    }
}

impl Maintainers {
    /// The single source of truth for `is_maintainer`.
    pub fn contains(&self, user_id: u64) -> bool {
        self.0.contains(&user_id)
    }

    /// Ids in config order.
    pub fn ids(&self) -> &[u64] {
        &self.0
    }
}

/// Time of day `HH:MM`, minute precision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TimeOfDay {
    minutes: u16,
}

impl TimeOfDay {
    /// Returns `None` for an out-of-range hour or minute.
    pub const fn new(hour: u8, minute: u8) -> Option<Self> {
        if hour < 24 && minute < 60 {
            Some(Self {
                minutes: hour as u16 * 60 + minute as u16,
            })
        } else {
            None
        }
    }

    /// Hour, 0–23.
    pub const fn hour(self) -> u8 {
        (self.minutes / 60) as u8
    }

    /// Minute, 0–59.
    pub const fn minute(self) -> u8 {
        (self.minutes % 60) as u8
    }

    /// Minutes since midnight, 0–1439.
    pub const fn minutes_since_midnight(self) -> u16 {
        self.minutes
    }
}

impl fmt::Display for TimeOfDay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:02}:{:02}", self.hour(), self.minute())
    }
}

/// [`TimeOfDay`] parse error.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("время должно иметь вид ЧЧ:ММ (00:00–23:59)")]
pub struct TimeOfDayParseError;

impl FromStr for TimeOfDay {
    type Err = TimeOfDayParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (h, m) = s.split_once(':').ok_or(TimeOfDayParseError)?;
        let two_digits = |part: &str| -> Result<u8, TimeOfDayParseError> {
            if part.len() == 2 && part.bytes().all(|b| b.is_ascii_digit()) {
                part.parse().map_err(|_| TimeOfDayParseError)
            } else {
                Err(TimeOfDayParseError)
            }
        };
        Self::new(two_digits(h)?, two_digits(m)?).ok_or(TimeOfDayParseError)
    }
}

impl<'de> Deserialize<'de> for TimeOfDay {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        raw.parse()
            .map_err(|e| serde::de::Error::custom(format!("{e}, получено {raw:?}")))
    }
}

/// IANA time zone known to `chrono-tz`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Timezone(chrono_tz::Tz);

impl Timezone {
    /// The `chrono-tz` zone.
    pub const fn tz(self) -> chrono_tz::Tz {
        self.0
    }
}

impl<'de> Deserialize<'de> for Timezone {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        raw.parse::<chrono_tz::Tz>().map(Self).map_err(|_| {
            serde::de::Error::custom(format!("неизвестная таймзона {raw:?} (нужно имя IANA)"))
        })
    }
}

/// Default language of new chats; the i18n type, so config and catalog
/// cannot diverge.
pub use crate::i18n::Lang as Language;

/// Operating mode of the reminder scheduler.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SchedulerMode {
    /// Reminders are sent.
    #[default]
    Live,
    /// Everything except sending, for a rehearsal.
    DryRun,
    /// Scheduler does not run.
    Off,
}

/// Log format, shared with [`crate::logging`].
pub use crate::logging::LogFormat;

/// Maximum log level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum LogLevel {
    /// Everything.
    Trace,
    /// Debug and above.
    Debug,
    /// Info and above.
    #[default]
    Info,
    /// Warnings and errors.
    Warn,
    /// Errors only.
    Error,
}

impl LogLevel {
    /// Level name for `tracing` filters.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Trace => "trace",
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }
}

/// `[telegram]` section.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct TelegramConfig {
    /// Token file (first line is read); `BOT_TOKEN` takes priority.
    pub token_file: Option<PathBuf>,
}

/// `[database]` section.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct DatabaseConfig {
    /// SQLite database file.
    pub path: PathBuf,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            path: PathBuf::from("/var/lib/birthday_bot/bot.sqlite"),
        }
    }
}

/// `[backup]` section.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct BackupConfig {
    /// Snapshot directory.
    pub dir: PathBuf,
    /// Snapshots kept by rotation.
    pub keep: NonZeroU32,
    /// Maximum snapshot age; bounds how long deleted data survives.
    pub max_age_days: NonZeroU32,
    /// Preferred UTC time of the daily snapshot.
    pub daily_at_utc: TimeOfDay,
}

impl Default for BackupConfig {
    fn default() -> Self {
        Self {
            dir: PathBuf::from("/var/lib/birthday_bot/backups"),
            keep: NonZeroU32::MIN.saturating_add(13),
            max_age_days: NonZeroU32::MIN.saturating_add(13),
            daily_at_utc: TimeOfDay {
                minutes: 3 * 60 + 30,
            },
        }
    }
}

/// `[scheduler]` section.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct SchedulerConfig {
    /// Operating mode.
    pub mode: SchedulerMode,
    /// Tick period in seconds, 1..=[`MAX_TICK_SECONDS`].
    pub tick_seconds: u32,
    /// Depth of catch-up after downtime, 0..=[`MAX_CATCH_UP_DAYS`].
    pub catch_up_days: u8,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            mode: SchedulerMode::Live,
            tick_seconds: 60,
            catch_up_days: 1,
        }
    }
}

/// `[defaults]` section: settings of a newly created chat.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct DefaultsConfig {
    /// Time zone.
    pub timezone: Timezone,
    /// Local time of reminders.
    pub notify_time: TimeOfDay,
    /// Interface language.
    pub language: Language,
}

impl Default for DefaultsConfig {
    fn default() -> Self {
        Self {
            timezone: Timezone(chrono_tz::Europe::Moscow),
            notify_time: TimeOfDay { minutes: 10 * 60 },
            language: Language::Ru,
        }
    }
}

/// `[limits]` section.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct LimitsConfig {
    /// Maximum records per chat.
    pub max_birthdays_per_chat: NonZeroU32,
    /// Maximum records added by manual input per chat per hour.
    pub max_new_per_hour: NonZeroU32,
    /// Maximum size of an imported file in bytes.
    pub max_import_file_bytes: NonZeroU32,
    /// Maximum rows in an imported file.
    pub max_import_rows: NonZeroU32,
    /// Lifetime of a dialog in seconds.
    pub dialog_ttl_seconds: NonZeroU32,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        // Quota defaults live only in `domain::limits`, so config and domain
        // cannot disagree.
        Self {
            max_birthdays_per_chat: nz(limits::DEFAULT_MAX_BIRTHDAYS_PER_CHAT),
            max_new_per_hour: nz(limits::DEFAULT_MAX_NEW_PER_HOUR),
            max_import_file_bytes: nz(DEFAULT_MAX_IMPORT_FILE_BYTES_U32),
            max_import_rows: nz(limits::DEFAULT_MAX_IMPORT_ROWS),
            dialog_ttl_seconds: nz(600),
        }
    }
}

/// [`limits::DEFAULT_MAX_IMPORT_FILE_BYTES`] as `u32`, checked at compile
/// time.
const DEFAULT_MAX_IMPORT_FILE_BYTES_U32: u32 = {
    let value = limits::DEFAULT_MAX_IMPORT_FILE_BYTES;
    assert!(value > 0 && value <= u32::MAX as u64);
    value as u32
};

impl LimitsConfig {
    /// Domain quotas from `[limits]`.
    pub fn to_limits(&self) -> limits::Limits {
        limits::Limits {
            max_birthdays_per_chat: self.max_birthdays_per_chat.get(),
            max_new_per_hour: self.max_new_per_hour.get(),
            max_import_file_bytes: u64::from(self.max_import_file_bytes.get()),
            max_import_rows: self.max_import_rows.get(),
        }
    }
}

/// `[rate_limit]` section.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct RateLimitConfig {
    /// Events per user per minute.
    pub per_user_per_minute: NonZeroU32,
    /// Burst size per user.
    pub per_user_burst: NonZeroU32,
    /// Events per chat per minute.
    pub per_chat_per_minute: NonZeroU32,
    /// Burst size per chat.
    pub per_chat_burst: NonZeroU32,
    /// Minimum interval between file imports in one chat, seconds.
    pub import_interval_seconds: NonZeroU32,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            per_user_per_minute: nz(20),
            per_user_burst: nz(10),
            per_chat_per_minute: nz(60),
            per_chat_burst: nz(20),
            import_interval_seconds: nz(300),
        }
    }
}

/// `[retention]` section.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct RetentionConfig {
    /// Days after which data of a chat that removed the bot is deleted.
    pub removed_chat_days: NonZeroU32,
}

impl Default for RetentionConfig {
    fn default() -> Self {
        Self {
            removed_chat_days: nz(30),
        }
    }
}

/// `[logging]` section.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct LoggingConfig {
    /// Output format.
    pub format: LogFormat,
    /// Maximum level.
    pub level: LogLevel,
}

impl LoggingConfig {
    /// Settings for [`crate::logging::init`].
    pub fn settings(&self) -> crate::logging::LogSettings {
        crate::logging::LogSettings {
            format: self.format,
            level: self.level.as_str().to_owned(),
        }
    }
}

/// Complete configuration; holds no secrets. Every section except
/// `maintainers` falls back to defaults.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Maintainer user ids; mandatory, no default.
    pub maintainers: Maintainers,
    /// `[telegram]`.
    #[serde(default)]
    pub telegram: TelegramConfig,
    /// `[database]`.
    #[serde(default)]
    pub database: DatabaseConfig,
    /// `[backup]`.
    #[serde(default)]
    pub backup: BackupConfig,
    /// `[scheduler]`.
    #[serde(default)]
    pub scheduler: SchedulerConfig,
    /// `[defaults]`.
    #[serde(default)]
    pub defaults: DefaultsConfig,
    /// `[limits]`.
    #[serde(default)]
    pub limits: LimitsConfig,
    /// `[rate_limit]`.
    #[serde(default)]
    pub rate_limit: RateLimitConfig,
    /// `[retention]`.
    #[serde(default)]
    pub retention: RetentionConfig,
    /// `[logging]`.
    #[serde(default)]
    pub logging: LoggingConfig,
}

/// [`NonZeroU32`] for defaults; `0` maps to `1`.
const fn nz(value: u32) -> NonZeroU32 {
    match NonZeroU32::new(value) {
        Some(v) => v,
        None => NonZeroU32::MIN,
    }
}

/// Config path: `explicit`, or the first existing default location.
///
/// # Errors
///
/// [`ConfigError::NotFound`] when nothing is given and no default exists.
pub fn resolve_path(explicit: Option<&Path>) -> Result<PathBuf, ConfigError> {
    resolve_path_in(explicit, &DEFAULT_CONFIG_PATHS.map(PathBuf::from))
}

fn resolve_path_in(explicit: Option<&Path>, defaults: &[PathBuf]) -> Result<PathBuf, ConfigError> {
    if let Some(path) = explicit {
        return Ok(path.to_path_buf());
    }
    defaults
        .iter()
        .find(|p| p.is_file())
        .cloned()
        .ok_or_else(|| ConfigError::NotFound {
            searched: defaults.to_vec(),
        })
}

impl Config {
    /// Loads, overrides and validates the config from the process
    /// environment.
    ///
    /// # Errors
    ///
    /// Any [`ConfigError`].
    pub fn load(explicit: Option<&Path>, env: &EnvSnapshot) -> Result<Self, ConfigError> {
        let path = resolve_path(explicit)?;
        let config = Self::load_file(&path, env)?;
        config.validate()?;
        Ok(config)
    }

    /// Reads the file and applies overrides; does not validate.
    ///
    /// # Errors
    ///
    /// [`ConfigError::Read`], [`ConfigError::TooLarge`] or any error of
    /// [`Config::parse`].
    fn load_file(path: &Path, env: &EnvSnapshot) -> Result<Self, ConfigError> {
        let read_err = |source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        };
        let file = File::open(path).map_err(read_err)?;
        let mut text = String::new();
        file.take(MAX_CONFIG_FILE_BYTES + 1)
            .read_to_string(&mut text)
            .map_err(read_err)?;
        if u64::try_from(text.len()).unwrap_or(u64::MAX) > MAX_CONFIG_FILE_BYTES {
            return Err(ConfigError::TooLarge {
                path: path.to_path_buf(),
                limit: MAX_CONFIG_FILE_BYTES,
            });
        }
        Self::parse(&text, env)
    }

    /// Parses TOML and applies `BB__SECTION__KEY` overrides; does not
    /// validate.
    ///
    /// An override value is parsed as TOML and falls back to a plain string
    /// when that fails, when the file holds a string there, or for date/time
    /// values. Overrides apply in name order, independent of the environment.
    ///
    /// # Errors
    ///
    /// [`ConfigError::Syntax`], [`ConfigError::Env`] or
    /// [`ConfigError::Schema`].
    pub fn parse(text: &str, env: &EnvSnapshot) -> Result<Self, ConfigError> {
        let mut table: toml::Table = toml::from_str(text).map_err(|e| syntax_error(&e, text))?;
        apply_env_overrides(&mut table, env)?;
        toml::Value::Table(table)
            .try_into::<Self>()
            .map_err(|e| ConfigError::Schema(one_line(&e.to_string())))
    }

    /// Checks constraints the types cannot express: maintainer ids,
    /// scheduler ranges and creatable directories.
    ///
    /// # Errors
    ///
    /// [`ConfigError::Invalid`] naming the first offending key.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let ids = self.maintainers.ids();
        if ids.contains(&0) {
            return Err(invalid("maintainers", "id пользователя должен быть > 0"));
        }
        if ids
            .iter()
            .enumerate()
            .any(|(i, id)| ids.iter().skip(i + 1).any(|other| other == id))
        {
            return Err(invalid("maintainers", "id повторяется"));
        }
        if self.scheduler.tick_seconds == 0 || self.scheduler.tick_seconds > MAX_TICK_SECONDS {
            return Err(invalid(
                "scheduler.tick_seconds",
                format!("допустимо 1..={MAX_TICK_SECONDS}"),
            ));
        }
        if self.scheduler.catch_up_days > MAX_CATCH_UP_DAYS {
            return Err(invalid(
                "scheduler.catch_up_days",
                format!("допустимо 0..={MAX_CATCH_UP_DAYS}"),
            ));
        }
        if let Some(path) = &self.telegram.token_file {
            if path.as_os_str().is_empty() {
                return Err(invalid("telegram.token_file", "пустой путь"));
            }
        }
        if self.database.path.file_name().is_none() {
            return Err(invalid("database.path", "путь должен указывать на файл"));
        }
        let db_dir = self
            .database
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        check_dir_creatable("database.path", db_dir)?;
        if self.backup.dir.as_os_str().is_empty() {
            return Err(invalid("backup.dir", "пустой путь"));
        }
        check_dir_creatable("backup.dir", &self.backup.dir)?;
        Ok(())
    }

    /// Reads the bot token: `BOT_TOKEN`, otherwise the first line of
    /// `telegram.token_file`, which must be a regular file of at most `0600`.
    ///
    /// # Errors
    ///
    /// [`ConfigError::TokenMissing`], [`ConfigError::TokenMalformed`] or a
    /// `TokenFile*` variant; none contains the token.
    pub fn bot_token(&self, env: &EnvSnapshot) -> Result<SecretString, ConfigError> {
        if let Some(raw) = env.get(BOT_TOKEN_ENV) {
            let value = Zeroizing::new(raw.to_str().map(str::to_owned).ok_or(
                ConfigError::TokenMalformed {
                    source_kind: TokenSource::Env,
                },
            )?);
            return checked_token(value.trim(), TokenSource::Env);
        }
        match &self.telegram.token_file {
            Some(path) => read_token_file(path),
            None => Err(ConfigError::TokenMissing),
        }
    }
}

fn invalid(field: &'static str, reason: impl Into<String>) -> ConfigError {
    ConfigError::Invalid {
        field,
        reason: reason.into(),
    }
}

fn one_line(message: &str) -> String {
    message
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("; ")
}

/// [`ConfigError::Syntax`] with a line number but without the source
/// snippet.
fn syntax_error(err: &toml::de::Error, text: &str) -> ConfigError {
    let line = err.span().map(|span| {
        let end = span.start.min(text.len());
        text.as_bytes()
            .get(..end)
            .map_or(0, |prefix| prefix.iter().filter(|&&b| b == b'\n').count())
            + 1
    });
    ConfigError::Syntax {
        line,
        message: one_line(err.message()),
    }
}

/// Applies `BB__…` variables to `table`.
fn apply_env_overrides(table: &mut toml::Table, env: &EnvSnapshot) -> Result<(), ConfigError> {
    let mut overrides: Vec<(String, Vec<String>, String)> = Vec::new();
    for (key, value) in env.iter() {
        let key_lossy = key.to_string_lossy();
        let Some(rest) = key_lossy.strip_prefix(ENV_OVERRIDE_PREFIX) else {
            continue;
        };
        let env_err = |reason: &str| ConfigError::Env {
            key: key_lossy.to_string(),
            reason: reason.to_owned(),
        };
        if key.to_str().is_none() {
            return Err(env_err("имя не в UTF-8"));
        }
        let segments: Vec<String> = rest
            .split(ENV_OVERRIDE_SEPARATOR)
            .map(str::to_ascii_lowercase)
            .collect();
        if segments.iter().any(|s| s.is_empty()) {
            return Err(env_err("пустой сегмент имени (ожидается BB__SECTION__KEY)"));
        }
        let value = value
            .to_str()
            .ok_or_else(|| env_err("значение не в UTF-8"))?
            .to_owned();
        overrides.push((key_lossy.into_owned(), segments, value));
    }
    overrides.sort_by(|a, b| a.0.cmp(&b.0));
    for (key, segments, raw) in overrides {
        set_override(table, &key, &segments, &raw)?;
    }
    Ok(())
}

fn set_override(
    table: &mut toml::Table,
    key: &str,
    segments: &[String],
    raw: &str,
) -> Result<(), ConfigError> {
    let env_err = |reason: String| ConfigError::Env {
        key: key.to_owned(),
        reason,
    };
    let Some((leaf, sections)) = segments.split_last() else {
        return Err(env_err("пустое имя ключа".to_owned()));
    };
    let mut current = table;
    for section in sections {
        let entry = current
            .entry(section.clone())
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        current = match entry {
            toml::Value::Table(t) => t,
            _ => return Err(env_err(format!("`{section}` не является секцией"))),
        };
    }
    let existing_is_string = matches!(current.get(leaf), Some(toml::Value::String(_)));
    let value = if existing_is_string {
        toml::Value::String(raw.to_owned())
    } else {
        parse_env_value(raw)
    };
    current.insert(leaf.clone(), value);
    Ok(())
}

/// Interprets an override value as a TOML value, falling back to a string.
fn parse_env_value(raw: &str) -> toml::Value {
    if raw.contains(['\n', '\r']) {
        return toml::Value::String(raw.to_owned());
    }
    match toml::Value::deserialize(toml::de::ValueDeserializer::new(raw)) {
        Ok(toml::Value::Datetime(_)) | Err(_) => toml::Value::String(raw.to_owned()),
        Ok(value) => value,
    }
}

/// Checks that `dir`, or its nearest existing ancestor, is a directory.
fn check_dir_creatable(field: &'static str, dir: &Path) -> Result<(), ConfigError> {
    let mut probe = Some(dir);
    while let Some(candidate) = probe {
        let candidate = if candidate.as_os_str().is_empty() {
            Path::new(".")
        } else {
            candidate
        };
        match std::fs::metadata(candidate) {
            Ok(meta) if meta.is_dir() => return Ok(()),
            Ok(_) => {
                return Err(invalid(
                    field,
                    format!("{} существует и не является каталогом", candidate.display()),
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                probe = candidate.parent();
            }
            Err(e) => {
                return Err(invalid(
                    field,
                    format!("не удалось проверить {}: {e}", candidate.display()),
                ));
            }
        }
    }
    Err(invalid(
        field,
        format!("каталог {} нельзя создать", dir.display()),
    ))
}

/// Validates the token shape `<digits>:<[A-Za-z0-9_-]+>` without echoing it.
fn checked_token(token: &str, source_kind: TokenSource) -> Result<SecretString, ConfigError> {
    let well_formed = token.split_once(':').is_some_and(|(id, secret)| {
        !id.is_empty()
            && id.bytes().all(|b| b.is_ascii_digit())
            && !secret.is_empty()
            && secret
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    });
    if well_formed {
        Ok(SecretString::from(token))
    } else {
        Err(ConfigError::TokenMalformed { source_kind })
    }
}

#[cfg(unix)]
fn read_token_file(path: &Path) -> Result<SecretString, ConfigError> {
    use std::os::unix::fs::PermissionsExt;

    let read_err = |source| ConfigError::TokenFileRead {
        path: path.to_path_buf(),
        source,
    };
    let not_regular = || ConfigError::TokenFileNotRegular {
        path: path.to_path_buf(),
    };
    // Checked before `open`: opening a FIFO blocks until a writer appears.
    if !std::fs::metadata(path).map_err(read_err)?.is_file() {
        return Err(not_regular());
    }
    let file = File::open(path).map_err(read_err)?;
    // Checked again on the opened handle against a swap between the checks.
    let meta = file.metadata().map_err(read_err)?;
    if !meta.is_file() {
        return Err(not_regular());
    }
    let mode = meta.permissions().mode() & 0o7777;
    if mode & !TOKEN_FILE_ALLOWED_MODE != 0 {
        return Err(ConfigError::TokenFilePermissions {
            path: path.to_path_buf(),
            mode,
        });
    }
    let mut buf = Zeroizing::new(Vec::new());
    file.take(MAX_TOKEN_FILE_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(read_err)?;
    if u64::try_from(buf.len()).unwrap_or(u64::MAX) > MAX_TOKEN_FILE_BYTES {
        return Err(ConfigError::TokenFileTooLarge {
            path: path.to_path_buf(),
            limit: MAX_TOKEN_FILE_BYTES,
        });
    }
    let malformed = ConfigError::TokenMalformed {
        source_kind: TokenSource::File,
    };
    let text = std::str::from_utf8(&buf).map_err(|_| malformed)?;
    let first_line = text.lines().next().unwrap_or_default();
    checked_token(first_line.trim(), TokenSource::File)
}

#[cfg(not(unix))]
fn read_token_file(_path: &Path) -> Result<SecretString, ConfigError> {
    Err(ConfigError::TokenFileUnsupported)
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use proptest::prelude::*;
    use secrecy::ExposeSecret;

    use super::*;

    /// Synthetic token; not a real bot.
    const TEST_TOKEN: &str = "123456789:AAtest_TOKEN-synthetic0000000000000";

    fn no_env() -> EnvSnapshot {
        EnvSnapshot::from_pairs(std::iter::empty::<(OsString, OsString)>())
    }

    fn env(pairs: &[(&str, &str)]) -> EnvSnapshot {
        EnvSnapshot::from_pairs(pairs.iter().map(|(k, v)| (*k, *v)))
    }

    fn parse(text: &str) -> Result<Config, ConfigError> {
        Config::parse(text, &no_env())
    }

    fn parse_ok(text: &str) -> Config {
        match parse(text) {
            Ok(c) => c,
            Err(e) => panic!("expected valid config, got {e}"),
        }
    }

    /// Minimal valid config with directories inside `dir`.
    fn minimal_in(dir: &Path) -> String {
        format!(
            "maintainers = [42]\n[database]\npath = {:?}\n[backup]\ndir = {:?}\n",
            dir.join("bot.sqlite"),
            dir.join("backups")
        )
    }

    fn example_text() -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("config.example.toml");
        std::fs::read_to_string(path).unwrap()
    }

    #[cfg(unix)]
    fn token_file(dir: &Path, contents: &str, mode: u32) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("bot_token");
        let mut f = File::create(&path).unwrap();
        f.write_all(contents.as_bytes()).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    fn with_token_file(path: &Path) -> Config {
        let mut config = parse_ok("maintainers = []");
        config.telegram.token_file = Some(path.to_path_buf());
        config
    }

    // --- maintainers ---

    #[test]
    fn missing_maintainers_is_rejected() {
        let err = parse("[scheduler]\nmode = \"live\"\n").unwrap_err();
        assert!(
            matches!(&err, ConfigError::Schema(m) if m.contains("maintainers")),
            "{err}"
        );
    }

    #[test]
    fn empty_config_has_no_default_maintainer() {
        assert!(matches!(parse(""), Err(ConfigError::Schema(_))));
    }

    #[test]
    fn empty_maintainers_explicitly_disables_maintainer_functions() {
        let config = parse_ok("maintainers = []");
        assert!(config.maintainers.ids().is_empty());
        assert!(!config.maintainers.contains(123_456_789));
    }

    #[test]
    fn is_maintainer_checks_only_configured_ids() {
        let config = parse_ok("maintainers = [111, 222]");
        assert!(config.maintainers.contains(111));
        assert!(config.maintainers.contains(222));
        assert!(!config.maintainers.contains(333));
        assert_eq!(config.maintainers.ids(), &[111, 222]);
    }

    #[test]
    fn maintainer_id_zero_or_duplicate_is_invalid() {
        let zero = parse_ok("maintainers = [0]").validate().unwrap_err();
        assert!(matches!(
            zero,
            ConfigError::Invalid {
                field: "maintainers",
                ..
            }
        ));
        let dup = parse_ok("maintainers = [5, 6, 5]").validate().unwrap_err();
        assert!(matches!(
            dup,
            ConfigError::Invalid {
                field: "maintainers",
                ..
            }
        ));
    }

    #[test]
    fn negative_maintainer_id_is_rejected() {
        assert!(matches!(
            parse("maintainers = [-5]"),
            Err(ConfigError::Schema(_))
        ));
    }

    // --- deny_unknown_fields ---

    #[test]
    fn unknown_top_level_key_is_rejected() {
        let err = parse("maintainers = []\nadmin_users = [1]\n").unwrap_err();
        assert!(
            matches!(&err, ConfigError::Schema(m) if m.contains("admin_users")),
            "{err}"
        );
    }

    #[test]
    fn unknown_key_in_every_section_is_rejected() {
        for section in [
            "telegram",
            "database",
            "backup",
            "scheduler",
            "defaults",
            "limits",
            "rate_limit",
            "retention",
            "logging",
        ] {
            let text = format!("maintainers = []\n[{section}]\nbogus_key = 1\n");
            let err = parse(&text).unwrap_err();
            assert!(
                matches!(&err, ConfigError::Schema(m) if m.contains("bogus_key")),
                "{section}: {err}"
            );
        }
    }

    #[test]
    fn unknown_section_is_rejected() {
        let err = parse("maintainers = []\n[redis]\nurl = \"x\"\n").unwrap_err();
        assert!(matches!(err, ConfigError::Schema(_)));
    }

    #[test]
    fn token_in_toml_is_rejected() {
        let err = parse("maintainers = []\n[telegram]\ntoken = \"1:abc\"\n").unwrap_err();
        let msg = err.to_string();
        assert!(matches!(err, ConfigError::Schema(_)));
        assert!(!msg.contains("1:abc"), "{msg}");
    }

    #[test]
    fn v1_draft_config_with_password_is_rejected() {
        let both = "maintainers = []\n[database]\nurl = \"postgresql://u:p@localhost/db\"\n\
                    max_connections = 10\n";
        let only_url = "maintainers = []\n[database]\nurl = \"postgresql://u:p@localhost/db\"\n";
        let only_pool = "maintainers = []\n[database]\nmax_connections = 10\n";
        for (text, key) in [
            (both, "max_connections"),
            (only_url, "url"),
            (only_pool, "max_connections"),
        ] {
            let err = parse(text).unwrap_err();
            let msg = err.to_string();
            assert!(matches!(err, ConfigError::Schema(_)), "{msg}");
            assert!(msg.contains("unknown field"), "{msg}");
            assert!(msg.contains(key), "{key}: {msg}");
            assert!(!msg.contains("p@localhost"), "{msg}");
            assert!(!msg.contains("u:p"), "{msg}");
        }
    }

    #[test]
    fn webhook_url_key_is_rejected() {
        let url = "\"https://bot.invalid/hook\"";
        let cases = [
            (format!("maintainers = []\nwebhook_url = {url}\n"), no_env()),
            (
                format!("maintainers = []\n[telegram]\nwebhook_url = {url}\n"),
                no_env(),
            ),
            (
                "maintainers = []\n".to_owned(),
                env(&[("BB__TELEGRAM__WEBHOOK_URL", "https://bot.invalid/hook")]),
            ),
        ];
        for (text, e) in cases {
            let err = Config::parse(&text, &e).unwrap_err();
            assert!(
                matches!(&err, ConfigError::Schema(m) if m.contains("webhook_url")),
                "{text}: {err}"
            );
        }
    }

    #[test]
    fn config_limits_map_to_domain_limits() {
        assert_eq!(
            LimitsConfig::default().to_limits(),
            limits::Limits::default()
        );
        let c = parse_ok(
            "maintainers = []\n[limits]\nmax_birthdays_per_chat = 7\nmax_new_per_hour = 3\n\
             max_import_file_bytes = 1024\nmax_import_rows = 9\n",
        );
        let l = c.limits.to_limits();
        assert_eq!(l.max_birthdays_per_chat, 7);
        assert_eq!(l.max_new_per_hour, 3);
        assert_eq!(l.max_import_file_bytes, 1024);
        assert_eq!(l.max_import_rows, 9);
    }

    #[test]
    fn redact_tokens_hides_token_shapes_only() {
        assert_eq!(redact_tokens(TEST_TOKEN), "<redacted>");
        assert_eq!(
            redact_tokens(&format!("a {TEST_TOKEN} b /x/{TEST_TOKEN}")),
            "a <redacted> b /x/<redacted>"
        );
        assert_eq!(redact_tokens("Europe/Moscow"), "Europe/Moscow");
        assert_eq!(redact_tokens("10:00"), "10:00");
        assert_eq!(redact_tokens("1:short"), "1:short");
        assert_eq!(redact_tokens("ключ: значение"), "ключ: значение");
        assert_eq!(redact_tokens(""), "");
    }

    #[test]
    fn misplaced_token_is_not_echoed() {
        let e = env(&[("BB__DEFAULTS__TIMEZONE", TEST_TOKEN)]);
        let err = Config::parse("maintainers = []\n", &e).unwrap_err();
        assert!(matches!(err, ConfigError::Schema(_)), "{err}");
        for text in [err.to_string(), format!("{err:?}")] {
            assert!(!text.contains(TEST_TOKEN), "{text}");
            assert!(!text.contains("AAtest_TOKEN"), "{text}");
            assert!(text.contains("<redacted>"), "{text}");
        }
        let e = env(&[("BB__TELEGRAM__TOKEN_FILE", TEST_TOKEN)]);
        let config = Config::parse("maintainers = []\n", &e).unwrap();
        let err = config.bot_token(&no_env()).unwrap_err();
        assert!(matches!(err, ConfigError::TokenFileRead { .. }), "{err}");
        for text in [err.to_string(), format!("{err:?}")] {
            assert!(!text.contains(TEST_TOKEN), "{text}");
            assert!(!text.contains("AAtest_TOKEN"), "{text}");
        }
    }

    #[test]
    fn syntax_error_reports_line_without_snippet() {
        let err = parse("maintainers = []\n[scheduler\nmode = 1\n").unwrap_err();
        match &err {
            ConfigError::Syntax { line, .. } => assert_eq!(*line, Some(2)),
            other => panic!("unexpected {other:?}"),
        }
        assert!(!err.to_string().contains('\n'), "{err}");
    }

    // --- defaults and example ---

    #[test]
    fn defaults_match_documented_values() {
        let c = parse_ok("maintainers = [1]");
        assert_eq!(c.telegram.token_file, None);
        assert_eq!(
            c.database.path,
            Path::new("/var/lib/birthday_bot/bot.sqlite")
        );
        assert_eq!(c.backup.dir, Path::new("/var/lib/birthday_bot/backups"));
        assert_eq!(c.backup.keep.get(), 14);
        assert_eq!(c.backup.max_age_days.get(), 14);
        assert_eq!(c.backup.daily_at_utc.to_string(), "03:30");
        assert_eq!(c.scheduler.mode, SchedulerMode::Live);
        assert_eq!(c.scheduler.tick_seconds, 60);
        assert_eq!(c.scheduler.catch_up_days, 1);
        assert_eq!(c.defaults.timezone.tz().name(), "Europe/Moscow");
        assert_eq!(c.defaults.notify_time.minutes_since_midnight(), 600);
        assert_eq!(c.defaults.language, Language::Ru);
        assert_eq!(c.limits.max_birthdays_per_chat.get(), 500);
        assert_eq!(c.limits.max_new_per_hour.get(), 100);
        assert_eq!(c.limits.max_import_file_bytes.get(), 262_144);
        assert_eq!(c.limits.max_import_rows.get(), 500);
        assert_eq!(c.limits.dialog_ttl_seconds.get(), 600);
        assert_eq!(c.rate_limit.per_user_per_minute.get(), 20);
        assert_eq!(c.rate_limit.per_user_burst.get(), 10);
        assert_eq!(c.rate_limit.per_chat_per_minute.get(), 60);
        assert_eq!(c.rate_limit.per_chat_burst.get(), 20);
        assert_eq!(c.rate_limit.import_interval_seconds.get(), 300);
        assert_eq!(c.retention.removed_chat_days.get(), 30);
        assert_eq!(c.logging.format, LogFormat::Text);
        assert_eq!(c.logging.level, LogLevel::Info);
    }

    #[test]
    fn example_config_parses_and_equals_defaults() {
        let example = Config::parse(&example_text(), &no_env()).unwrap();
        let mut expected = parse_ok("maintainers = [123456789]");
        expected.telegram.token_file = Some(PathBuf::from("/run/secrets/bot_token"));
        assert_eq!(example, expected);
    }

    #[test]
    fn example_config_contains_no_secrets() {
        let text = example_text().to_lowercase();
        for needle in ["password", "postgres", "token =", "bot_token ="] {
            assert!(!text.contains(needle), "{needle}");
        }
    }

    #[test]
    fn enums_parse_documented_values() {
        let c = parse_ok(
            "maintainers = []\n[scheduler]\nmode = \"dry_run\"\n[defaults]\nlanguage = \"en\"\n\
             [logging]\nformat = \"json\"\nlevel = \"warn\"\n",
        );
        assert_eq!(c.scheduler.mode, SchedulerMode::DryRun);
        assert_eq!(c.defaults.language.code(), "en");
        assert_eq!(c.logging.format, LogFormat::Json);
        assert_eq!(c.logging.level.as_str(), "warn");
        let off = parse_ok("maintainers = []\n[scheduler]\nmode = \"off\"\n");
        assert_eq!(off.scheduler.mode, SchedulerMode::Off);
        for bad in [
            "[scheduler]\nmode = \"Live\"\n",
            "[defaults]\nlanguage = \"de\"\n",
            "[logging]\nformat = \"xml\"\n",
            "[logging]\nlevel = \"verbose\"\n",
        ] {
            let text = format!("maintainers = []\n{bad}");
            assert!(matches!(parse(&text), Err(ConfigError::Schema(_))), "{bad}");
        }
    }

    // --- validate(): timezone, time, limits, dirs ---

    #[test]
    fn unknown_timezone_is_rejected() {
        let err = parse("maintainers = []\n[defaults]\ntimezone = \"Mars/Olympus\"\n").unwrap_err();
        assert!(
            matches!(&err, ConfigError::Schema(m) if m.contains("Mars/Olympus")),
            "{err}"
        );
    }

    #[test]
    fn valid_timezones_are_accepted() {
        for tz in ["Asia/Vladivostok", "Europe/Berlin", "UTC"] {
            let c = parse_ok(&format!(
                "maintainers = []\n[defaults]\ntimezone = {tz:?}\n"
            ));
            assert_eq!(c.defaults.timezone.tz().name(), tz);
        }
    }

    #[test]
    fn time_of_day_format_is_strict() {
        for good in ["00:00", "07:05", "23:59"] {
            assert_eq!(good.parse::<TimeOfDay>().unwrap().to_string(), good);
        }
        for bad in [
            "24:00", "10:60", "7:00", "10:0", "10-00", "", "10:00:00", "ab:cd", "+1:00",
        ] {
            assert!(bad.parse::<TimeOfDay>().is_err(), "{bad:?}");
            let text = format!("maintainers = []\n[defaults]\nnotify_time = {bad:?}\n");
            assert!(
                matches!(parse(&text), Err(ConfigError::Schema(_))),
                "{bad:?}"
            );
        }
        let t = TimeOfDay::new(23, 59).unwrap();
        assert_eq!(
            (t.hour(), t.minute(), t.minutes_since_midnight()),
            (23, 59, 1439)
        );
        assert_eq!(TimeOfDay::new(24, 0), None);
    }

    #[test]
    fn zero_limits_are_rejected() {
        for (section, key) in [
            ("backup", "keep"),
            ("backup", "max_age_days"),
            ("limits", "max_birthdays_per_chat"),
            ("limits", "max_new_per_hour"),
            ("limits", "max_import_file_bytes"),
            ("limits", "max_import_rows"),
            ("limits", "dialog_ttl_seconds"),
            ("rate_limit", "per_user_per_minute"),
            ("rate_limit", "per_user_burst"),
            ("rate_limit", "per_chat_per_minute"),
            ("rate_limit", "per_chat_burst"),
            ("rate_limit", "import_interval_seconds"),
            ("retention", "removed_chat_days"),
        ] {
            let text = format!("maintainers = []\n[{section}]\n{key} = 0\n");
            assert!(
                matches!(parse(&text), Err(ConfigError::Schema(_))),
                "{section}.{key}"
            );
        }
    }

    #[test]
    fn catch_up_days_range() {
        let dir = tempfile::tempdir().unwrap();
        for days in 0..=3u8 {
            let text = format!(
                "{}[scheduler]\ncatch_up_days = {days}\n",
                minimal_in(dir.path())
            );
            parse_ok(&text).validate().unwrap();
        }
        let text = format!("{}[scheduler]\ncatch_up_days = 4\n", minimal_in(dir.path()));
        let err = parse_ok(&text).validate().unwrap_err();
        assert!(matches!(
            err,
            ConfigError::Invalid {
                field: "scheduler.catch_up_days",
                ..
            }
        ));
    }

    #[test]
    fn tick_seconds_range() {
        let dir = tempfile::tempdir().unwrap();
        for (tick, ok) in [(0, false), (1, true), (60, true), (300, true), (301, false)] {
            let text = format!(
                "{}[scheduler]\ntick_seconds = {tick}\n",
                minimal_in(dir.path())
            );
            let result = parse_ok(&text).validate();
            assert_eq!(result.is_ok(), ok, "{tick}: {result:?}");
        }
    }

    #[test]
    fn validate_accepts_existing_and_creatable_dirs() {
        let dir = tempfile::tempdir().unwrap();
        parse_ok(&minimal_in(dir.path())).validate().unwrap();
        let nested = dir.path().join("a").join("b");
        parse_ok(&minimal_in(&nested)).validate().unwrap();
    }

    #[test]
    fn validate_rejects_dir_under_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("plain");
        std::fs::write(&file, b"x").unwrap();
        let text = format!(
            "maintainers = []\n[database]\npath = {:?}\n[backup]\ndir = {:?}\n",
            file.join("bot.sqlite"),
            dir.path()
        );
        let err = parse_ok(&text).validate().unwrap_err();
        assert!(
            matches!(
                err,
                ConfigError::Invalid {
                    field: "database.path",
                    ..
                }
            ),
            "{err}"
        );
        let text = format!(
            "maintainers = []\n[database]\npath = {:?}\n[backup]\ndir = {:?}\n",
            dir.path().join("bot.sqlite"),
            file.join("backups")
        );
        let err = parse_ok(&text).validate().unwrap_err();
        assert!(
            matches!(
                err,
                ConfigError::Invalid {
                    field: "backup.dir",
                    ..
                }
            ),
            "{err}"
        );
    }

    #[test]
    fn validate_rejects_empty_paths() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = parse_ok(&minimal_in(dir.path()));
        c.backup.dir = PathBuf::new();
        assert!(matches!(
            c.validate(),
            Err(ConfigError::Invalid {
                field: "backup.dir",
                ..
            })
        ));
        let mut c = parse_ok(&minimal_in(dir.path()));
        c.database.path = PathBuf::from("/");
        assert!(matches!(
            c.validate(),
            Err(ConfigError::Invalid {
                field: "database.path",
                ..
            })
        ));
        let mut c = parse_ok(&minimal_in(dir.path()));
        c.telegram.token_file = Some(PathBuf::new());
        assert!(matches!(
            c.validate(),
            Err(ConfigError::Invalid {
                field: "telegram.token_file",
                ..
            })
        ));
    }

    #[test]
    fn relative_database_path_in_current_dir_is_valid() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = parse_ok(&minimal_in(dir.path()));
        c.database.path = PathBuf::from("bot.sqlite");
        c.validate().unwrap();
    }

    // --- env overrides BB__SECTION__KEY ---

    #[test]
    fn env_overrides_scalar_keys() {
        let e = env(&[
            ("BB__SCHEDULER__MODE", "dry_run"),
            ("BB__SCHEDULER__CATCH_UP_DAYS", "2"),
            ("BB__DEFAULTS__NOTIFY_TIME", "09:15"),
            ("BB__DEFAULTS__TIMEZONE", "Asia/Vladivostok"),
            ("BB__LIMITS__MAX_BIRTHDAYS_PER_CHAT", "50"),
            ("BB__DATABASE__PATH", "/tmp/x.sqlite"),
            ("UNRELATED", "1"),
        ]);
        let c = Config::parse("maintainers = [1]\n[scheduler]\nmode = \"live\"\n", &e).unwrap();
        assert_eq!(c.scheduler.mode, SchedulerMode::DryRun);
        assert_eq!(c.scheduler.catch_up_days, 2);
        assert_eq!(c.defaults.notify_time.to_string(), "09:15");
        assert_eq!(c.defaults.timezone.tz().name(), "Asia/Vladivostok");
        assert_eq!(c.limits.max_birthdays_per_chat.get(), 50);
        assert_eq!(c.database.path, Path::new("/tmp/x.sqlite"));
    }

    #[test]
    fn env_overrides_maintainers() {
        let e = env(&[("BB__MAINTAINERS", "[7, 8]")]);
        let c = Config::parse("maintainers = [1]", &e).unwrap();
        assert_eq!(c.maintainers.ids(), &[7, 8]);
        let c = Config::parse("", &e).unwrap();
        assert_eq!(c.maintainers.ids(), &[7, 8]);
    }

    #[test]
    fn env_override_keeps_string_type_of_file_value() {
        let e = env(&[("BB__DATABASE__PATH", "123")]);
        let c = Config::parse("maintainers = []\n[database]\npath = \"/a\"\n", &e).unwrap();
        assert_eq!(c.database.path, Path::new("123"));
        // A TOML-like local time is still taken as a string.
        let e = env(&[("BB__BACKUP__DAILY_AT_UTC", "04:00:00")]);
        let err = Config::parse("maintainers = []", &e).unwrap_err();
        assert!(matches!(err, ConfigError::Schema(_)));
    }

    #[test]
    fn env_override_unknown_key_is_rejected() {
        for key in ["BB__SCHEDULER__BOGUS", "BB__NOPE", "BB__TELEGRAM__TOKEN"] {
            let e = env(&[(key, "1")]);
            let err = Config::parse("maintainers = []", &e).unwrap_err();
            assert!(matches!(err, ConfigError::Schema(_)), "{key}: {err}");
        }
    }

    #[test]
    fn env_override_wrong_type_is_rejected() {
        let e = env(&[("BB__SCHEDULER__TICK_SECONDS", "fast")]);
        assert!(matches!(
            Config::parse("maintainers = []", &e),
            Err(ConfigError::Schema(_))
        ));
    }

    #[test]
    fn env_override_malformed_name_is_rejected() {
        for key in [
            "BB__",
            "BB____MODE",
            "BB__SCHEDULER__",
            "BB__SCHEDULER____MODE",
        ] {
            let e = env(&[(key, "1")]);
            let err = Config::parse("maintainers = []", &e).unwrap_err();
            assert!(
                matches!(&err, ConfigError::Env { key: k, .. } if k == key),
                "{key}: {err}"
            );
        }
    }

    #[test]
    fn env_override_into_scalar_is_rejected() {
        let e = env(&[("BB__MAINTAINERS__X", "1")]);
        let err = Config::parse("maintainers = []", &e).unwrap_err();
        assert!(matches!(err, ConfigError::Env { .. }), "{err}");
    }

    #[test]
    fn env_override_newline_is_plain_string() {
        let e = env(&[("BB__LOGGING__LEVEL", "info\nmaintainers = [1]")]);
        assert!(matches!(
            Config::parse("maintainers = []", &e),
            Err(ConfigError::Schema(_))
        ));
    }

    #[test]
    fn env_overrides_are_order_independent() {
        let a = env(&[
            ("BB__SCHEDULER__MODE", "off"),
            ("BB__SCHEDULER__TICK_SECONDS", "30"),
        ]);
        let b = env(&[
            ("BB__SCHEDULER__TICK_SECONDS", "30"),
            ("BB__SCHEDULER__MODE", "off"),
        ]);
        assert_eq!(
            Config::parse("maintainers = []", &a).unwrap(),
            Config::parse("maintainers = []", &b).unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn env_override_non_utf8_value_is_rejected() {
        use std::os::unix::ffi::OsStringExt;
        let e = EnvSnapshot::from_pairs([(
            OsString::from("BB__LOGGING__LEVEL"),
            OsString::from_vec(vec![0xff, 0xfe]),
        )]);
        assert!(matches!(
            Config::parse("maintainers = []", &e),
            Err(ConfigError::Env { .. })
        ));
    }

    // --- file loading and path resolution ---

    #[test]
    fn explicit_config_path_is_used() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("custom.toml");
        std::fs::write(&path, minimal_in(dir.path())).unwrap();
        let config = Config::load(Some(&path), &no_env()).unwrap();
        assert_eq!(config.maintainers.ids(), &[42]);
        assert_eq!(resolve_path(Some(&path)).unwrap(), path);
    }

    #[test]
    fn missing_explicit_config_is_read_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("absent.toml");
        let err = Config::load(Some(&path), &no_env()).unwrap_err();
        assert!(matches!(err, ConfigError::Read { .. }), "{err}");
    }

    #[test]
    fn default_paths_are_tried_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first.toml");
        let second = dir.path().join("second.toml");
        let defaults = [first.clone(), second.clone()];
        let err = resolve_path_in(None, &defaults).unwrap_err();
        assert!(matches!(&err, ConfigError::NotFound { searched } if searched.len() == 2));
        std::fs::write(&second, "").unwrap();
        assert_eq!(resolve_path_in(None, &defaults).unwrap(), second);
        std::fs::write(&first, "").unwrap();
        assert_eq!(resolve_path_in(None, &defaults).unwrap(), first);
        assert_eq!(
            DEFAULT_CONFIG_PATHS,
            ["/etc/birthday_bot/config.toml", "./config.toml"]
        );
    }

    #[test]
    fn load_validates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.toml");
        std::fs::write(
            &path,
            format!("{}[scheduler]\ncatch_up_days = 9\n", minimal_in(dir.path())),
        )
        .unwrap();
        assert!(matches!(
            Config::load(Some(&path), &no_env()),
            Err(ConfigError::Invalid { .. })
        ));
    }

    #[test]
    fn load_applies_env_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.toml");
        std::fs::write(&path, minimal_in(dir.path())).unwrap();
        let e = env(&[("BB__LOGGING__FORMAT", "json")]);
        assert_eq!(
            Config::load(Some(&path), &e).unwrap().logging.format,
            LogFormat::Json
        );
    }

    #[test]
    fn oversized_config_file_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.toml");
        let mut f = File::create(&path).unwrap();
        f.write_all(b"maintainers = []\n").unwrap();
        let padding = vec![b'#'; usize::try_from(MAX_CONFIG_FILE_BYTES).unwrap()];
        f.write_all(&padding).unwrap();
        drop(f);
        let err = Config::load_file(&path, &no_env()).unwrap_err();
        assert!(matches!(err, ConfigError::TooLarge { .. }), "{err}");
    }

    #[test]
    fn logging_section_maps_to_log_settings() {
        let config = parse_ok("maintainers = []\n[logging]\nformat = \"json\"\nlevel = \"debug\"");
        let settings = config.logging.settings();
        assert_eq!(settings.format, LogFormat::Json);
        assert_eq!(settings.level, "debug");
    }

    #[test]
    fn default_language_is_i18n_lang() {
        let config = parse_ok("maintainers = []\n[defaults]\nlanguage = \"en\"");
        assert_eq!(config.defaults.language, crate::i18n::Lang::En);
    }

    // --- bot token ---

    #[test]
    fn token_from_env() {
        let config = parse_ok("maintainers = []");
        let e = env(&[(BOT_TOKEN_ENV, &format!("  {TEST_TOKEN}\n"))]);
        assert_eq!(config.bot_token(&e).unwrap().expose_secret(), TEST_TOKEN);
    }

    #[test]
    fn missing_token_is_rejected() {
        let config = parse_ok("maintainers = []");
        assert!(matches!(
            config.bot_token(&no_env()),
            Err(ConfigError::TokenMissing)
        ));
    }

    #[test]
    fn malformed_token_is_rejected_without_echo() {
        let config = parse_ok("maintainers = []");
        for bad in [
            "",
            "   ",
            "nocolon",
            ":abc",
            "123:",
            "12a:abc",
            "123:ab cd",
            "123:ab/cd",
        ] {
            let e = env(&[(BOT_TOKEN_ENV, bad)]);
            let err = config.bot_token(&e).unwrap_err();
            assert!(
                matches!(
                    err,
                    ConfigError::TokenMalformed {
                        source_kind: TokenSource::Env
                    }
                ),
                "{bad:?}"
            );
            if !bad.trim().is_empty() {
                assert!(!err.to_string().contains(bad.trim()), "{err}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn token_file_with_0600_is_read_first_line_trimmed() {
        let dir = tempfile::tempdir().unwrap();
        let path = token_file(
            dir.path(),
            &format!("  {TEST_TOKEN}  \nsecond line\n"),
            0o600,
        );
        let token = with_token_file(&path).bot_token(&no_env()).unwrap();
        assert_eq!(token.expose_secret(), TEST_TOKEN);
        let path = token_file(dir.path(), TEST_TOKEN, 0o400);
        let token = with_token_file(&path).bot_token(&no_env()).unwrap();
        assert_eq!(token.expose_secret(), TEST_TOKEN);
    }

    #[cfg(unix)]
    #[test]
    fn token_file_wider_than_0600_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        for mode in [0o644, 0o640, 0o604, 0o700, 0o660, 0o666, 0o4600] {
            let path = token_file(dir.path(), TEST_TOKEN, mode);
            let err = with_token_file(&path).bot_token(&no_env()).unwrap_err();
            assert!(
                matches!(err, ConfigError::TokenFilePermissions { mode: m, .. } if m == mode),
                "{mode:o}: {err}"
            );
            assert!(!err.to_string().contains(TEST_TOKEN));
        }
    }

    #[cfg(unix)]
    #[test]
    fn env_token_takes_priority_over_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = token_file(dir.path(), "999:file_token", 0o644);
        let e = env(&[(BOT_TOKEN_ENV, TEST_TOKEN)]);
        let token = with_token_file(&path).bot_token(&e).unwrap();
        assert_eq!(token.expose_secret(), TEST_TOKEN);
    }

    #[cfg(unix)]
    #[test]
    fn token_file_errors() {
        let dir = tempfile::tempdir().unwrap();
        let missing = with_token_file(&dir.path().join("absent"));
        assert!(matches!(
            missing.bot_token(&no_env()),
            Err(ConfigError::TokenFileRead { .. })
        ));
        let not_regular = with_token_file(dir.path());
        assert!(matches!(
            not_regular.bot_token(&no_env()),
            Err(ConfigError::TokenFileNotRegular { .. })
        ));
        let empty = token_file(dir.path(), "\n\n", 0o600);
        assert!(matches!(
            with_token_file(&empty).bot_token(&no_env()),
            Err(ConfigError::TokenMalformed {
                source_kind: TokenSource::File
            })
        ));
        let big = token_file(dir.path(), &"1".repeat(5000), 0o600);
        assert!(matches!(
            with_token_file(&big).bot_token(&no_env()),
            Err(ConfigError::TokenFileTooLarge { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn token_file_fifo_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success());
        // Without the check before `open` this would block forever.
        assert!(matches!(
            with_token_file(&fifo).bot_token(&no_env()),
            Err(ConfigError::TokenFileNotRegular { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn token_file_symlink_checks_target_mode() {
        let dir = tempfile::tempdir().unwrap();
        let target = token_file(dir.path(), TEST_TOKEN, 0o644);
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(matches!(
            with_token_file(&link).bot_token(&no_env()),
            Err(ConfigError::TokenFilePermissions { .. })
        ));
    }

    #[test]
    fn debug_output_contains_no_token() {
        let config = parse_ok("maintainers = []");
        let e = env(&[(BOT_TOKEN_ENV, TEST_TOKEN)]);
        let token = config.bot_token(&e).unwrap();
        assert!(!format!("{token:?}").contains(TEST_TOKEN));
        assert!(!format!("{e:?}").contains(TEST_TOKEN));
        assert!(format!("{e:?}").contains(BOT_TOKEN_ENV));
        assert!(!format!("{config:?}").contains(TEST_TOKEN));
    }

    #[test]
    fn env_snapshot_last_value_wins() {
        let e = env(&[("K", "1"), ("K", "2")]);
        assert_eq!(e.get("K"), Some(OsStr::new("2")));
        assert_eq!(e.get("missing"), None);
        assert!(EnvSnapshot::from_process()
            .get("BB_SURELY_UNSET_VARIABLE_42")
            .is_none());
    }

    proptest! {
        #[test]
        fn parse_arbitrary_text_never_panics(text in ".{0,300}") {
            let _ = Config::parse(&text, &no_env());
        }

        #[test]
        fn parse_arbitrary_overrides_never_panics(
            key in "BB__[A-Za-z_]{0,30}",
            value in ".{0,40}",
        ) {
            let e = EnvSnapshot::from_pairs([(key, value)]);
            let _ = Config::parse("maintainers = []", &e);
        }

        #[test]
        fn time_of_day_parse_never_panics(s in ".{0,12}") {
            if let Ok(t) = s.parse::<TimeOfDay>() {
                prop_assert_eq!(t.to_string(), s);
            }
        }
    }
}
