//! Typed inline-button data and its wire format `v1:<op>[:args]`.
//!
//! Decoding accepts only the canonical form that `encode` produces, so every accepted string
//! round-trips; anything else is a [`StaleCallback`] shown to the user as an outdated button.

use std::fmt;
use std::str::FromStr;

use thiserror::Error;

use crate::domain::Feb29Policy;
use crate::i18n::Lang;

/// Maximum length of `callback_data` in bytes (Bot API).
pub const MAX_CALLBACK_DATA_LEN: usize = 64;

/// Version prefix of the current format.
const PREFIX: &str = "v1";

/// Longest timezone code that still fits `v1:set:tz:<code>` into [`MAX_CALLBACK_DATA_LEN`].
const MAX_TZ_CODE_LEN: usize = MAX_CALLBACK_DATA_LEN - "v1:set:tz:".len();

/// The callback data is unknown, outdated or malformed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("stale or unknown callback data")]
pub struct StaleCallback;

/// Field of a record edited through `v1:edit:<id>:<field>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EditField {
    /// Name.
    Name,
    /// Day and month.
    Date,
    /// Birth year.
    Year,
    /// Telegram username.
    Username,
}

impl EditField {
    /// All fields, in a stable order.
    pub const ALL: [EditField; 4] = [Self::Name, Self::Date, Self::Year, Self::Username];

    const fn as_str(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Date => "date",
            Self::Year => "year",
            Self::Username => "user",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|f| f.as_str() == s)
    }
}

/// Optional field of a record cleared through `v1:clr:<id>:<field>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClearField {
    /// Birth year.
    Year,
    /// Telegram username.
    Username,
}

impl ClearField {
    /// All fields, in a stable order.
    pub const ALL: [ClearField; 2] = [Self::Year, Self::Username];

    const fn as_str(self) -> &'static str {
        match self {
            Self::Year => "year",
            Self::Username => "user",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|f| f.as_str() == s)
    }
}

/// "Remind N days before" offset toggled through `v1:set:adv:<n>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AdvanceDays {
    /// On the day.
    D0,
    /// One day before.
    D1,
    /// Three days before.
    D3,
    /// Seven days before.
    D7,
}

impl AdvanceDays {
    /// All offsets, in ascending order.
    pub const ALL: [AdvanceDays; 4] = [Self::D0, Self::D1, Self::D3, Self::D7];

    /// Number of days.
    pub const fn days(self) -> u8 {
        match self {
            Self::D0 => 0,
            Self::D1 => 1,
            Self::D3 => 3,
            Self::D7 => 7,
        }
    }

    /// Maps a number of days to an offset; only 0, 1, 3 and 7 exist.
    pub fn from_days(days: u8) -> Option<Self> {
        Self::ALL.into_iter().find(|a| a.days() == days)
    }
}

/// Format of `v1:exp:<format>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExportFormat {
    /// CSV file.
    Csv,
    /// JSON file (format v2).
    Json,
}

impl ExportFormat {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Csv => "csv",
            Self::Json => "json",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "csv" => Some(Self::Csv),
            "json" => Some(Self::Json),
            _ => None,
        }
    }
}

/// Notification time `HHMM` in `v1:set:time:<HHMM>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct HourMinute {
    hour: u8,
    minute: u8,
}

impl HourMinute {
    /// Creates a time; `None` unless `hour < 24` and `minute < 60`.
    pub const fn new(hour: u8, minute: u8) -> Option<Self> {
        if hour < 24 && minute < 60 {
            Some(Self { hour, minute })
        } else {
            None
        }
    }

    /// Hour, 0..=23.
    pub const fn hour(self) -> u8 {
        self.hour
    }

    /// Minute, 0..=59.
    pub const fn minute(self) -> u8 {
        self.minute
    }

    fn parse(s: &str) -> Option<Self> {
        if s.len() != 4 || !s.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let hour = s.get(..2)?.parse().ok()?;
        let minute = s.get(2..)?.parse().ok()?;
        Self::new(hour, minute)
    }
}

impl fmt::Display for HourMinute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:02}{:02}", self.hour, self.minute)
    }
}

/// Timezone code in `v1:set:tz:<code>`: 1..=[`MAX_TZ_CODE_LEN`] bytes of `[A-Za-z0-9_/+-]`.
///
/// Only the format is checked here, not whether the timezone exists.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TzCode(String);

impl TzCode {
    /// Validates a code.
    pub fn new(code: &str) -> Option<Self> {
        let valid = !code.is_empty()
            && code.len() <= MAX_TZ_CODE_LEN
            && code
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'/' | b'+' | b'-'));
        valid.then(|| Self(code.to_owned()))
    }

    /// The code as given.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// One-time token of a confirmation button against replay: 8 base32 characters (40 bits).
///
/// `Debug` hides the value so it cannot leak into logs.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Nonce([u8; Nonce::LEN]);

impl Nonce {
    /// Length in characters.
    const LEN: usize = 8;

    const ALPHABET: &'static [u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

    /// Generates a random nonce.
    pub fn random() -> Self {
        Self::from_bits(rand::random())
    }

    /// Nonce from the low 40 bits of `bits`.
    pub fn from_bits(bits: u64) -> Self {
        let mut out = [b'A'; Self::LEN];
        for (index, slot) in out.iter_mut().enumerate() {
            let shift = 5 * (Self::LEN - 1 - index);
            let digit = usize::try_from((bits >> shift) & 0x1f).unwrap_or(0);
            if let Some(&c) = Self::ALPHABET.get(digit) {
                *slot = c;
            }
        }
        Self(out)
    }

    /// Parses a nonce; only the canonical upper-case form is accepted.
    pub fn parse(s: &str) -> Option<Self> {
        let bytes: [u8; Self::LEN] = s.as_bytes().try_into().ok()?;
        bytes
            .iter()
            .all(|b| Self::ALPHABET.contains(b))
            .then_some(Self(bytes))
    }

    /// The nonce as stored in `dialogs`.
    pub fn as_str(&self) -> &str {
        // The bytes are always from the ASCII alphabet.
        std::str::from_utf8(&self.0).unwrap_or("")
    }
}

impl fmt::Debug for Nonce {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Nonce(<redacted>)")
    }
}

impl FromStr for Nonce {
    type Err = StaleCallback;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or(StaleCallback)
    }
}

/// Data of an inline button; pages are zero-based.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum CallbackData {
    /// `v1:menu` — main menu.
    Menu,
    /// `v1:list:<page>` — list page.
    List {
        /// Page number.
        page: u16,
    },
    /// `v1:up` — upcoming birthdays.
    Upcoming,
    /// `v1:card:<id>:<page>` — record card, opened from list page `page`.
    Card {
        /// Birthday id.
        id: i64,
        /// List page to return to.
        page: u16,
    },
    /// `v1:edit:<id>:<field>` — edit a field (ForceReply).
    Edit {
        /// Birthday id.
        id: i64,
        /// Field to edit.
        field: EditField,
    },
    /// `v1:clr:<id>:<field>` — clear the year or username.
    Clear {
        /// Birthday id.
        id: i64,
        /// Field to clear.
        field: ClearField,
    },
    /// `v1:del:<id>` — ask to confirm deletion.
    Delete {
        /// Birthday id.
        id: i64,
    },
    /// `v1:dely:<id>:<nonce>` — confirm deletion.
    DeleteConfirm {
        /// Birthday id.
        id: i64,
        /// Nonce of the confirmation dialog.
        nonce: Nonce,
    },
    /// `v1:add` — start the add wizard.
    Add,
    /// `v1:add:skip` — skip an optional wizard step.
    AddSkip,
    /// `v1:add:save` — save the draft.
    AddSave,
    /// `v1:add:dup` — save despite a probable duplicate.
    AddDuplicate,
    /// `v1:cancel` — cancel the own dialog.
    Cancel,
    /// `v1:set` — settings screen.
    Settings,
    /// `v1:set:on` — enable reminders.
    NotificationsOn,
    /// `v1:set:off` — disable reminders.
    NotificationsOff,
    /// `v1:set:tz` (screen) or `v1:set:tz:<code>` (choose).
    Timezone(Option<TzCode>),
    /// `v1:set:tzo` — prompt for a free-form time zone.
    TimezoneOther,
    /// `v1:set:time` (screen) or `v1:set:time:<HHMM>` (choose).
    NotifyTime(Option<HourMinute>),
    /// `v1:set:adv:<0|1|3|7>` — toggle "N days before".
    Advance(AdvanceDays),
    /// `v1:set:f29:<feb28|mar1>` — 29 February policy.
    Feb29(Feb29Policy),
    /// `v1:set:tpl` — template screen.
    Template,
    /// `v1:set:tpl:reset` — reset the template.
    TemplateReset,
    /// `v1:set:lang:<ru|en>` — chat language.
    Language(Lang),
    /// `v1:io` — import/export screen.
    ImportExport,
    /// `v1:exp:<csv|json>` — send an export file.
    Export(ExportFormat),
    /// `v1:imp` — wait for an import file.
    Import,
    /// `v1:imp:tpl` — send the import template.
    ImportTemplate,
    /// `v1:imp:ok:<nonce>` — confirm the import.
    ImportConfirm {
        /// Nonce of the import dialog.
        nonce: Nonce,
    },
    /// `v1:fgt` — ask to confirm `/forget`.
    Forget,
    /// `v1:fgt:y:<nonce>` — confirm `/forget`.
    ForgetConfirm {
        /// Nonce of the forget dialog.
        nonce: Nonce,
    },
    /// `v1:me` — personal subscription.
    Me,
}

impl CallbackData {
    /// Encodes the data as `v1:<op>[:args]`.
    pub fn encode(&self) -> String {
        let body = match self {
            Self::Menu => "menu".to_owned(),
            Self::List { page } => format!("list:{page}"),
            Self::Upcoming => "up".to_owned(),
            Self::Card { id, page } => format!("card:{id}:{page}"),
            Self::Edit { id, field } => format!("edit:{id}:{}", field.as_str()),
            Self::Clear { id, field } => format!("clr:{id}:{}", field.as_str()),
            Self::Delete { id } => format!("del:{id}"),
            Self::DeleteConfirm { id, nonce } => format!("dely:{id}:{}", nonce.as_str()),
            Self::Add => "add".to_owned(),
            Self::AddSkip => "add:skip".to_owned(),
            Self::AddSave => "add:save".to_owned(),
            Self::AddDuplicate => "add:dup".to_owned(),
            Self::Cancel => "cancel".to_owned(),
            Self::Settings => "set".to_owned(),
            Self::NotificationsOn => "set:on".to_owned(),
            Self::NotificationsOff => "set:off".to_owned(),
            Self::Timezone(None) => "set:tz".to_owned(),
            Self::Timezone(Some(code)) => format!("set:tz:{}", code.as_str()),
            Self::TimezoneOther => "set:tzo".to_owned(),
            Self::NotifyTime(None) => "set:time".to_owned(),
            Self::NotifyTime(Some(time)) => format!("set:time:{time}"),
            Self::Advance(days) => format!("set:adv:{}", days.days()),
            Self::Feb29(policy) => format!("set:f29:{}", policy.as_str()),
            Self::Template => "set:tpl".to_owned(),
            Self::TemplateReset => "set:tpl:reset".to_owned(),
            Self::Language(lang) => format!("set:lang:{}", lang.code()),
            Self::ImportExport => "io".to_owned(),
            Self::Export(format) => format!("exp:{}", format.as_str()),
            Self::Import => "imp".to_owned(),
            Self::ImportTemplate => "imp:tpl".to_owned(),
            Self::ImportConfirm { nonce } => format!("imp:ok:{}", nonce.as_str()),
            Self::Forget => "fgt".to_owned(),
            Self::ForgetConfirm { nonce } => format!("fgt:y:{}", nonce.as_str()),
            Self::Me => "me".to_owned(),
        };
        format!("{PREFIX}:{body}")
    }

    /// Decodes `callback_data`; anything but the canonical form is a [`StaleCallback`].
    pub fn decode(data: &str) -> Result<Self, StaleCallback> {
        if data.len() > MAX_CALLBACK_DATA_LEN {
            return Err(StaleCallback);
        }
        let mut parts = data.split(':');
        if parts.next() != Some(PREFIX) {
            return Err(StaleCallback);
        }
        let args: Vec<&str> = parts.collect();
        Self::decode_args(&args).ok_or(StaleCallback)
    }

    fn decode_args(args: &[&str]) -> Option<Self> {
        let data = match *args {
            ["menu"] => Self::Menu,
            ["list", page] => Self::List {
                page: parse_u16(page)?,
            },
            ["up"] => Self::Upcoming,
            ["card", id, page] => Self::Card {
                id: parse_i64(id)?,
                page: parse_u16(page)?,
            },
            ["edit", id, field] => Self::Edit {
                id: parse_i64(id)?,
                field: EditField::parse(field)?,
            },
            ["clr", id, field] => Self::Clear {
                id: parse_i64(id)?,
                field: ClearField::parse(field)?,
            },
            ["del", id] => Self::Delete { id: parse_i64(id)? },
            ["dely", id, nonce] => Self::DeleteConfirm {
                id: parse_i64(id)?,
                nonce: Nonce::parse(nonce)?,
            },
            ["add"] => Self::Add,
            ["add", "skip"] => Self::AddSkip,
            ["add", "save"] => Self::AddSave,
            ["add", "dup"] => Self::AddDuplicate,
            ["cancel"] => Self::Cancel,
            ["set"] => Self::Settings,
            ["set", "on"] => Self::NotificationsOn,
            ["set", "off"] => Self::NotificationsOff,
            ["set", "tz"] => Self::Timezone(None),
            ["set", "tzo"] => Self::TimezoneOther,
            // IANA names contain `/` but never `:`, so the code is one segment.
            ["set", "tz", code] => Self::Timezone(Some(TzCode::new(code)?)),
            ["set", "time"] => Self::NotifyTime(None),
            ["set", "time", time] => Self::NotifyTime(Some(HourMinute::parse(time)?)),
            ["set", "adv", days] => {
                let days = parse_canonical::<u8>(days)?;
                Self::Advance(AdvanceDays::from_days(days)?)
            }
            ["set", "f29", policy] => Self::Feb29(match policy {
                "feb28" => Feb29Policy::Feb28,
                "mar1" => Feb29Policy::Mar1,
                _ => return None,
            }),
            ["set", "tpl"] => Self::Template,
            ["set", "tpl", "reset"] => Self::TemplateReset,
            ["set", "lang", code] => {
                Self::Language(Lang::ALL.into_iter().find(|lang| lang.code() == code)?)
            }
            ["io"] => Self::ImportExport,
            ["exp", format] => Self::Export(ExportFormat::parse(format)?),
            ["imp"] => Self::Import,
            ["imp", "tpl"] => Self::ImportTemplate,
            ["imp", "ok", nonce] => Self::ImportConfirm {
                nonce: Nonce::parse(nonce)?,
            },
            ["fgt"] => Self::Forget,
            ["fgt", "y", nonce] => Self::ForgetConfirm {
                nonce: Nonce::parse(nonce)?,
            },
            ["me"] => Self::Me,
            _ => return None,
        };
        Some(data)
    }
}

impl FromStr for CallbackData {
    type Err = StaleCallback;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::decode(s)
    }
}

/// Parses a decimal number only in canonical form: no `+`, leading zeros or `-0`.
fn parse_canonical<T>(s: &str) -> Option<T>
where
    T: FromStr + ToString,
{
    let value: T = s.parse().ok()?;
    (value.to_string() == s).then_some(value)
}

fn parse_i64(s: &str) -> Option<i64> {
    parse_canonical(s)
}

fn parse_u16(s: &str) -> Option<u16> {
    parse_canonical(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nonce() -> Nonce {
        Nonce::from_bits(0x12_3456_789a)
    }

    /// One value of every variant, with maximal arguments where they exist.
    fn all_variants() -> Vec<CallbackData> {
        let max_tz = TzCode::new(&"A".repeat(MAX_TZ_CODE_LEN)).unwrap();
        let mut all = vec![
            CallbackData::Menu,
            CallbackData::List { page: u16::MAX },
            CallbackData::List { page: 0 },
            CallbackData::Upcoming,
            CallbackData::Card {
                id: i64::MIN,
                page: u16::MAX,
            },
            CallbackData::Card {
                id: i64::MAX,
                page: 0,
            },
            CallbackData::Delete { id: i64::MIN },
            CallbackData::DeleteConfirm {
                id: i64::MIN,
                nonce: nonce(),
            },
            CallbackData::Add,
            CallbackData::AddSkip,
            CallbackData::AddSave,
            CallbackData::AddDuplicate,
            CallbackData::Cancel,
            CallbackData::Settings,
            CallbackData::NotificationsOn,
            CallbackData::NotificationsOff,
            CallbackData::Timezone(None),
            CallbackData::TimezoneOther,
            CallbackData::Timezone(Some(max_tz)),
            CallbackData::Timezone(Some(
                TzCode::new("America/Argentina/ComodRivadavia").unwrap(),
            )),
            CallbackData::NotifyTime(None),
            CallbackData::NotifyTime(Some(HourMinute::new(23, 59).unwrap())),
            CallbackData::NotifyTime(Some(HourMinute::new(0, 0).unwrap())),
            CallbackData::Feb29(Feb29Policy::Feb28),
            CallbackData::Feb29(Feb29Policy::Mar1),
            CallbackData::Template,
            CallbackData::TemplateReset,
            CallbackData::ImportExport,
            CallbackData::Export(ExportFormat::Csv),
            CallbackData::Export(ExportFormat::Json),
            CallbackData::Import,
            CallbackData::ImportTemplate,
            CallbackData::ImportConfirm { nonce: nonce() },
            CallbackData::Forget,
            CallbackData::ForgetConfirm { nonce: nonce() },
            CallbackData::Me,
        ];
        for field in EditField::ALL {
            all.push(CallbackData::Edit {
                id: i64::MIN,
                field,
            });
        }
        for field in ClearField::ALL {
            all.push(CallbackData::Clear {
                id: i64::MIN,
                field,
            });
        }
        for days in AdvanceDays::ALL {
            all.push(CallbackData::Advance(days));
        }
        for lang in Lang::ALL {
            all.push(CallbackData::Language(lang));
        }
        all
    }

    #[test]
    fn every_variant_round_trips() {
        for data in all_variants() {
            let encoded = data.encode();
            assert_eq!(
                CallbackData::decode(&encoded),
                Ok(data.clone()),
                "{encoded}"
            );
            assert_eq!(encoded.parse::<CallbackData>(), Ok(data));
        }
    }

    #[test]
    fn max_values_fit_64_bytes() {
        for data in all_variants() {
            let encoded = data.encode();
            assert!(
                encoded.len() <= MAX_CALLBACK_DATA_LEN,
                "{encoded} is {} bytes",
                encoded.len()
            );
            assert!(encoded.is_ascii());
        }
    }

    #[test]
    fn wire_format_matches_documented_table() {
        let n = nonce();
        let cases = [
            (CallbackData::Menu, "v1:menu".to_owned()),
            (CallbackData::List { page: 3 }, "v1:list:3".to_owned()),
            (CallbackData::Upcoming, "v1:up".to_owned()),
            (
                CallbackData::Card { id: 42, page: 1 },
                "v1:card:42:1".to_owned(),
            ),
            (
                CallbackData::Edit {
                    id: 7,
                    field: EditField::Username,
                },
                "v1:edit:7:user".to_owned(),
            ),
            (
                CallbackData::Clear {
                    id: 7,
                    field: ClearField::Year,
                },
                "v1:clr:7:year".to_owned(),
            ),
            (CallbackData::Delete { id: 9 }, "v1:del:9".to_owned()),
            (
                CallbackData::DeleteConfirm { id: 9, nonce: n },
                format!("v1:dely:9:{}", n.as_str()),
            ),
            (CallbackData::AddDuplicate, "v1:add:dup".to_owned()),
            (
                CallbackData::Timezone(Some(TzCode::new("Europe/Moscow").unwrap())),
                "v1:set:tz:Europe/Moscow".to_owned(),
            ),
            (
                CallbackData::NotifyTime(Some(HourMinute::new(7, 5).unwrap())),
                "v1:set:time:0705".to_owned(),
            ),
            (
                CallbackData::Advance(AdvanceDays::D3),
                "v1:set:adv:3".to_owned(),
            ),
            (
                CallbackData::Feb29(Feb29Policy::Mar1),
                "v1:set:f29:mar1".to_owned(),
            ),
            (CallbackData::TemplateReset, "v1:set:tpl:reset".to_owned()),
            (
                CallbackData::Language(Lang::En),
                "v1:set:lang:en".to_owned(),
            ),
            (
                CallbackData::Export(ExportFormat::Csv),
                "v1:exp:csv".to_owned(),
            ),
            (
                CallbackData::ImportConfirm { nonce: n },
                format!("v1:imp:ok:{}", n.as_str()),
            ),
            (
                CallbackData::ForgetConfirm { nonce: n },
                format!("v1:fgt:y:{}", n.as_str()),
            ),
            (CallbackData::Me, "v1:me".to_owned()),
        ];
        for (data, wire) in cases {
            assert_eq!(data.encode(), wire);
        }
    }

    #[test]
    fn unknown_prefix_or_version_is_stale() {
        for data in [
            "",
            "menu",
            "v0:menu",
            "v2:menu",
            "V1:menu",
            "v1",
            "v1:",
            "v1:unknown",
            "add_birthday",
            "v1:menu:extra",
            "v1:list",
            "v1:set:on:1",
            "v1:menux",
        ] {
            assert_eq!(CallbackData::decode(data), Err(StaleCallback), "{data:?}");
        }
    }

    #[test]
    fn non_canonical_numbers_are_stale() {
        for data in [
            "v1:list:01",
            "v1:list:+1",
            "v1:list:-1",
            "v1:list:65536",
            "v1:list: 1",
            "v1:list:",
            "v1:card:007:0",
            "v1:card:-0:0",
            "v1:card:+5:0",
            "v1:card:9223372036854775808:0",
            "v1:del:1e3",
            "v1:set:adv:2",
            "v1:set:adv:03",
            "v1:set:time:2400",
            "v1:set:time:0760",
            "v1:set:time:700",
            "v1:set:time:07:00",
        ] {
            assert_eq!(CallbackData::decode(data), Err(StaleCallback), "{data:?}");
        }
    }

    #[test]
    fn bad_arguments_are_stale() {
        for data in [
            "v1:edit:1:note",
            "v1:clr:1:name",
            "v1:clr:1:date",
            "v1:set:f29:feb29",
            "v1:set:lang:de",
            "v1:exp:xml",
            "v1:set:tz:Europe Moscow",
            "v1:set:tz:",
            "v1:set:tz:Europe/Москва",
        ] {
            assert_eq!(CallbackData::decode(data), Err(StaleCallback), "{data:?}");
        }
        let too_long = format!("v1:set:tz:{}", "A".repeat(MAX_TZ_CODE_LEN + 1));
        assert_eq!(CallbackData::decode(&too_long), Err(StaleCallback));
    }

    #[test]
    fn nonce_must_be_canonical_base32() {
        for nonce in [
            "ABCDEFG",
            "ABCDEFGHI",
            "abcdefgh",
            "ABCDEFG1",
            "ABCDEFG8",
            "ABCDEFG=",
        ] {
            assert!(Nonce::parse(nonce).is_none(), "{nonce}");
            let data = format!("v1:dely:1:{nonce}");
            assert_eq!(CallbackData::decode(&data), Err(StaleCallback), "{data}");
        }
        let n = Nonce::parse("ABCDEFG2").unwrap();
        assert_eq!(n.as_str(), "ABCDEFG2");
        assert_eq!("ABCDEFG2".parse::<Nonce>(), Ok(n));
    }

    #[test]
    fn nonce_from_bits_uses_40_bits() {
        assert_eq!(Nonce::from_bits(0).as_str(), "AAAAAAAA");
        assert_eq!(Nonce::from_bits(0xff_ffff_ffff).as_str(), "77777777");
        // Bits above 40 are ignored.
        assert_eq!(Nonce::from_bits(1 << 40), Nonce::from_bits(0));
        assert_eq!(Nonce::from_bits(1).as_str(), "AAAAAAAB");
        let random: Vec<Nonce> = (0..32).map(|_| Nonce::random()).collect();
        assert!(random.iter().all(|n| Nonce::parse(n.as_str()) == Some(*n)));
        assert!(random.windows(2).any(|w| w[0] != w[1]));
    }

    #[test]
    fn nonce_debug_is_redacted() {
        let n = Nonce::parse("ABCDEFG2").unwrap();
        let debug = format!("{:?}", CallbackData::ForgetConfirm { nonce: n });
        assert!(!debug.contains("ABCDEFG2"), "{debug}");
    }

    #[test]
    fn value_types_validate_ranges() {
        assert!(HourMinute::new(24, 0).is_none());
        assert!(HourMinute::new(0, 60).is_none());
        let t = HourMinute::new(9, 30).unwrap();
        assert_eq!(
            (t.hour(), t.minute(), t.to_string()),
            (9, 30, "0930".to_owned())
        );
        assert_eq!(AdvanceDays::from_days(7), Some(AdvanceDays::D7));
        assert_eq!(AdvanceDays::from_days(2), None);
        assert!(TzCode::new("UTC").is_some());
        assert!(TzCode::new("Etc/GMT+3").is_some());
        assert!(TzCode::new("").is_none());
        assert!(TzCode::new("a:b").is_none());
    }

    mod props {
        use super::*;
        use proptest::prelude::*;

        proptest! {
            #[test]
            fn decode_never_panics_and_accepts_only_canonical(data in ".{0,80}") {
                if let Ok(decoded) = CallbackData::decode(&data) {
                    prop_assert_eq!(decoded.encode(), data);
                }
            }

            #[test]
            fn ids_round_trip(id in any::<i64>(), page in any::<u16>(), bits in any::<u64>()) {
                let nonce = Nonce::from_bits(bits);
                for data in [
                    CallbackData::Card { id, page },
                    CallbackData::DeleteConfirm { id, nonce },
                    CallbackData::Clear { id, field: ClearField::Username },
                ] {
                    let encoded = data.encode();
                    prop_assert!(encoded.len() <= MAX_CALLBACK_DATA_LEN);
                    prop_assert_eq!(CallbackData::decode(&encoded), Ok(data));
                }
            }
        }
    }
}
