//! English catalog, plain text only.
//!
//! Style: curly quotes “…”, dash —, “time zone” in two words, back buttons as “← …”.

use super::Key;

/// English template of `key`.
pub fn text(key: Key) -> &'static str {
    match key {
        Key::StartGreeting => "Hi! I remind this chat of birthdays. Commands: /help",
        Key::InternalError => {
            "Internal error. Please try again later. Incident code: {incident_id}"
        }
        Key::AccessDenied => "Only chat administrators can do this.",
        Key::RateLimited => "Too many requests. Try again in {seconds} s.",
        Key::UnknownInputPrivate => "I did not understand the message. Commands: /help",
        Key::ButtonExpired => "This button is outdated. Open /menu",
        Key::DialogCancelled => "Action cancelled.",
        Key::NothingToCancel => "Nothing to cancel.",
        Key::DialogExpired => "Input timed out, the action was cancelled. Please start again.",
        Key::PermissionCheckFailed => "Could not check your permissions. Please try again later.",
        Key::ReminderToday => "🎂 Birthday today:",
        Key::ReminderYesterday => "🎂 Birthday yesterday ({date}):",
        Key::ReminderPast => "🎂 Birthday was on {date}:",
        Key::ReminderTomorrow => "🎂 Birthday tomorrow ({date}):",
        Key::ReminderInDaysOne => "🎂 Birthday in {days} day ({date}):",
        Key::ReminderInDaysFew => "🎂 Birthday in {days} days ({date}):",
        Key::ReminderInDaysMany => "🎂 Birthday in {days} days ({date}):",
        Key::ReminderFooter => "Don't forget to congratulate them! 🎉",
        Key::MenuTitle => "Main menu",
        Key::MenuAdd => "➕ Add",
        Key::MenuList => "📋 List",
        Key::MenuUpcoming => "🎂 Upcoming",
        Key::MenuSettings => "⚙️ Settings",
        Key::MenuImportExport => "📁 Import/export",
        Key::StartMemberHelp => {
            "Hi! I remind this chat of birthdays. \
             Only chat administrators can manage the list and the settings. Help: /help"
        }
        Key::MenuMemberHint => "The menu is available to chat administrators only. Help: /help",
        Key::RecordNotFound => "Record not found: it may have been deleted. Open /menu",
        // --- help, command menu, v1 aliases ---
        Key::CmdStart => "Start and open the menu",
        Key::CmdHelp => "Help",
        Key::CmdMenu => "Main menu",
        Key::CmdAdd => "Add a birthday",
        Key::CmdList => "List of birthdays",
        Key::CmdUpcoming => "Upcoming birthdays",
        Key::CmdFind => "Find a record",
        Key::CmdSettings => "Chat settings",
        Key::CmdImport => "Import from a file",
        Key::CmdExport => "Export the list to a file",
        Key::CmdCancel => "Cancel the current action",
        Key::CmdForget => "Delete all data of the chat",
        Key::CmdStatus => "Bot status",
        Key::CmdBackup => "Database backup",
        Key::HelpIntroPrivate => {
            "I remind you of the birthdays in your personal list at the chosen time. \
             Add a record in one line: /add John Smith, 15.03"
        }
        Key::HelpIntroGroupAdmin => {
            "I remind this chat of birthdays at the chosen time. \
             You are an administrator and can manage the list. \
             Add a record in one line: /add John Smith, 15.03"
        }
        Key::HelpIntroGroupMember => {
            "I remind this chat of birthdays at the chosen time. \
             Only chat administrators can manage the list."
        }
        Key::HelpCommandsHeader => "Commands:",
        Key::HelpDataManager => {
            "Data. I store what was added in this chat: names, birth dates (and the year, \
             if given), usernames, notes and chat settings; a log of greeting deliveries; \
             a change log with Telegram user ids, without names and dates (90 days); \
             unfinished dialogs (until they expire); for chats moved from the old bot \
             version, the original copy of a record until it is deleted. \
             The /forget command deletes all data of this chat. Deleted data stays \
             in backups normally for up to 14 days, and in the archive of the move from \
             the old bot version for up to 30 days after the move. \
             Logs contain no personal data. \
             If another chat stores your data, contact its administrators \
             or the bot owner (contact in the bot description). Channels are not supported."
        }
        Key::HelpDataMember => {
            "Data. I store what was added in this chat: names, birth dates (and the year, \
             if given), usernames, notes and chat settings; a log of greeting deliveries; \
             a change log with Telegram user ids, without names and dates (90 days); \
             unfinished dialogs (until they expire); for chats moved from the old bot \
             version, the original copy of a record until it is deleted. \
             The chat administrators can delete all of its data. Deleted data stays \
             in backups normally for up to 14 days, and in the archive of the move from \
             the old bot version for up to 30 days after the move. \
             Logs contain no personal data. \
             If another chat stores your data, contact its administrators \
             or the bot owner (contact in the bot description). Channels are not supported."
        }
        Key::AliasHint => "It is easier now: /menu",
        Key::AliasRemoveHint => "To delete a record, tap it in the list and choose “Delete”.",
        Key::CheckControlPrivate => {
            "Yes: this is your private chat, you manage your own list. Menu: /menu"
        }
        Key::CheckControlAdmin => {
            "Yes: you are an administrator of this chat and can manage the list. Menu: /menu"
        }
        Key::CheckControlMember => {
            "No: only chat administrators can manage the list. \
             You can use /upcoming and /help."
        }
        // --- add one line and the add wizard ---
        Key::AddPromptName => "What is their name? For example: John Smith. Cancel: /cancel",
        Key::AddPromptDate => {
            "Birthday as DD.MM, for example 15.03. You can add the year: 15.03.1990"
        }
        Key::AddPromptYear => "Year of birth, for example 1990. You can skip it.",
        Key::AddPromptUsername => "Telegram username, for example @john_smith. You can skip it.",
        Key::AddReplyHint => "Reply to this message.",
        Key::AddInputNotText => "Please answer with text.",
        Key::AddConfirmTitle => "Check the record:",
        Key::AddDuplicateTitle => "⚠️ Already in the list:",
        Key::AddSaved => "✅ Saved",
        Key::AddButtonSave => "💾 Save",
        Key::AddButtonEdit => "✏️ Edit",
        Key::ButtonCancel => "✖️ Cancel",
        Key::AddButtonSkip => "⏭ Skip",
        Key::AddButtonDuplicate => "➕ Add anyway",
        Key::AddLimitReached => "The limit ({limit}) is reached, the record was not saved.",
        Key::InputEmpty => "Nothing entered. Format: /add Name, DD.MM",
        Key::InputTooLong => "The text is too long.",
        Key::InputMissingSeparator => {
            "No date found. Format: /add Name, DD.MM (the year and @username are optional)"
        }
        Key::InputTooManyFields => {
            "Too many fields. Format: /add Name, DD.MM (the year and @username are optional)"
        }
        Key::NameEmpty => "The name cannot be empty.",
        Key::NameTooLong => "The name is longer than {max} characters.",
        Key::NameLineBreak => "The name must be on one line.",
        Key::NameControlChar => "The name contains control or invisible characters.",
        Key::NameForbiddenChar => "The name cannot contain “{char}”.",
        Key::NameUrl => "The name looks like a link.",
        Key::NameCharset => {
            "The name contains characters that are not allowed. Use letters, digits, emoji, \
             spaces, hyphens, apostrophes and dots."
        }
        Key::NameTooComplex => "The name contains an overly complex character.",
        Key::DateEmpty => "Enter a date. Format: DD.MM",
        Key::DateNonAsciiDigit => "Write the date with digits 0–9. Format: DD.MM",
        Key::DateBadFormat => "Could not read the date. Format: DD.MM or DD.MM.YYYY",
        Key::DateMonthOutOfRange => "Month {month} does not exist. Format: DD.MM",
        Key::DateDayOutOfRange => "There is no day {day} in {month_in}",
        Key::DateYearTooEarly => "The year must be {min} or later.",
        Key::DateYearInFuture => "The year {year} has not come yet.",
        Key::DateNotLeapYear => "{year} is not a leap year: it had no 29 February.",
        Key::UsernameEmpty => "The username is empty.",
        Key::UsernameCharset => "A username may contain only Latin letters, digits and _.",
        Key::UsernameTooShort => "The username is shorter than {min} characters.",
        Key::UsernameTooLong => "The username is longer than {max} characters.",
        Key::MonthInJan => "January",
        Key::MonthInFeb => "February",
        Key::MonthInMar => "March",
        Key::MonthInApr => "April",
        Key::MonthInMay => "May",
        Key::MonthInJun => "June",
        Key::MonthInJul => "July",
        Key::MonthInAug => "August",
        Key::MonthInSep => "September",
        Key::MonthInOct => "October",
        Key::MonthInNov => "November",
        Key::MonthInDec => "December",
        // --- list and card ---
        Key::ListTitle => "📋 Birthdays (page {page}/{pages})",
        Key::ListEmpty => "The list is empty. Add a record: /add Name, DD.MM",
        Key::ListNeedsReview => {
            "⚠️ Records with an invalid date or name: {count}. No reminders will be sent for them."
        }
        Key::ListFix => "✏️ Fix",
        Key::ListPrev => "◀ Back",
        Key::ListNext => "Next ▶",
        Key::BackToMenu => "← Menu",
        Key::CardDate => "Date: {date}",
        Key::CardNoDate => "Date: not set",
        Key::CardUsername => "Username:",
        Key::CardNotes => "Note: {notes}",
        Key::CardNeedsReview => "⚠️ This record needs fixing: no reminders will be sent for it.",
        Key::CardEditName => "✏️ Name",
        Key::CardEditDate => "📅 Date",
        Key::CardEditYear => "🔢 Year",
        Key::CardEditUsername => "👤 Username",
        Key::CardClearYear => "✖️ Remove year",
        Key::CardClearUsername => "✖️ Remove username",
        Key::CardDelete => "🗑 Delete",
        Key::CardBackToList => "← Back to list",
        Key::DeleteQuestion => "Delete {name} ({date})?",
        Key::DeleteYes => "Yes",
        Key::DeleteNo => "No",
        Key::RecordDeleted => "Record deleted.",
        Key::EditPromptName => "Send the new name for “{name}”. Cancel: /cancel",
        Key::EditPromptDate => "Send the date for “{name}” as DD.MM or DD.MM.YYYY. Cancel: /cancel",
        Key::EditPromptYear => "Send the birth year for “{name}” (four digits). Cancel: /cancel",
        Key::EditPromptUsername => {
            "Send the username for “{name}”, for example @username. Cancel: /cancel"
        }
        Key::EditSaved => "Saved.",
        Key::EditYearCleared => "The year was removed: it does not fit the new date.",
        Key::EditRejected => {
            "The value was not accepted, the old one is kept. \
             Send another value in reply to the question, or send /cancel."
        }
        // --- settings ---
        Key::SettingsTitle => "⚙️ Settings",
        Key::SettingsNotificationsOn => "Reminders: on",
        Key::SettingsNotificationsOff => "Reminders: off",
        Key::SettingsTimezoneLine => "Time zone: {timezone}",
        Key::SettingsTimeLine => "Reminder time: {time}",
        Key::SettingsFeb29Line => "29 February in non-leap years: {date}",
        Key::SettingsLanguageLine => "Language: {language}",
        Key::SettingsButtonEnable => "🔔 Turn reminders on",
        Key::SettingsButtonDisable => "🔕 Turn reminders off",
        Key::SettingsButtonTimezone => "🌍 Time zone",
        Key::SettingsButtonTime => "⏰ Time",
        Key::SettingsButtonBack => "← Back",
        Key::SettingsFeb28 => "28 February",
        Key::SettingsMar1 => "1 March",
        Key::SettingsLangRu => "Russian",
        Key::SettingsLangEn => "English",
        Key::SettingsTimezonePrompt => {
            "Choose a time zone or reply to this message with its name: an IANA name such as \
             Asia/Tbilisi, or an offset such as UTC+4 or UTC+5:30."
        }
        Key::SettingsTimePrompt => {
            "Choose an hour or reply to this message with a time HH:MM in 5-minute steps, \
             such as 09:30."
        }
        Key::SettingsTimezoneInvalid => {
            "Unknown time zone. Example: Europe/Moscow, Asia/Tbilisi or UTC+3."
        }
        Key::SettingsTimeInvalid => "Invalid time. Use HH:MM in 5-minute steps, such as 09:30.",
        Key::SettingsSaved => "Saved.",
        Key::SettingsEnabledNotice => {
            "Reminders are on, time {time} ({timezone}). Change: Settings"
        }
        Key::SettingsDisabledNotice => "Reminders are off. Turn them on again: /settings",
        Key::TzMoscow => "Moscow",
        Key::TzKyiv => "Kyiv",
        Key::TzMinsk => "Minsk",
        Key::TzAlmaty => "Almaty",
        Key::TzTashkent => "Tashkent",
        Key::TzYekaterinburg => "Yekaterinburg",
        Key::TzNovosibirsk => "Novosibirsk",
        Key::TzVladivostok => "Vladivostok",
        Key::TzBerlin => "Berlin",
        Key::TzLondon => "London",
        Key::TzUtc => "UTC",
        // --- import and export of files ---
        Key::IoTitle => "📁 Import and export",
        Key::IoDescription => {
            "Import: send a .json or .csv file with up to {rows} records and {kib} KiB; \
             I will show what is going to be added before saving. \
             Export: a JSON file (it can be imported back) or CSV."
        }
        Key::IoImportButton => "📥 Import from file",
        Key::IoTemplateButton => "📄 Template",
        Key::IoExportJsonButton => "📤 Export JSON",
        Key::IoExportCsvButton => "📤 Export CSV",
        Key::ExportChoose => "Which format should the list be exported in?",
        Key::ExportEmpty => "The list is empty, there is nothing to export.",
        Key::ImportPrompt => {
            "Send a .json or .csv file (up to {kib} KiB) in reply to this message. \
             Template: /file. Cancel: /cancel"
        }
        Key::ImportWaitingFile => "Waiting for a .json or .csv file. Cancel: /cancel",
        Key::ImportTemplateHint => {
            "Import template. Columns: name, date (DD.MM or DD-MM), year (optional), \
             username (Telegram username, optional). Encoding UTF-8. \
             A JSON file exported by the bot works too."
        }
        Key::ImportFileTooLarge => "The file is larger than {kib} KiB. Split it into parts.",
        Key::ImportBadFormat => {
            "Could not recognize the file. A .json or .csv file in UTF-8 is needed. \
             Template: /file"
        }
        Key::ImportNotUtf8 => "The file is not in UTF-8. Save it as UTF-8 and send it again.",
        Key::ImportJsonSyntax => "JSON error: line {line}, column {column}.",
        Key::ImportJsonUnknownField => "JSON error: unknown field {path}.",
        Key::ImportJsonMissingField => "JSON error: required field {path} is missing.",
        Key::ImportJsonInvalidValue => "JSON error: invalid value {path}.",
        Key::ImportCsvHeader => {
            "The first CSV line must be a header with the columns name and date, \
             for example: name,date,year,username"
        }
        Key::ImportCsvUnknownColumn => {
            "Unknown CSV column “{column}”. \
             The first line must be a header: name,date,year,username"
        }
        Key::ImportCsvDuplicateColumn => "The CSV column “{column}” appears twice.",
        Key::ImportCsvSyntax => "CSV error on line {line}.",
        Key::ImportTooManyRows => "The file has more than {max} records. Split it into parts.",
        Key::ImportPreview => {
            "To be added: {added}, probable duplicates among them: {duplicates}. \
             Rejected: {rejected}."
        }
        Key::ImportIgnoredFields => "Fields {fields} were ignored.",
        Key::ImportReasonsHeader => "Reasons (first {count}):",
        Key::ImportRejectLine => "line {line}: {reason}",
        Key::ImportRejectRecord => "record {number}: {reason}",
        Key::ImportReasonNameEmpty => "no name",
        Key::ImportReasonNameTooLong => "the name is longer than 64 characters",
        Key::ImportReasonNameChars => "the name has characters that are not allowed",
        Key::ImportReasonDateEmpty => "no date",
        Key::ImportReasonDateInvalid => "invalid date {date}",
        Key::ImportReasonYearInvalid => "invalid year {year}",
        Key::ImportReasonUsername => "invalid username",
        Key::ImportReasonNote => "invalid note",
        Key::ImportReasonColumns => "wrong number of columns",
        Key::ImportNothing => {
            "Nothing to import: the file has no valid records. Fix the file and send it again."
        }
        Key::ImportQuotaExceeded => {
            "The import does not fit: the chat has {current} records, the file {incoming}, \
             the limit is {limit}. Nothing was added."
        }
        Key::ImportConfirmButton => "✅ Import {count}",
        Key::ImportDone => "Records imported: {count}.",
        Key::ImportRateLimited => "Imports are too frequent. Try again in {seconds} s.",
        Key::ForgetPrompt => {
            "Delete all data of this chat? Records ({count}), settings, the delivery log, \
             the change log and unfinished dialogs will be deleted. This cannot be undone. \
             Deleted data stays in backups normally for up to 14 days, and in the archive \
             of the move from the old bot version for up to 30 days after the move."
        }
        Key::ForgetButtonExportCsv => "📤 Download CSV",
        Key::ForgetButtonExportJson => "📤 Download JSON",
        Key::ForgetButtonConfirm => "🗑 Yes, delete everything",
        Key::ForgetDone => "All data of this chat has been deleted.",
        Key::ForgetNothing => "There is no stored data for this chat.",
        // --- offsets, age, template, upcoming, search, onboarding ---
        Key::ReminderAgeOne => "{age} year",
        Key::ReminderAgeFew => "{age} years",
        Key::ReminderAgeMany => "{age} years",
        Key::SettingsOffsetsLine => "Remind: {offsets}",
        Key::OffsetDay0 => "on the day",
        Key::OffsetDay1 => "1 day before",
        Key::OffsetDay3 => "3 days before",
        Key::OffsetDay7 => "7 days before",
        Key::OffsetButton0 => "On the day",
        Key::OffsetButton1 => "1 day before",
        Key::OffsetButton3 => "3 days before",
        Key::OffsetButton7 => "7 days before",
        Key::SettingsOffsetLast => {
            "At least one option is needed. To turn reminders off completely, \
             press “Turn reminders off”."
        }
        Key::SettingsTemplateStandard => "Greeting text: standard",
        Key::SettingsTemplateCustom => "Greeting text: custom",
        Key::SettingsButtonTemplate => "✏️ Greeting text",
        Key::TemplateTitle => "✏️ Greeting text",
        Key::TemplateCurrentStandard => "The standard text is used now.",
        Key::TemplateCurrentCustom => "The chat's own text is used now:",
        Key::TemplatePreviewHeader => "This is how a reminder will look:",
        Key::TemplateHelp => {
            "To change the text, send a new one (up to 1000 characters) in reply to this \
             message. Placeholders: {names} — everyone, {name} — the name, {username} — the \
             @username, {age} — the age (if the year is known)."
        }
        Key::TemplateButtonReset => "↩️ Reset",
        Key::TemplateSaved => "The greeting text has been saved.",
        Key::TemplateResetDone => "The standard text has been restored.",
        Key::TemplateErrEmpty => "The text is empty. Send the greeting text.",
        Key::TemplateErrTooLong => {
            "The text is longer than {max} characters. Shorten it and send it again."
        }
        Key::TemplateErrForbiddenChar => {
            "The text contains control or invisible characters. Remove them and send it again."
        }
        Key::TemplateErrUnknownPlaceholder => {
            "The text has an unknown placeholder in braces. \
             Available: {names}, {name}, {username}, {age}."
        }
        Key::TemplateErrTooManyPlaceholders => "Too many placeholders: at most {max}.",
        Key::TemplateErrRepeatedNames => "The {names} placeholder may occur only once.",
        Key::TemplateErrNamesInPerPerson => {
            "The {names} placeholder cannot be combined with {name}, {username} and {age}: \
             use either the list of everyone or a text for each person."
        }
        Key::TemplateSampleName => "John Smith",
        Key::TemplateSampleSecondName => "Mary",
        Key::UpcomingTitle => "🎂 Upcoming birthdays",
        Key::UpcomingEmpty => "No records with dates yet.",
        Key::UpcomingToday => "today",
        Key::UpcomingTomorrow => "tomorrow",
        Key::UpcomingInDaysOne => "in {days} day",
        Key::UpcomingInDaysFew => "in {days} days",
        Key::UpcomingInDaysMany => "in {days} days",
        Key::UpcomingRefresh => "🔄 Refresh",
        Key::FindUsage => "Tell me what to search for: /find John or /find @john",
        Key::FindTitle => "🔍 Search “{query}”",
        Key::FindNothing => "Nothing found.",
        Key::FindMore => "The first {count} are shown. Refine the query to find the rest.",
        Key::OnboardingText => {
            "Hi! I remind this chat of birthdays.\n\
             Add the first record in one line: /add Name, DD.MM — for example, \
             /add John Smith, 18.03. You can also upload a list as a file or set the time \
             in the settings first.\n\
             Chat administrators can manage the bot."
        }
        // --- other texts ---
        Key::ForgetPromptExportHint => "You can download an export before deleting.",
        Key::ImportTemplateSampleName1 => "John Smith",
        Key::ImportTemplateSampleName2 => "Mary-Jane",
        Key::TzOther => "Other…",
        Key::SettingsTimezoneOtherPrompt => {
            "Reply to this message with the time zone: an IANA name such as Asia/Tbilisi, \
             or an offset such as UTC+4 or UTC+5:30."
        }
    }
}
