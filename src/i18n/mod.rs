//! Localization catalog: every user-visible string, looked up by [`Key`] and [`Lang`] via [`t`].
//!
//! Templates are plain text with `{name}` placeholders, the same set in every language. The
//! Telegram layer escapes the result before sending, and substitution is single-pass, so argument
//! values are never expanded.

mod en;
mod ru;

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// Language of the bot's user interface, stored in `chats.language` as [`Lang::code`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Lang {
    /// Russian; the default when nothing else is known.
    #[default]
    Ru,
    /// English.
    En,
}

impl Lang {
    /// All supported languages.
    pub const ALL: [Lang; 2] = [Lang::Ru, Lang::En];

    /// Code stored in the database and the configuration.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Lang::Ru => "ru",
            Lang::En => "en",
        }
    }

    /// Maps a Telegram `language_code`: `ru*` gives [`Lang::Ru`], any other non-blank code
    /// [`Lang::En`], a blank one `None`.
    #[must_use]
    pub fn from_language_code(code: &str) -> Option<Lang> {
        let code = code.trim();
        if code.is_empty() {
            return None;
        }
        let is_ru = code
            .get(..2)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("ru"));
        Some(if is_ru { Lang::Ru } else { Lang::En })
    }

    /// Resolves the language of an update: the chat setting, else the user's `language_code`,
    /// else `default` from the config.
    #[must_use]
    pub fn resolve(
        chat_lang: Option<Lang>,
        user_language_code: Option<&str>,
        default: Lang,
    ) -> Lang {
        chat_lang
            .or_else(|| user_language_code.and_then(Lang::from_language_code))
            .unwrap_or(default)
    }
}

impl fmt::Display for Lang {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

/// Unsupported stored or configured language code.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unsupported language code (expected \"ru\" or \"en\")")]
pub struct ParseLangError;

impl FromStr for Lang {
    type Err = ParseLangError;

    /// Strict: accepts only `ru` and `en`, like the database CHECK.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "ru" => Ok(Lang::Ru),
            "en" => Ok(Lang::En),
            _ => Err(ParseLangError),
        }
    }
}

/// Declares [`Key`], `Key::ALL` and `Key::placeholders` from one list so they cannot disagree.
macro_rules! keys {
    ($(
        $(#[doc = $doc:literal])+
        $name:ident => [$($ph:literal),* $(,)?]
    ),+ $(,)?) => {
        /// Identifier of a user-visible string in the catalog.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        #[non_exhaustive]
        pub enum Key {
            $(
                $(#[doc = $doc])+
                $name,
            )+
        }

        impl Key {
            /// Every key, in declaration order.
            #[cfg(test)]
            pub const ALL: &'static [Key] = &[$(Key::$name),+];

            /// Placeholder names of this key's template, the same in every language.
            #[cfg(test)]
            #[must_use]
            pub const fn placeholders(self) -> &'static [&'static str] {
                match self {
                    $(Key::$name => &[$($ph),*],)+
                }
            }
        }
    };
}

keys! {
    /// `/start` greeting for the owner or an administrator.
    StartGreeting => [],
    /// Internal error notice; shows only the incident id, never error details.
    InternalError => ["incident_id"],
    /// Refusal for a group member who is not an administrator.
    AccessDenied => [],
    /// Notice that the user or chat exceeded the rate limit.
    RateLimited => ["seconds"],
    /// Hint for a private message that is neither a command nor dialog input.
    UnknownInputPrivate => [],
    /// Alert for an unknown or outdated inline button.
    ButtonExpired => [],
    /// Confirmation that the active dialog was cancelled (`/cancel`).
    DialogCancelled => [],
    /// Reply to `/cancel` when there is no active dialog.
    NothingToCancel => [],
    /// Notice that the dialog expired by TTL.
    DialogExpired => [],
    /// Refusal when `getChatMember` failed: the action is denied, not allowed.
    PermissionCheckFailed => [],
    /// Reminder section header: birthdays on the reference date.
    ReminderToday => [],
    /// Reminder section header: catch-up of yesterday's slot.
    ReminderYesterday => ["date"],
    /// Reminder section header: an occurrence two or more days ago.
    ReminderPast => ["date"],
    /// Reminder section header: birthdays tomorrow (offset 1).
    ReminderTomorrow => ["date"],
    /// Reminder section header "in N days", plural "one" (ru: 21, 31 …; en: 1).
    ReminderInDaysOne => ["days", "date"],
    /// Reminder section header "in N days", plural "few" (ru: 2–4, 22–24 …).
    ReminderInDaysFew => ["days", "date"],
    /// Reminder section header "in N days", plural "many" (ru: 5–20 …; en: all but 1).
    ReminderInDaysMany => ["days", "date"],
    /// Closing line of a reminder.
    ReminderFooter => [],
    /// Title of the main menu.
    MenuTitle => [],
    /// Main menu button "Add".
    MenuAdd => [],
    /// Main menu button "List".
    MenuList => [],
    /// Main menu button "Upcoming".
    MenuUpcoming => [],
    /// Main menu button "Settings".
    MenuSettings => [],
    /// Main menu button "Import/export".
    MenuImportExport => [],
    /// `/start` help for a group member who cannot manage the chat.
    StartMemberHelp => [],
    /// Hint for `/menu` from a group member: the menu is for administrators.
    MenuMemberHint => [],
    /// Alert for a record button whose record is gone or not in this chat.
    RecordNotFound => [],
    // --- help, command menu, v1 aliases ---
    /// Menu description of `/start` (`setMyCommands`).
    CmdStart => [],
    /// Menu description of `/help`.
    CmdHelp => [],
    /// Menu description of `/menu`.
    CmdMenu => [],
    /// Menu description of `/add`.
    CmdAdd => [],
    /// Menu description of `/list`.
    CmdList => [],
    /// Menu description of `/upcoming`.
    CmdUpcoming => [],
    /// Menu description of `/find`.
    CmdFind => [],
    /// Menu description of `/settings`.
    CmdSettings => [],
    /// Menu description of `/import`.
    CmdImport => [],
    /// Menu description of `/export`.
    CmdExport => [],
    /// Menu description of `/cancel`.
    CmdCancel => [],
    /// Menu description of `/forget`.
    CmdForget => [],
    /// Menu description of `/status`, maintainer scope only.
    CmdStatus => [],
    /// Menu description of `/backup`, maintainer scope only.
    CmdBackup => [],
    /// `/help` intro for the owner of a private chat.
    HelpIntroPrivate => [],
    /// `/help` intro for a group administrator.
    HelpIntroGroupAdmin => [],
    /// `/help` intro for a group member: reading only.
    HelpIntroGroupMember => [],
    /// Header of the command list in `/help`.
    HelpCommandsHeader => [],
    /// "Data" section of `/help` for those who manage the chat.
    HelpDataManager => [],
    /// "Data" section of `/help` for a group member.
    HelpDataMember => [],
    /// One-time hint after the first v1 alias in a chat.
    AliasHint => [],
    /// Hint of the `/remove` alias shown with the list.
    AliasRemoveHint => [],
    /// `/checkcontrol` in a private chat: the owner manages it.
    CheckControlPrivate => [],
    /// `/checkcontrol` from a group administrator.
    CheckControlAdmin => [],
    /// `/checkcontrol` from a group member: cannot manage.
    CheckControlMember => [],
    // --- add one line and the add wizard ---
    /// Wizard prompt of the name step.
    AddPromptName => [],
    /// Wizard prompt of the date step.
    AddPromptDate => [],
    /// Wizard prompt of the optional year step.
    AddPromptYear => [],
    /// Wizard prompt of the optional username step.
    AddPromptUsername => [],
    /// Group prompt with an inline keyboard: reply to this message.
    AddReplyHint => [],
    /// Wizard answer that is not text (a sticker, a photo).
    AddInputNotText => [],
    /// Title of the wizard confirmation card.
    AddConfirmTitle => [],
    /// Header of the probable duplicate warning.
    AddDuplicateTitle => [],
    /// Title of the card "Saved".
    AddSaved => [],
    /// Button "Save" of the wizard card.
    AddButtonSave => [],
    /// Button "Edit" of the wizard card and of the card "Saved".
    AddButtonEdit => [],
    /// Button "Cancel" of every confirmation.
    ButtonCancel => [],
    /// Button "Skip" of the optional wizard steps.
    AddButtonSkip => [],
    /// Button "Add anyway" of the duplicate warning.
    AddButtonDuplicate => [],
    /// A quota of records was reached; nothing saved.
    AddLimitReached => ["limit"],
    /// Validation: empty input.
    InputEmpty => [],
    /// Validation: input far too long.
    InputTooLong => [],
    /// Validation: no separator between name and date.
    InputMissingSeparator => [],
    /// Validation: more than three fields.
    InputTooManyFields => [],
    /// Validation: empty name.
    NameEmpty => [],
    /// Validation: name longer than the grapheme limit.
    NameTooLong => ["max"],
    /// Validation: name with a line break.
    NameLineBreak => [],
    /// Validation: name with a control or invisible character.
    NameControlChar => [],
    /// Validation: name with `/`, `@` or `_`.
    NameForbiddenChar => ["char"],
    /// Validation: name that looks like a link.
    NameUrl => [],
    /// Validation: name with characters outside the allowed set.
    NameCharset => [],
    /// Validation: overly complex character in a name.
    NameTooComplex => [],
    /// Validation: empty date.
    DateEmpty => [],
    /// Validation: non-ASCII digits in a date.
    DateNonAsciiDigit => [],
    /// Validation: unrecognised date format.
    DateBadFormat => [],
    /// Validation: month out of range.
    DateMonthOutOfRange => ["month"],
    /// Validation: day out of range; `month_in` is one of the `MonthIn*` texts.
    DateDayOutOfRange => ["day", "month_in"],
    /// Validation: year before the minimum.
    DateYearTooEarly => ["min"],
    /// Validation: year after the current year.
    DateYearInFuture => ["year"],
    /// Validation: 29 February with a non-leap year.
    DateNotLeapYear => ["year"],
    /// Validation: empty username.
    UsernameEmpty => [],
    /// Validation: username with characters other than `A-Za-z0-9_`.
    UsernameCharset => [],
    /// Validation: username shorter than the minimum.
    UsernameTooShort => ["min"],
    /// Validation: username longer than the maximum.
    UsernameTooLong => ["max"],
    /// Month name after «В …» for [`Key::DateDayOutOfRange`]: January.
    MonthInJan => [],
    /// February, see [`Key::MonthInJan`].
    MonthInFeb => [],
    /// March, see [`Key::MonthInJan`].
    MonthInMar => [],
    /// April, see [`Key::MonthInJan`].
    MonthInApr => [],
    /// May, see [`Key::MonthInJan`].
    MonthInMay => [],
    /// June, see [`Key::MonthInJan`].
    MonthInJun => [],
    /// July, see [`Key::MonthInJan`].
    MonthInJul => [],
    /// August, see [`Key::MonthInJan`].
    MonthInAug => [],
    /// September, see [`Key::MonthInJan`].
    MonthInSep => [],
    /// October, see [`Key::MonthInJan`].
    MonthInOct => [],
    /// November, see [`Key::MonthInJan`].
    MonthInNov => [],
    /// December, see [`Key::MonthInJan`].
    MonthInDec => [],
    // --- list and card, `/remove` alias ---
    /// Title of a list page with the counter.
    ListTitle => ["page", "pages"],
    /// The list has no `ok` records.
    ListEmpty => [],
    /// Count of `needs_review` records on top of the list.
    ListNeedsReview => ["count"],
    /// Button «Исправить» of the `needs_review` block.
    ListFix => [],
    /// Button "previous page".
    ListPrev => [],
    /// Button "next page".
    ListNext => [],
    /// Button back to the main menu, on every screen.
    BackToMenu => [],
    /// Date line of a card.
    CardDate => ["date"],
    /// Date line of a card without a date.
    CardNoDate => [],
    /// Label before the username of a card.
    CardUsername => [],
    /// Note line of a card.
    CardNotes => ["notes"],
    /// Mark of a `needs_review` card.
    CardNeedsReview => [],
    /// Card button "edit name".
    CardEditName => [],
    /// Card button "edit date".
    CardEditDate => [],
    /// Card button "edit year".
    CardEditYear => [],
    /// Card button "edit username".
    CardEditUsername => [],
    /// Card button "remove the year".
    CardClearYear => [],
    /// Card button "remove the username".
    CardClearUsername => [],
    /// Card button "delete".
    CardDelete => [],
    /// Card button back to the list page.
    CardBackToList => [],
    /// Deletion question.
    DeleteQuestion => ["name", "date"],
    /// Button "yes" of the deletion question.
    DeleteYes => [],
    /// Button "no" of the deletion question.
    DeleteNo => [],
    /// Notice after a deletion.
    RecordDeleted => [],
    /// Prompt for a new name.
    EditPromptName => ["name"],
    /// Prompt for a new date.
    EditPromptDate => ["name"],
    /// Prompt for a new year.
    EditPromptYear => ["name"],
    /// Prompt for a new username.
    EditPromptUsername => ["name"],
    /// Notice or first line after a successful edit.
    EditSaved => [],
    /// A date edit without a year dropped a year that does not fit.
    EditYearCleared => [],
    /// An edit value was rejected; the old value is kept.
    EditRejected => [],
    // --- settings ---
    /// Title of the settings screen.
    SettingsTitle => [],
    /// Settings screen: reminders are on.
    SettingsNotificationsOn => [],
    /// Settings screen: reminders are off or never set.
    SettingsNotificationsOff => [],
    /// Settings screen: time zone line.
    SettingsTimezoneLine => ["timezone"],
    /// Settings screen: reminder time line.
    SettingsTimeLine => ["time"],
    /// Settings screen: where 29 February goes in non-leap years.
    SettingsFeb29Line => ["date"],
    /// Settings screen: chat language line.
    SettingsLanguageLine => ["language"],
    /// Button: switch reminders on.
    SettingsButtonEnable => [],
    /// Button: switch reminders off.
    SettingsButtonDisable => [],
    /// Button: open the time zone screen.
    SettingsButtonTimezone => [],
    /// Button: open the time screen.
    SettingsButtonTime => [],
    /// Button: back to the settings screen.
    SettingsButtonBack => [],
    /// 29 February policy option: 28 February.
    SettingsFeb28 => [],
    /// 29 February policy option: 1 March.
    SettingsMar1 => [],
    /// Language option: Russian.
    SettingsLangRu => [],
    /// Language option: English.
    SettingsLangEn => [],
    /// Time zone screen: choose a button or reply with a name.
    SettingsTimezonePrompt => [],
    /// Time screen: choose an hour or reply with HH:MM.
    SettingsTimePrompt => [],
    /// Rejected time zone input, with an example.
    SettingsTimezoneInvalid => [],
    /// Rejected time input, with an example.
    SettingsTimeInvalid => [],
    /// Notice after a settings change.
    SettingsSaved => [],
    /// Reminders were switched on, explicitly or by the first added record.
    SettingsEnabledNotice => ["time", "timezone"],
    /// Reminders were switched off explicitly (button, /disable).
    SettingsDisabledNotice => [],
    /// Popular time zone button: Europe/Moscow.
    TzMoscow => [],
    /// Popular time zone button: Europe/Kyiv.
    TzKyiv => [],
    /// Popular time zone button: Europe/Minsk.
    TzMinsk => [],
    /// Popular time zone button: Asia/Almaty.
    TzAlmaty => [],
    /// Popular time zone button: Asia/Tashkent.
    TzTashkent => [],
    /// Popular time zone button: Asia/Yekaterinburg.
    TzYekaterinburg => [],
    /// Popular time zone button: Asia/Novosibirsk.
    TzNovosibirsk => [],
    /// Popular time zone button: Asia/Vladivostok.
    TzVladivostok => [],
    /// Popular time zone button: Europe/Berlin.
    TzBerlin => [],
    /// Popular time zone button: Europe/London.
    TzLondon => [],
    /// Popular time zone button: UTC.
    TzUtc => [],
    // --- import and export of files ---
    /// Title of the import/export screen.
    IoTitle => [],
    /// Description of the import/export screen with the row and size limits.
    IoDescription => ["rows", "kib"],
    /// Button "Import from file".
    IoImportButton => [],
    /// Button "Template".
    IoTemplateButton => [],
    /// Button "Export JSON".
    IoExportJsonButton => [],
    /// Button "Export CSV".
    IoExportCsvButton => [],
    /// `/export`: choose the file format.
    ExportChoose => [],
    /// Alert or reply: the chat has no records to export.
    ExportEmpty => [],
    /// Prompt of the import dialog.
    ImportPrompt => ["kib"],
    /// Something other than a file in the import dialog.
    ImportWaitingFile => [],
    /// Explanation sent with the template file.
    ImportTemplateHint => [],
    /// The file is larger than the limit.
    ImportFileTooLarge => ["kib"],
    /// The file is neither JSON nor CSV.
    ImportBadFormat => [],
    /// The file is not in UTF-8.
    ImportNotUtf8 => [],
    /// JSON syntax error with its position.
    ImportJsonSyntax => ["line", "column"],
    /// Unknown field of a JSON v2 file with its path.
    ImportJsonUnknownField => ["path"],
    /// A required JSON field is missing.
    ImportJsonMissingField => ["path"],
    /// A JSON value has a wrong type or is not supported.
    ImportJsonInvalidValue => ["path"],
    /// The CSV header lacks the required columns.
    ImportCsvHeader => [],
    /// Unknown CSV column.
    ImportCsvUnknownColumn => ["column"],
    /// A CSV column appears twice.
    ImportCsvDuplicateColumn => ["column"],
    /// CSV syntax error at a line.
    ImportCsvSyntax => ["line"],
    /// The file has more rows than allowed.
    ImportTooManyRows => ["max"],
    /// Counts of the import preview.
    ImportPreview => ["added", "duplicates", "rejected"],
    /// Unknown fields of a v1 JSON file that were ignored.
    ImportIgnoredFields => ["fields"],
    /// Header of the rejection reasons in the preview.
    ImportReasonsHeader => ["count"],
    /// A rejected CSV row: line and reason.
    ImportRejectLine => ["line", "reason"],
    /// A rejected JSON record: number and reason.
    ImportRejectRecord => ["number", "reason"],
    /// Rejection reason: no name.
    ImportReasonNameEmpty => [],
    /// Rejection reason: the name is longer than 64 characters.
    ImportReasonNameTooLong => [],
    /// Rejection reason: forbidden characters or a link in the name.
    ImportReasonNameChars => [],
    /// Rejection reason: no date.
    ImportReasonDateEmpty => [],
    /// Rejection reason: the date is invalid.
    ImportReasonDateInvalid => ["date"],
    /// Rejection reason: the year is invalid.
    ImportReasonYearInvalid => ["year"],
    /// Rejection reason: the username is invalid.
    ImportReasonUsername => [],
    /// Rejection reason: the note is invalid.
    ImportReasonNote => [],
    /// Rejection reason: another number of CSV cells than in the header.
    ImportReasonColumns => [],
    /// The file has no importable rows.
    ImportNothing => [],
    /// The import does not fit the chat quota; nothing is added.
    ImportQuotaExceeded => ["current", "incoming", "limit"],
    /// Button "Import N" of the preview.
    ImportConfirmButton => ["count"],
    /// The import is saved.
    ImportDone => ["count"],
    /// Import rate limit of the chat.
    ImportRateLimited => ["seconds"],
    /// `/forget` confirmation: what is deleted and how long backups keep it.
    ForgetPrompt => ["count"],
    /// `/forget` button: export CSV before deleting.
    ForgetButtonExportCsv => [],
    /// `/forget` button: export JSON before deleting.
    ForgetButtonExportJson => [],
    /// `/forget` button: confirm the deletion.
    ForgetButtonConfirm => [],
    /// `/forget` done: all data of the chat deleted.
    ForgetDone => [],
    /// `/forget` in a chat without stored data.
    ForgetNothing => [],
    /// Age in a reminder line, plural "one".
    ReminderAgeOne => ["age"],
    /// Age in a reminder line, plural "few".
    ReminderAgeFew => ["age"],
    /// Age in a reminder line, plural "many".
    ReminderAgeMany => ["age"],
    /// Settings line: when reminders come.
    SettingsOffsetsLine => ["offsets"],
    /// Offset 0 in the settings line.
    OffsetDay0 => [],
    /// Offset 1 in the settings line.
    OffsetDay1 => [],
    /// Offset 3 in the settings line.
    OffsetDay3 => [],
    /// Offset 7 in the settings line.
    OffsetDay7 => [],
    /// Toggle button of offset 0.
    OffsetButton0 => [],
    /// Toggle button of offset 1.
    OffsetButton1 => [],
    /// Toggle button of offset 3.
    OffsetButton3 => [],
    /// Toggle button of offset 7.
    OffsetButton7 => [],
    /// Alert: the last offset cannot be switched off.
    SettingsOffsetLast => [],
    /// Settings line: the standard greeting is used.
    SettingsTemplateStandard => [],
    /// Settings line: the chat's own greeting is used.
    SettingsTemplateCustom => [],
    /// Settings button: the greeting template screen.
    SettingsButtonTemplate => [],
    /// Title of the template screen.
    TemplateTitle => [],
    /// Template screen: the standard text is used.
    TemplateCurrentStandard => [],
    /// Template screen: header of the chat's own text.
    TemplateCurrentCustom => [],
    /// Template screen: header of the preview.
    TemplatePreviewHeader => [],
    /// Template screen: how to send a new text; arguments are placeholder tokens.
    TemplateHelp => ["names", "name", "username", "age"],
    /// Template screen: reset to the standard text.
    TemplateButtonReset => [],
    /// The new template was saved.
    TemplateSaved => [],
    /// The template was reset.
    TemplateResetDone => [],
    /// Template input is empty.
    TemplateErrEmpty => [],
    /// Template input is too long.
    TemplateErrTooLong => ["max"],
    /// Template input has control or invisible characters.
    TemplateErrForbiddenChar => [],
    /// Template input has an unknown placeholder; the arguments are the tokens.
    TemplateErrUnknownPlaceholder => ["names", "name", "username", "age"],
    /// Template input has too many placeholders.
    TemplateErrTooManyPlaceholders => ["max"],
    /// Template input has `{names}` more than once; the argument is the token.
    TemplateErrRepeatedNames => ["names"],
    /// Template input mixes `{names}` with per-person placeholders.
    TemplateErrNamesInPerPerson => ["names", "name", "username", "age"],
    /// Synthetic name of the template preview.
    TemplateSampleName => [],
    /// Second synthetic name of the template preview.
    TemplateSampleSecondName => [],
    /// Title of the upcoming birthdays.
    UpcomingTitle => [],
    /// Upcoming birthdays: no records.
    UpcomingEmpty => [],
    /// Upcoming: the birthday is today.
    UpcomingToday => [],
    /// Upcoming: the birthday is tomorrow.
    UpcomingTomorrow => [],
    /// Upcoming: in N days, plural "one".
    UpcomingInDaysOne => ["days"],
    /// Upcoming: in N days, plural "few".
    UpcomingInDaysFew => ["days"],
    /// Upcoming: in N days, plural "many".
    UpcomingInDaysMany => ["days"],
    /// Upcoming: refresh button.
    UpcomingRefresh => [],
    /// /find without a query.
    FindUsage => [],
    /// Search results title.
    FindTitle => ["query"],
    /// Search found nothing.
    FindNothing => [],
    /// Search: only the first results are shown.
    FindMore => ["count"],
    /// Greeting when the bot is added to a group.
    OnboardingText => [],
    // --- other texts ---
    /// `/forget` hint shown only when the export buttons are offered.
    ForgetPromptExportHint => [],
    /// Name of the first example row of the import template.
    ImportTemplateSampleName1 => [],
    /// Name of the second example row of the import template.
    ImportTemplateSampleName2 => [],
    /// Time zone screen button «Другая…»: free input of a zone.
    TzOther => [],
    /// Prompt after «Другая…»: reply with an IANA name or `UTC±N[:MM]`.
    SettingsTimezoneOtherPrompt => [],
}

/// Raw template of `key` in `lang`, placeholders not substituted.
#[must_use]
pub fn template(lang: Lang, key: Key) -> &'static str {
    match lang {
        Lang::Ru => ru::text(key),
        Lang::En => en::text(key),
    }
}

/// Text of `key` in `lang` with placeholders replaced by `args` (name, value).
///
/// Never fails: a missing argument leaves its placeholder as is, unused arguments are ignored.
/// The result is plain text, not markup.
#[must_use]
pub fn t(lang: Lang, key: Key, args: &[(&str, &str)]) -> String {
    substitute(template(lang, key), args)
}

/// Single-pass `{name}` substitution used by [`t`].
fn substitute(template: &str, args: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        let (before, from_brace) = rest.split_at(open);
        out.push_str(before);
        let after_brace = from_brace.get(1..).unwrap_or_default();
        match placeholder_name(after_brace) {
            Some(name) => {
                match args.iter().find(|(arg, _)| *arg == name) {
                    Some((_, value)) => out.push_str(value),
                    None => {
                        out.push('{');
                        out.push_str(name);
                        out.push('}');
                    }
                }
                rest = after_brace.get(name.len() + 1..).unwrap_or_default();
            }
            None => {
                out.push('{');
                rest = after_brace;
            }
        }
    }
    out.push_str(rest);
    out
}

/// `name` if `s` starts with a valid `name}`.
fn placeholder_name(s: &str) -> Option<&str> {
    let close = s.find('}')?;
    let name = s.get(..close)?;
    is_placeholder_name(name).then_some(name)
}

/// Placeholder names are non-empty ASCII `[a-z0-9_]+`.
fn is_placeholder_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fmt::Write as _;

    use super::*;

    /// Set of placeholder names used by a template.
    fn placeholders_in(template: &str) -> BTreeSet<&str> {
        let mut found = BTreeSet::new();
        let mut rest = template;
        while let Some(open) = rest.find('{') {
            let after = &rest[open + 1..];
            if let Some(name) = placeholder_name(after) {
                found.insert(name);
                rest = &after[name.len() + 1..];
            } else {
                rest = after;
            }
        }
        found
    }

    /// Exhaustive match: fails to compile if a variant is added outside `keys!`.
    fn declared_index(key: Key) -> usize {
        match key {
            Key::StartGreeting => 0,
            Key::InternalError => 1,
            Key::AccessDenied => 2,
            Key::RateLimited => 3,
            Key::UnknownInputPrivate => 4,
            Key::ButtonExpired => 5,
            Key::DialogCancelled => 6,
            Key::NothingToCancel => 7,
            Key::DialogExpired => 8,
            Key::PermissionCheckFailed => 9,
            Key::ReminderToday => 10,
            Key::ReminderYesterday => 11,
            Key::ReminderPast => 12,
            Key::ReminderTomorrow => 13,
            Key::ReminderInDaysOne => 14,
            Key::ReminderInDaysFew => 15,
            Key::ReminderInDaysMany => 16,
            Key::ReminderFooter => 17,
            Key::MenuTitle => 18,
            Key::MenuAdd => 19,
            Key::MenuList => 20,
            Key::MenuUpcoming => 21,
            Key::MenuSettings => 22,
            Key::MenuImportExport => 23,
            Key::StartMemberHelp => 24,
            Key::MenuMemberHint => 25,
            Key::RecordNotFound => 26,
            Key::CmdStart => 27,
            Key::CmdHelp => 28,
            Key::CmdMenu => 29,
            Key::CmdAdd => 30,
            Key::CmdList => 31,
            Key::CmdUpcoming => 32,
            Key::CmdFind => 33,
            Key::CmdSettings => 34,
            Key::CmdImport => 35,
            Key::CmdExport => 36,
            Key::CmdCancel => 37,
            Key::CmdForget => 38,
            Key::CmdStatus => 39,
            Key::CmdBackup => 40,
            Key::HelpIntroPrivate => 41,
            Key::HelpIntroGroupAdmin => 42,
            Key::HelpIntroGroupMember => 43,
            Key::HelpCommandsHeader => 44,
            Key::HelpDataManager => 45,
            Key::HelpDataMember => 46,
            Key::AliasHint => 47,
            Key::AliasRemoveHint => 48,
            Key::CheckControlPrivate => 49,
            Key::CheckControlAdmin => 50,
            Key::CheckControlMember => 51,
            Key::AddPromptName => 52,
            Key::AddPromptDate => 53,
            Key::AddPromptYear => 54,
            Key::AddPromptUsername => 55,
            Key::AddReplyHint => 56,
            Key::AddInputNotText => 57,
            Key::AddConfirmTitle => 58,
            Key::AddDuplicateTitle => 59,
            Key::AddSaved => 60,
            Key::AddButtonSave => 61,
            Key::AddButtonEdit => 62,
            Key::ButtonCancel => 63,
            Key::AddButtonSkip => 64,
            Key::AddButtonDuplicate => 65,
            Key::AddLimitReached => 66,
            Key::InputEmpty => 67,
            Key::InputTooLong => 68,
            Key::InputMissingSeparator => 69,
            Key::InputTooManyFields => 70,
            Key::NameEmpty => 71,
            Key::NameTooLong => 72,
            Key::NameLineBreak => 73,
            Key::NameControlChar => 74,
            Key::NameForbiddenChar => 75,
            Key::NameUrl => 76,
            Key::NameCharset => 77,
            Key::NameTooComplex => 78,
            Key::DateEmpty => 79,
            Key::DateNonAsciiDigit => 80,
            Key::DateBadFormat => 81,
            Key::DateMonthOutOfRange => 82,
            Key::DateDayOutOfRange => 83,
            Key::DateYearTooEarly => 84,
            Key::DateYearInFuture => 85,
            Key::DateNotLeapYear => 86,
            Key::UsernameEmpty => 87,
            Key::UsernameCharset => 88,
            Key::UsernameTooShort => 89,
            Key::UsernameTooLong => 90,
            Key::MonthInJan => 91,
            Key::MonthInFeb => 92,
            Key::MonthInMar => 93,
            Key::MonthInApr => 94,
            Key::MonthInMay => 95,
            Key::MonthInJun => 96,
            Key::MonthInJul => 97,
            Key::MonthInAug => 98,
            Key::MonthInSep => 99,
            Key::MonthInOct => 100,
            Key::MonthInNov => 101,
            Key::MonthInDec => 102,
            Key::ListTitle => 103,
            Key::ListEmpty => 104,
            Key::ListNeedsReview => 105,
            Key::ListFix => 106,
            Key::ListPrev => 107,
            Key::ListNext => 108,
            Key::BackToMenu => 109,
            Key::CardDate => 110,
            Key::CardNoDate => 111,
            Key::CardUsername => 112,
            Key::CardNotes => 113,
            Key::CardNeedsReview => 114,
            Key::CardEditName => 115,
            Key::CardEditDate => 116,
            Key::CardEditYear => 117,
            Key::CardEditUsername => 118,
            Key::CardClearYear => 119,
            Key::CardClearUsername => 120,
            Key::CardDelete => 121,
            Key::CardBackToList => 122,
            Key::DeleteQuestion => 123,
            Key::DeleteYes => 124,
            Key::DeleteNo => 125,
            Key::RecordDeleted => 126,
            Key::EditPromptName => 127,
            Key::EditPromptDate => 128,
            Key::EditPromptYear => 129,
            Key::EditPromptUsername => 130,
            Key::EditSaved => 131,
            Key::EditYearCleared => 132,
            Key::EditRejected => 133,
            Key::SettingsTitle => 134,
            Key::SettingsNotificationsOn => 135,
            Key::SettingsNotificationsOff => 136,
            Key::SettingsTimezoneLine => 137,
            Key::SettingsTimeLine => 138,
            Key::SettingsFeb29Line => 139,
            Key::SettingsLanguageLine => 140,
            Key::SettingsButtonEnable => 141,
            Key::SettingsButtonDisable => 142,
            Key::SettingsButtonTimezone => 143,
            Key::SettingsButtonTime => 144,
            Key::SettingsButtonBack => 145,
            Key::SettingsFeb28 => 146,
            Key::SettingsMar1 => 147,
            Key::SettingsLangRu => 148,
            Key::SettingsLangEn => 149,
            Key::SettingsTimezonePrompt => 150,
            Key::SettingsTimePrompt => 151,
            Key::SettingsTimezoneInvalid => 152,
            Key::SettingsTimeInvalid => 153,
            Key::SettingsSaved => 154,
            Key::SettingsEnabledNotice => 155,
            Key::SettingsDisabledNotice => 156,
            Key::TzMoscow => 157,
            Key::TzKyiv => 158,
            Key::TzMinsk => 159,
            Key::TzAlmaty => 160,
            Key::TzTashkent => 161,
            Key::TzYekaterinburg => 162,
            Key::TzNovosibirsk => 163,
            Key::TzVladivostok => 164,
            Key::TzBerlin => 165,
            Key::TzLondon => 166,
            Key::TzUtc => 167,
            Key::IoTitle => 168,
            Key::IoDescription => 169,
            Key::IoImportButton => 170,
            Key::IoTemplateButton => 171,
            Key::IoExportJsonButton => 172,
            Key::IoExportCsvButton => 173,
            Key::ExportChoose => 174,
            Key::ExportEmpty => 175,
            Key::ImportPrompt => 176,
            Key::ImportWaitingFile => 177,
            Key::ImportTemplateHint => 178,
            Key::ImportFileTooLarge => 179,
            Key::ImportBadFormat => 180,
            Key::ImportNotUtf8 => 181,
            Key::ImportJsonSyntax => 182,
            Key::ImportJsonUnknownField => 183,
            Key::ImportJsonMissingField => 184,
            Key::ImportJsonInvalidValue => 185,
            Key::ImportCsvHeader => 186,
            Key::ImportCsvUnknownColumn => 187,
            Key::ImportCsvDuplicateColumn => 188,
            Key::ImportCsvSyntax => 189,
            Key::ImportTooManyRows => 190,
            Key::ImportPreview => 191,
            Key::ImportIgnoredFields => 192,
            Key::ImportReasonsHeader => 193,
            Key::ImportRejectLine => 194,
            Key::ImportRejectRecord => 195,
            Key::ImportReasonNameEmpty => 196,
            Key::ImportReasonNameTooLong => 197,
            Key::ImportReasonNameChars => 198,
            Key::ImportReasonDateEmpty => 199,
            Key::ImportReasonDateInvalid => 200,
            Key::ImportReasonYearInvalid => 201,
            Key::ImportReasonUsername => 202,
            Key::ImportReasonNote => 203,
            Key::ImportReasonColumns => 204,
            Key::ImportNothing => 205,
            Key::ImportQuotaExceeded => 206,
            Key::ImportConfirmButton => 207,
            Key::ImportDone => 208,
            Key::ImportRateLimited => 209,
            Key::ForgetPrompt => 210,
            Key::ForgetButtonExportCsv => 211,
            Key::ForgetButtonExportJson => 212,
            Key::ForgetButtonConfirm => 213,
            Key::ForgetDone => 214,
            Key::ForgetNothing => 215,
            Key::ReminderAgeOne => 216,
            Key::ReminderAgeFew => 217,
            Key::ReminderAgeMany => 218,
            Key::SettingsOffsetsLine => 219,
            Key::OffsetDay0 => 220,
            Key::OffsetDay1 => 221,
            Key::OffsetDay3 => 222,
            Key::OffsetDay7 => 223,
            Key::OffsetButton0 => 224,
            Key::OffsetButton1 => 225,
            Key::OffsetButton3 => 226,
            Key::OffsetButton7 => 227,
            Key::SettingsOffsetLast => 228,
            Key::SettingsTemplateStandard => 229,
            Key::SettingsTemplateCustom => 230,
            Key::SettingsButtonTemplate => 231,
            Key::TemplateTitle => 232,
            Key::TemplateCurrentStandard => 233,
            Key::TemplateCurrentCustom => 234,
            Key::TemplatePreviewHeader => 235,
            Key::TemplateHelp => 236,
            Key::TemplateButtonReset => 237,
            Key::TemplateSaved => 238,
            Key::TemplateResetDone => 239,
            Key::TemplateErrEmpty => 240,
            Key::TemplateErrTooLong => 241,
            Key::TemplateErrForbiddenChar => 242,
            Key::TemplateErrUnknownPlaceholder => 243,
            Key::TemplateErrTooManyPlaceholders => 244,
            Key::TemplateErrRepeatedNames => 245,
            Key::TemplateErrNamesInPerPerson => 246,
            Key::TemplateSampleName => 247,
            Key::TemplateSampleSecondName => 248,
            Key::UpcomingTitle => 249,
            Key::UpcomingEmpty => 250,
            Key::UpcomingToday => 251,
            Key::UpcomingTomorrow => 252,
            Key::UpcomingInDaysOne => 253,
            Key::UpcomingInDaysFew => 254,
            Key::UpcomingInDaysMany => 255,
            Key::UpcomingRefresh => 256,
            Key::FindUsage => 257,
            Key::FindTitle => 258,
            Key::FindNothing => 259,
            Key::FindMore => 260,
            Key::OnboardingText => 261,
            Key::ForgetPromptExportHint => 262,
            Key::ImportTemplateSampleName1 => 263,
            Key::ImportTemplateSampleName2 => 264,
            Key::TzOther => 265,
            Key::SettingsTimezoneOtherPrompt => 266,
        }
    }

    #[test]
    fn all_lists_every_key_once() {
        let unique: BTreeSet<usize> = Key::ALL.iter().map(|k| declared_index(*k)).collect();
        assert_eq!(unique.len(), Key::ALL.len());
        for (i, key) in Key::ALL.iter().enumerate() {
            assert_eq!(declared_index(*key), i, "{key:?} out of order in Key::ALL");
        }
    }

    #[test]
    fn catalog_complete_for_every_lang() {
        for lang in Lang::ALL {
            for key in Key::ALL {
                let text = template(lang, *key);
                assert!(
                    !text.trim().is_empty(),
                    "{key:?} has empty {lang} translation"
                );
                assert_eq!(text, text.trim(), "{key:?}/{lang} has edge whitespace");
            }
        }
    }

    #[test]
    fn placeholders_match_declaration_in_every_lang() {
        for key in Key::ALL {
            let declared: BTreeSet<&str> = key.placeholders().iter().copied().collect();
            assert_eq!(
                declared.len(),
                key.placeholders().len(),
                "{key:?} declares a placeholder twice"
            );
            for name in &declared {
                assert!(is_placeholder_name(name), "{key:?}: bad name {name:?}");
            }
            for lang in Lang::ALL {
                assert_eq!(
                    placeholders_in(template(lang, *key)),
                    declared,
                    "{key:?}/{lang} placeholders differ from Key::placeholders"
                );
            }
        }
    }

    #[test]
    fn ru_and_en_differ_and_use_their_script() {
        let has_cyrillic = |s: &str| s.chars().any(|c| ('\u{0400}'..='\u{04FF}').contains(&c));
        for key in Key::ALL {
            let ru = template(Lang::Ru, *key);
            let en = template(Lang::En, *key);
            assert_ne!(ru, en, "{key:?}: ru and en are identical");
            assert!(has_cyrillic(ru), "{key:?}: ru text has no Cyrillic");
            assert!(!has_cyrillic(en), "{key:?}: en text contains Cyrillic");
        }
    }

    #[test]
    fn catalog_is_plain_text_without_html_specials() {
        for lang in Lang::ALL {
            for key in Key::ALL {
                let text = template(lang, *key);
                assert!(
                    !text.contains(['<', '>', '&']),
                    "{key:?}/{lang} contains an HTML special character"
                );
                assert!(
                    !text.chars().any(|c| c.is_control() && c != '\n'),
                    "{key:?}/{lang} contains a control character"
                );
            }
        }
    }

    #[test]
    fn t_substitutes_declared_placeholder() {
        let ru = t(Lang::Ru, Key::RateLimited, &[("seconds", "30")]);
        let en = t(Lang::En, Key::RateLimited, &[("seconds", "30")]);
        assert!(ru.contains("30") && !ru.contains("{seconds}"), "{ru}");
        assert!(en.contains("30") && !en.contains("{seconds}"), "{en}");
    }

    #[test]
    fn t_without_placeholders_returns_template() {
        for lang in Lang::ALL {
            assert_eq!(
                t(lang, Key::StartGreeting, &[]),
                template(lang, Key::StartGreeting)
            );
        }
    }

    #[test]
    fn t_does_not_expand_placeholders_inside_values() {
        let out = substitute("a {x} b {y}", &[("x", "{y}"), ("y", "Y")]);
        assert_eq!(out, "a {y} b Y");
    }

    #[test]
    fn t_inserts_values_verbatim() {
        // Escaping is the Telegram builder's job; t() must not alter user data.
        let value = "<b>&\"'_*[]()~`#+-=|{}.!";
        let out = substitute("x={v}", &[("v", value)]);
        assert_eq!(out, format!("x={value}"));
    }

    #[test]
    fn t_missing_and_extra_args_do_not_fail() {
        assert_eq!(substitute("a {x} b", &[]), "a {x} b");
        assert_eq!(substitute("a b", &[("x", "1")]), "a b");
        let out = t(Lang::En, Key::InternalError, &[]);
        assert!(out.contains("{incident_id}"), "{out}");
    }

    #[test]
    fn substitute_handles_malformed_braces() {
        assert_eq!(substitute("{", &[]), "{");
        assert_eq!(substitute("}", &[]), "}");
        assert_eq!(substitute("{}", &[("", "v")]), "{}");
        assert_eq!(substitute("{{x}}", &[("x", "1")]), "{1}");
        assert_eq!(substitute("{X}", &[("X", "1")]), "{X}");
        assert_eq!(substitute("{a b}", &[]), "{a b}");
        assert_eq!(substitute("ё{x}ж{", &[("x", "й")]), "ёйж{");
        assert_eq!(substitute("{x", &[("x", "1")]), "{x");
    }

    #[test]
    fn language_code_ru_prefix_maps_to_ru() {
        for code in ["ru", "RU", "ru-RU", "ru_RU", " ru "] {
            assert_eq!(Lang::from_language_code(code), Some(Lang::Ru), "{code}");
        }
    }

    #[test]
    fn other_language_code_maps_to_en() {
        for code in ["en", "en-US", "de", "uk", "be", "r", "ür"] {
            assert_eq!(Lang::from_language_code(code), Some(Lang::En), "{code}");
        }
    }

    #[test]
    fn blank_language_code_gives_none() {
        assert_eq!(Lang::from_language_code(""), None);
        assert_eq!(Lang::from_language_code("   "), None);
    }

    #[test]
    fn group_lang_ru_wins_over_user_en() {
        assert_eq!(
            Lang::resolve(Some(Lang::Ru), Some("en"), Lang::En),
            Lang::Ru
        );
        assert_eq!(
            Lang::resolve(Some(Lang::En), Some("ru"), Lang::Ru),
            Lang::En
        );
    }

    #[test]
    fn without_chat_row_uses_user_language_code() {
        assert_eq!(Lang::resolve(None, Some("en-GB"), Lang::Ru), Lang::En);
        assert_eq!(Lang::resolve(None, Some("ru"), Lang::En), Lang::Ru);
    }

    #[test]
    fn without_any_info_uses_config_default() {
        assert_eq!(Lang::resolve(None, None, Lang::Ru), Lang::Ru);
        assert_eq!(Lang::resolve(None, Some(""), Lang::Ru), Lang::Ru);
        assert_eq!(Lang::resolve(None, None, Lang::En), Lang::En);
        assert_eq!(Lang::resolve(None, Some("  "), Lang::En), Lang::En);
        assert_eq!(Lang::default(), Lang::Ru);
    }

    #[test]
    fn lang_code_roundtrip() {
        for lang in Lang::ALL {
            assert_eq!(lang.code().parse::<Lang>(), Ok(lang));
            assert_eq!(lang.to_string(), lang.code());
        }
    }

    #[test]
    fn lang_parse_is_strict() {
        for bad in ["", "RU", "ru-RU", "de", " en"] {
            assert_eq!(bad.parse::<Lang>(), Err(ParseLangError), "{bad:?}");
        }
    }

    #[test]
    fn lang_serde_uses_stored_codes() {
        assert_eq!(serde_json::to_string(&Lang::Ru).unwrap(), "\"ru\"");
        assert_eq!(serde_json::from_str::<Lang>("\"en\"").unwrap(), Lang::En);
        assert!(serde_json::from_str::<Lang>("\"de\"").is_err());
    }

    // --- catalog consistency -------------------------------------------------

    /// `template` with every `{placeholder}` removed, for word checks.
    fn without_placeholders(template: &str) -> String {
        let mut out = String::new();
        let mut rest = template;
        while let Some(open) = rest.find('{') {
            out.push_str(&rest[..open]);
            let after = &rest[open + 1..];
            match placeholder_name(after) {
                Some(name) => rest = &after[name.len() + 1..],
                None => {
                    out.push('{');
                    rest = after;
                }
            }
        }
        out.push_str(rest);
        out
    }

    #[test]
    fn typography_is_consistent() {
        for lang in Lang::ALL {
            for key in Key::ALL {
                let text = template(lang, *key);
                let at = format!("{key:?}/{lang}: {text:?}");
                assert!(!text.contains("  "), "double space in {at}");
                assert!(
                    !text.contains(" \n") && !text.contains("\n "),
                    "space at a line edge in {at}"
                );
                // A following letter is allowed: ` .json` is a file extension.
                for mark in [" .", " ,", " :", " ;", " !", " ?", " )"] {
                    let misplaced = text.match_indices(mark).any(|(i, m)| {
                        !text[i + m.len()..]
                            .chars()
                            .next()
                            .is_some_and(char::is_alphanumeric)
                    });
                    assert!(!misplaced, "{mark:?} in {at}");
                }
                assert!(!text.contains("( "), "space after ( in {at}");
                assert!(!text.contains("..."), "three dots instead of … in {at}");
                assert!(!text.contains(" - "), "hyphen instead of a dash in {at}");
                assert!(!text.contains('"'), "straight double quote in {at}");
                assert!(!text.contains("⬅️"), "use ← for back buttons in {at}");
                match lang {
                    Lang::Ru => assert!(!text.contains(['“', '”']), "ru uses «» in {at}"),
                    Lang::En => assert!(!text.contains(['«', '»']), "en uses “” in {at}"),
                }
            }
        }
    }

    #[test]
    fn v1_typos_and_mixed_terms_are_not_carried_over() {
        // Known misspellings and replaced terms.
        let ru_banned = [
            "обнолв",
            "отлюча",
            "дней рождений",
            "день рождение",
            "днях рождениях",
            "днем рождения",
            "таймзон",
            "отменить: /cancel",
        ];
        let en_banned = ["timezone", "remind this chat about", "recognise"];
        for key in Key::ALL {
            let ru = without_placeholders(template(Lang::Ru, *key)).to_lowercase();
            for word in ru_banned {
                assert!(!ru.contains(word), "{key:?}/ru contains {word:?}: {ru}");
            }
            let en = without_placeholders(template(Lang::En, *key)).to_lowercase();
            for word in en_banned {
                assert!(!en.contains(word), "{key:?}/en contains {word:?}: {en}");
            }
        }
    }

    #[test]
    fn back_and_cancel_buttons_share_one_style() {
        for lang in Lang::ALL {
            for key in [
                Key::BackToMenu,
                Key::SettingsButtonBack,
                Key::CardBackToList,
            ] {
                assert!(template(lang, key).starts_with("← "), "{key:?}/{lang}");
            }
            assert!(template(lang, Key::ButtonCancel).starts_with("✖️ "));
        }
    }

    /// Rust sources under `dir` (recursively), as (path, content).
    fn sources(dir: &std::path::Path) -> Vec<(String, String)> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(path) = stack.pop() {
            for entry in std::fs::read_dir(&path).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    let content = std::fs::read_to_string(&path).unwrap();
                    out.push((path.display().to_string(), content));
                }
            }
        }
        out.sort();
        out
    }

    fn src_dir() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
    }

    /// The non-test code of one Rust source, as produced by [`scan`].
    #[derive(Debug, Default)]
    struct Scanned {
        /// Code without comments and test items; each literal is replaced by `"#N"`
        /// (its index in `literals`) so brackets inside literals do not confuse matching.
        code: String,
        /// String literal contents (escape sequences dropped, raw literals verbatim).
        literals: Vec<String>,
    }

    fn starts_with_at(chars: &[char], at: usize, pattern: &str) -> bool {
        let mut i = at;
        for p in pattern.chars() {
            if chars.get(i) != Some(&p) {
                return false;
            }
            i += 1;
        }
        true
    }

    /// Splits a Rust source into code and string literals, skipping comments, char
    /// literals and each `#[cfg(test)]` item (only up to its matching `}` or `;`).
    fn scan(content: &str) -> Scanned {
        const CFG_TEST: &str = "#[cfg(test)]";
        let chars: Vec<char> = content.chars().collect();
        let mut out = Scanned::default();
        let mut i = 0;
        let mut braces = 0_usize;
        let mut groups = 0_usize;
        // Skipping a test item: (brace depth of the attribute, body opened).
        let mut skip: Option<(usize, bool)> = None;
        let is_ident = |c: char| c.is_alphanumeric() || c == '_';
        while i < chars.len() {
            let c = chars[i];
            let next = chars.get(i + 1).copied();
            if c == '/' && next == Some('/') {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            if c == '/' && next == Some('*') {
                let mut depth = 0_usize;
                while i < chars.len() {
                    if starts_with_at(&chars, i, "/*") {
                        depth += 1;
                        i += 2;
                    } else if starts_with_at(&chars, i, "*/") {
                        depth -= 1;
                        i += 2;
                        if depth == 0 {
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
                continue;
            }
            if skip.is_none() && starts_with_at(&chars, i, CFG_TEST) {
                skip = Some((braces, false));
                i += CFG_TEST.chars().count();
                continue;
            }
            let prev_ident = i > 0 && is_ident(chars[i - 1]);
            // A raw literal: r"…", r#"…"#, br"…".
            let raw_start = match (c, next) {
                ('r', _) if !prev_ident => Some(i + 1),
                ('b', Some('r')) if !prev_ident => Some(i + 2),
                _ => None,
            };
            if let Some(start) = raw_start {
                let hashes = chars[start..].iter().take_while(|&&h| h == '#').count();
                if chars.get(start + hashes) == Some(&'"') {
                    let closing: String = std::iter::once('"')
                        .chain("#".repeat(hashes).chars())
                        .collect();
                    let body = start + hashes + 1;
                    let mut end = body;
                    while end < chars.len() && !starts_with_at(&chars, end, &closing) {
                        end += 1;
                    }
                    let literal: String = chars[body..end.min(chars.len())].iter().collect();
                    if skip.is_none() {
                        let _ = write!(out.code, "\"#{}\"", out.literals.len());
                        out.literals.push(literal);
                    }
                    i = end + closing.chars().count();
                    continue;
                }
            }
            if c == '"' {
                let mut literal = String::new();
                i += 1;
                while i < chars.len() {
                    match chars[i] {
                        '\\' => i += 2,
                        '"' => {
                            i += 1;
                            break;
                        }
                        other => {
                            literal.push(other);
                            i += 1;
                        }
                    }
                }
                if skip.is_none() {
                    let _ = write!(out.code, "\"#{}\"", out.literals.len());
                    out.literals.push(literal);
                }
                continue;
            }
            // A char literal ('x', '\n', '\''), not a lifetime ('a).
            if c == '\'' {
                if next == Some('\\') {
                    let mut end = i + 3;
                    while end < chars.len() && chars[end] != '\'' {
                        end += 1;
                    }
                    i = end + 1;
                    continue;
                }
                if chars.get(i + 2) == Some(&'\'') {
                    i += 3;
                    continue;
                }
            }
            let mut ends_skip = false;
            match c {
                '{' => {
                    if let Some((depth, false)) = skip {
                        if braces == depth && groups == 0 {
                            skip = Some((depth, true));
                        }
                    }
                    braces += 1;
                }
                '}' => {
                    braces = braces.saturating_sub(1);
                    if let Some((depth, true)) = skip {
                        ends_skip = braces == depth;
                    }
                }
                '(' | '[' => groups += 1,
                ')' | ']' => groups = groups.saturating_sub(1),
                ';' => {
                    if let Some((depth, false)) = skip {
                        ends_skip = braces == depth && groups == 0;
                    }
                }
                _ => {}
            }
            if ends_skip {
                skip = None;
            } else if skip.is_none() {
                out.code.push(c);
            }
            i += 1;
        }
        out
    }

    /// Scanned non-test code under `src/<dir>`; the fake Telegram client is skipped.
    fn scanned_sources(dirs: &[&str]) -> Vec<(String, Scanned)> {
        dirs.iter()
            .flat_map(|dir| sources(&src_dir().join(dir)))
            .filter(|(path, _)| !path.ends_with("/telegram/fake.rs"))
            .map(|(path, content)| (path, scan(&content)))
            .collect()
    }

    #[test]
    fn every_key_is_used_outside_the_catalog() {
        // A key mentioned only in a test or a comment is dead.
        let code: String = sources(&src_dir())
            .into_iter()
            .filter(|(path, _)| !path.contains("/src/i18n/"))
            .map(|(_, content)| scan(&content).code)
            .collect();
        let unused: Vec<String> = Key::ALL
            .iter()
            .map(|key| format!("{key:?}"))
            .filter(|name| {
                let used = code.match_indices(&format!("Key::{name}")).any(|(at, m)| {
                    // `Key::ListPrev` must not count as a use of `Key::List`.
                    !code[at + m.len()..]
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_alphanumeric() || c == '_')
                });
                !used
            })
            .collect();
        assert!(unused.is_empty(), "keys without a use: {unused:?}");
    }

    /// Directories whose non-test code must not contain user-facing text.
    const SCANNED_DIRS: [&str; 4] = ["handlers", "schedule", "telegram", "services"];

    #[test]
    fn no_cyrillic_literals_outside_the_catalog() {
        let is_cyrillic = |c: char| ('\u{0400}'..='\u{04FF}').contains(&c);
        let mut found = Vec::new();
        for (path, scanned) in scanned_sources(&SCANNED_DIRS) {
            for literal in &scanned.literals {
                if literal.chars().any(is_cyrillic) {
                    found.push(format!("{path}: {literal:?}"));
                }
            }
        }
        assert!(
            found.is_empty(),
            "user-facing literals outside i18n: {found:#?}"
        );
    }

    /// Calls whose arguments reach the user as text or a button label.
    const USER_TEXT_SINKS: [&str; 10] = [
        "Html::text(",
        "Html::bold(",
        "Html::code(",
        "Html::styled(",
        "push_text(",
        "push_bold(",
        "push_styled(",
        "InlineButton::new(",
        "send_text(",
        "answer_callback(",
    ];

    /// Literals passed, directly or via `format!`, to one of `USER_TEXT_SINKS`.
    fn sink_literals(scanned: &Scanned) -> Vec<&str> {
        let code = &scanned.code;
        let mut out = Vec::new();
        for sink in USER_TEXT_SINKS {
            for (at, _) in code.match_indices(sink) {
                // `push_text(` must not match inside `my_push_text(`.
                if code[..at]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_alphanumeric() || c == '_')
                {
                    continue;
                }
                let args = &code[at + sink.len()..];
                let mut depth = 1_usize;
                let end = args
                    .char_indices()
                    .find(|&(_, c)| {
                        match c {
                            '(' => depth += 1,
                            ')' => depth -= 1,
                            _ => {}
                        }
                        depth == 0
                    })
                    .map_or(args.len(), |(end, _)| end);
                let mut rest = &args[..end];
                while let Some(start) = rest.find("\"#") {
                    let digits: String = rest[start + 2..]
                        .chars()
                        .take_while(char::is_ascii_digit)
                        .collect();
                    if let Some(literal) = digits
                        .parse::<usize>()
                        .ok()
                        .and_then(|index| scanned.literals.get(index))
                    {
                        out.push(literal.as_str());
                    }
                    rest = &rest[start + 2 + digits.len()..];
                }
            }
        }
        out
    }

    /// Heuristic: two adjacent Latin words of two or more letters.
    fn looks_like_english_phrase(literal: &str) -> bool {
        let words: Vec<&str> = literal.split(' ').collect();
        let is_word = |w: &str| {
            let w = w.trim_matches(['.', ',', '!', '?', ':', ';', '(', ')', '\'', '"']);
            w.len() >= 2 && w.chars().all(|c| c.is_ascii_alphabetic())
        };
        words
            .windows(2)
            .any(|pair| is_word(pair[0]) && is_word(pair[1]))
    }

    #[test]
    fn no_english_phrases_passed_to_the_user_outside_the_catalog() {
        let mut found = Vec::new();
        for (path, scanned) in scanned_sources(&SCANNED_DIRS) {
            for literal in sink_literals(&scanned) {
                if looks_like_english_phrase(literal) {
                    found.push(format!("{path}: {literal:?}"));
                }
            }
        }
        assert!(
            found.is_empty(),
            "user-facing English literals outside i18n: {found:#?}"
        );
    }

    #[test]
    fn literal_scanner_finds_literals_and_skips_comments() {
        let src = "let a = \"Привет\"; // \"коммент\"\n\
                   /* \"блок\" /* \"вложенный\" */ */\n\
                   /// \"док\"\n\
                   let q = '\"'; let b = \"x\\\"y\"; fn f<'a>(s: &'a str) {}\n";
        assert_eq!(scan(src).literals, vec!["Привет", "xy"]);
    }

    #[test]
    fn literal_scanner_multiline_literal() {
        // A `\` continuation: the closing quote must not start a new literal.
        let src = "let a = \"first \\\n         второй\"; let b = \"x\";\n";
        let literals = scan(src).literals;
        assert_eq!(literals.len(), 2, "{literals:?}");
        assert!(literals[0].contains("второй"), "{literals:?}");
        assert_eq!(literals[1], "x");
    }

    #[test]
    fn literal_scanner_raw_literal() {
        let src = "let a = r#\"он сказал \"да\"\"#; let b = r\"сырой\"; let c = br\"x\";\n\
                   let r#type = 1; let d = \"после\";\n";
        assert_eq!(
            scan(src).literals,
            vec!["он сказал \"да\"", "сырой", "x", "после"]
        );
    }

    #[test]
    fn literal_scanner_cfg_test_skips_only_the_next_item() {
        let src = "fn a() { let x = \"раз\"; }\n\
                   #[cfg(test)]\n\
                   fn helper() -> [u8; 2] { let y = \"тест\"; [0; 2] }\n\
                   fn b() { let z = \"два\"; }\n\
                   #[cfg(test)]\n\
                   use std::fmt;\n\
                   #[cfg(test)]\n\
                   mod tests { fn t() { let w = \"внутри\"; { } } }\n\
                   fn c() { let v = \"три\"; }\n";
        let scanned = scan(src);
        assert_eq!(scanned.literals, vec!["раз", "два", "три"]);
        assert!(!scanned.code.contains("helper"), "{}", scanned.code);
        assert!(!scanned.code.contains("fmt"), "{}", scanned.code);
        assert!(scanned.code.contains("fn c()"), "{}", scanned.code);
    }

    #[test]
    fn sink_scanner_finds_english_phrases() {
        let src = "let a = Html::text(&format!(\"Hello there {}\", x));\n\
                   let b = InlineButton::new(\"OK\", data);\n\
                   let c = my_push_text(\"not a sink here\");\n\
                   tracing::warn!(\"log only message\");\n";
        let scanned = scan(src);
        let literals = sink_literals(&scanned);
        assert_eq!(literals, vec!["Hello there {}", "OK"]);
        assert!(looks_like_english_phrase(literals[0]));
        assert!(!looks_like_english_phrase(literals[1]));
        assert!(!looks_like_english_phrase("v1:set:tz"));
        assert!(!looks_like_english_phrase("{name} — {date}"));
        assert!(!looks_like_english_phrase("{name} {date}"));
    }

    #[test]
    fn ru_texts_keep_their_fixed_wording() {
        // Fixed product wording.
        for (key, quote) in [
            (
                Key::AccessDenied,
                "Управлять могут только администраторы чата",
            ),
            (Key::ButtonExpired, "Кнопка устарела, откройте /menu"),
            (Key::DialogExpired, "Время ввода истекло, начните заново"),
            (
                Key::PermissionCheckFailed,
                "Не удалось проверить права, попробуйте позже",
            ),
        ] {
            let text = template(Lang::Ru, key);
            assert_eq!(text.trim_end_matches('.'), quote, "{key:?}");
        }
    }

    #[test]
    fn forget_and_help_name_both_retention_periods() {
        for lang in Lang::ALL {
            for key in [Key::ForgetPrompt, Key::HelpDataManager, Key::HelpDataMember] {
                let text = template(lang, key);
                assert!(
                    text.contains("14") && text.contains("30"),
                    "{key:?}/{lang}: {text}"
                );
            }
        }
    }
}
