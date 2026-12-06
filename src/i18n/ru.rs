//! Russian catalog, plain text only.
//!
//! Style: quotes «», dash —, «ё» where pronounced, «часовой пояс», «username» in prompts
//! and errors («ник» only on the card), back buttons as «← …».

use super::Key;

/// Russian template of `key`.
pub fn text(key: Key) -> &'static str {
    match key {
        Key::StartGreeting => {
            "Привет! Я напоминаю о днях рождения в этом чате. Список команд: /help"
        }
        Key::InternalError => "Внутренняя ошибка. Попробуйте позже. Код инцидента: {incident_id}",
        Key::AccessDenied => "Управлять могут только администраторы чата.",
        Key::RateLimited => "Слишком много запросов. Повторите через {seconds} с.",
        Key::UnknownInputPrivate => "Не понял сообщение. Список команд: /help",
        Key::ButtonExpired => "Кнопка устарела, откройте /menu",
        Key::DialogCancelled => "Действие отменено.",
        Key::NothingToCancel => "Нечего отменять.",
        Key::DialogExpired => "Время ввода истекло, начните заново.",
        Key::PermissionCheckFailed => "Не удалось проверить права, попробуйте позже.",
        Key::ReminderToday => "🎂 Сегодня день рождения:",
        Key::ReminderYesterday => "🎂 Вчера ({date}) был день рождения:",
        Key::ReminderPast => "🎂 {date} был день рождения:",
        Key::ReminderTomorrow => "🎂 Завтра ({date}) день рождения:",
        Key::ReminderInDaysOne => "🎂 Через {days} день ({date}) день рождения:",
        Key::ReminderInDaysFew => "🎂 Через {days} дня ({date}) день рождения:",
        Key::ReminderInDaysMany => "🎂 Через {days} дней ({date}) день рождения:",
        Key::ReminderFooter => "Не забудьте поздравить! 🎉",
        Key::MenuTitle => "Главное меню",
        Key::MenuAdd => "➕ Добавить",
        Key::MenuList => "📋 Список",
        Key::MenuUpcoming => "🎂 Ближайшие",
        Key::MenuSettings => "⚙️ Настройки",
        Key::MenuImportExport => "📁 Импорт/экспорт",
        Key::StartMemberHelp => {
            "Привет! Я напоминаю о днях рождения в этом чате. \
             Управлять списком и настройками могут администраторы чата. Справка: /help"
        }
        Key::MenuMemberHint => "Меню доступно только администраторам чата. Справка: /help",
        Key::RecordNotFound => "Запись не найдена: возможно, она уже удалена. Откройте /menu",
        // --- help, command menu, v1 aliases ---
        Key::CmdStart => "Начать и открыть меню",
        Key::CmdHelp => "Справка",
        Key::CmdMenu => "Главное меню",
        Key::CmdAdd => "Добавить день рождения",
        Key::CmdList => "Список дней рождения",
        Key::CmdUpcoming => "Ближайшие дни рождения",
        Key::CmdFind => "Найти запись",
        Key::CmdSettings => "Настройки чата",
        Key::CmdImport => "Импорт из файла",
        Key::CmdExport => "Выгрузить список в файл",
        Key::CmdCancel => "Отменить текущее действие",
        Key::CmdForget => "Удалить все данные чата",
        Key::CmdStatus => "Статус бота",
        Key::CmdBackup => "Резервная копия базы",
        Key::HelpIntroPrivate => {
            "Я напоминаю о днях рождения из вашего личного списка в выбранное время. \
             Добавить запись одной строкой: /add Иван Иванов, 15.03"
        }
        Key::HelpIntroGroupAdmin => {
            "Я напоминаю этому чату о днях рождения в выбранное время. \
             Вы администратор и можете управлять списком. \
             Добавить запись одной строкой: /add Иван Иванов, 15.03"
        }
        Key::HelpIntroGroupMember => {
            "Я напоминаю этому чату о днях рождения в выбранное время. \
             Управлять списком могут только администраторы чата."
        }
        Key::HelpCommandsHeader => "Команды:",
        Key::HelpDataManager => {
            "Данные. Я храню то, что добавили в этот чат: имена, даты рождения (и год, \
             если его указали), username, заметки и настройки чата; журнал доставок \
             поздравлений; журнал изменений с id пользователя Telegram, без имён и дат \
             (90 дней); незавершённые диалоги (до их истечения); для чатов, перенесённых \
             со старой версии бота, — исходную копию записи до её удаления. \
             Команда /forget удаляет все данные этого чата. Удалённые данные остаются \
             в резервных копиях до 14 дней при штатной работе резервного копирования, \
             а в архиве переноса со старой версии бота — до 30 дней после переноса. \
             В логах персональных данных нет. \
             Если ваши данные хранит чужой чат, обратитесь к его администраторам \
             или к владельцу бота (контакт — в описании бота). Каналы не поддерживаются."
        }
        Key::HelpDataMember => {
            "Данные. Я храню то, что добавили в этот чат: имена, даты рождения (и год, \
             если его указали), username, заметки и настройки чата; журнал доставок \
             поздравлений; журнал изменений с id пользователя Telegram, без имён и дат \
             (90 дней); незавершённые диалоги (до их истечения); для чатов, перенесённых \
             со старой версии бота, — исходную копию записи до её удаления. \
             Удалить все данные этого чата могут его администраторы. Удалённые данные \
             остаются в резервных копиях до 14 дней при штатной работе резервного \
             копирования, а в архиве переноса со старой версии бота — до 30 дней после \
             переноса. В логах персональных данных нет. \
             Если ваши данные хранит чужой чат, обратитесь к его администраторам \
             или к владельцу бота (контакт — в описании бота). Каналы не поддерживаются."
        }
        Key::AliasHint => "Теперь проще: /menu",
        Key::AliasRemoveHint => {
            "Чтобы удалить запись, нажмите на неё в списке и выберите «Удалить»."
        }
        Key::CheckControlPrivate => {
            "Да: это ваш личный чат, вы управляете своим списком. Меню: /menu"
        }
        Key::CheckControlAdmin => {
            "Да: вы администратор этого чата и можете управлять списком. Меню: /menu"
        }
        Key::CheckControlMember => {
            "Нет: управлять списком могут только администраторы чата. \
             Вам доступны /upcoming и /help."
        }
        // --- add one line and the add wizard ---
        Key::AddPromptName => "Как зовут именинника? Например: Иван Иванов. Отмена: /cancel",
        Key::AddPromptDate => {
            "Дата рождения в формате ДД.ММ, например 15.03. Можно сразу с годом: 15.03.1990"
        }
        Key::AddPromptYear => "Год рождения, например 1990. Можно пропустить.",
        Key::AddPromptUsername => "Username в Telegram, например @ivan_petrov. Можно пропустить.",
        Key::AddReplyHint => "Ответьте на это сообщение.",
        Key::AddInputNotText => "Пришлите ответ текстом.",
        Key::AddConfirmTitle => "Проверьте запись:",
        Key::AddDuplicateTitle => "⚠️ Уже есть:",
        Key::AddSaved => "✅ Сохранено",
        Key::AddButtonSave => "💾 Сохранить",
        Key::AddButtonEdit => "✏️ Изменить",
        Key::ButtonCancel => "✖️ Отмена",
        Key::AddButtonSkip => "⏭ Пропустить",
        Key::AddButtonDuplicate => "➕ Всё равно добавить",
        Key::AddLimitReached => "Достигнут лимит ({limit}), запись не сохранена.",
        Key::InputEmpty => "Пустой ввод. Формат: /add Имя, ДД.ММ",
        Key::InputTooLong => "Слишком длинный текст.",
        Key::InputMissingSeparator => {
            "Не нашёл дату. Формат: /add Имя, ДД.ММ (можно добавить год и @username)"
        }
        Key::InputTooManyFields => {
            "Слишком много полей. Формат: /add Имя, ДД.ММ (можно добавить год и @username)"
        }
        Key::NameEmpty => "Имя не может быть пустым.",
        Key::NameTooLong => "Имя длиннее {max} символов.",
        Key::NameLineBreak => "Имя должно быть в одну строку.",
        Key::NameControlChar => "В имени есть служебные или невидимые символы.",
        Key::NameForbiddenChar => "В имени нельзя использовать «{char}».",
        Key::NameUrl => "Имя похоже на ссылку.",
        Key::NameCharset => {
            "В имени есть недопустимые символы. Можно буквы, цифры, эмодзи, пробел, \
             дефис, апостроф и точку."
        }
        Key::NameTooComplex => "В имени есть слишком сложный символ.",
        Key::DateEmpty => "Укажите дату. Формат: ДД.ММ",
        Key::DateNonAsciiDigit => "Дату нужно писать цифрами 0–9. Формат: ДД.ММ",
        Key::DateBadFormat => "Не понял дату. Формат: ДД.ММ или ДД.ММ.ГГГГ",
        Key::DateMonthOutOfRange => "Месяц {month} не существует. Формат: ДД.ММ",
        Key::DateDayOutOfRange => "В {month_in} нет {day} числа",
        Key::DateYearTooEarly => "Год должен быть не раньше {min}.",
        Key::DateYearInFuture => "{year} год ещё не наступил.",
        Key::DateNotLeapYear => "{year} год не високосный: 29 февраля в нём не было.",
        Key::UsernameEmpty => "Username пустой.",
        Key::UsernameCharset => "Username может содержать только латинские буквы, цифры и _.",
        Key::UsernameTooShort => "Username короче {min} символов.",
        Key::UsernameTooLong => "Username длиннее {max} символов.",
        Key::MonthInJan => "январе",
        Key::MonthInFeb => "феврале",
        Key::MonthInMar => "марте",
        Key::MonthInApr => "апреле",
        Key::MonthInMay => "мае",
        Key::MonthInJun => "июне",
        Key::MonthInJul => "июле",
        Key::MonthInAug => "августе",
        Key::MonthInSep => "сентябре",
        Key::MonthInOct => "октябре",
        Key::MonthInNov => "ноябре",
        Key::MonthInDec => "декабре",
        // --- list and card ---
        Key::ListTitle => "📋 Дни рождения (стр. {page}/{pages})",
        Key::ListEmpty => "Список пуст. Добавить запись: /add Имя, ДД.ММ",
        Key::ListNeedsReview => {
            "⚠️ Записей с некорректной датой или именем: {count}. Напоминания по ним не придут."
        }
        Key::ListFix => "✏️ Исправить",
        Key::ListPrev => "◀ Назад",
        Key::ListNext => "Вперёд ▶",
        Key::BackToMenu => "← Меню",
        Key::CardDate => "Дата: {date}",
        Key::CardNoDate => "Дата: не указана",
        Key::CardUsername => "Ник:",
        Key::CardNotes => "Заметка: {notes}",
        Key::CardNeedsReview => "⚠️ Запись требует исправления: напоминания по ней не придут.",
        Key::CardEditName => "✏️ Имя",
        Key::CardEditDate => "📅 Дата",
        Key::CardEditYear => "🔢 Год",
        Key::CardEditUsername => "👤 Ник",
        Key::CardClearYear => "✖️ Убрать год",
        Key::CardClearUsername => "✖️ Убрать ник",
        Key::CardDelete => "🗑 Удалить",
        Key::CardBackToList => "← К списку",
        Key::DeleteQuestion => "Удалить {name} ({date})?",
        Key::DeleteYes => "Да",
        Key::DeleteNo => "Нет",
        Key::RecordDeleted => "Запись удалена.",
        Key::EditPromptName => "Введите новое имя для «{name}». Отмена: /cancel",
        Key::EditPromptDate => {
            "Введите дату для «{name}» в формате ДД.ММ или ДД.ММ.ГГГГ. Отмена: /cancel"
        }
        Key::EditPromptYear => "Введите год рождения для «{name}» (четыре цифры). Отмена: /cancel",
        Key::EditPromptUsername => {
            "Введите username для «{name}», например @username. Отмена: /cancel"
        }
        Key::EditSaved => "Сохранено.",
        Key::EditYearCleared => "Год удалён: он не подходит к новой дате.",
        Key::EditRejected => {
            "Значение не принято, старое сохранено. \
             Пришлите другое значение ответом на вопрос или отправьте /cancel."
        }
        // --- settings ---
        Key::SettingsTitle => "⚙️ Настройки",
        Key::SettingsNotificationsOn => "Напоминания: включены",
        Key::SettingsNotificationsOff => "Напоминания: выключены",
        Key::SettingsTimezoneLine => "Часовой пояс: {timezone}",
        Key::SettingsTimeLine => "Время напоминаний: {time}",
        Key::SettingsFeb29Line => "29 февраля в невисокосный год: {date}",
        Key::SettingsLanguageLine => "Язык: {language}",
        Key::SettingsButtonEnable => "🔔 Включить напоминания",
        Key::SettingsButtonDisable => "🔕 Выключить напоминания",
        Key::SettingsButtonTimezone => "🌍 Часовой пояс",
        Key::SettingsButtonTime => "⏰ Время",
        Key::SettingsButtonBack => "← Назад",
        Key::SettingsFeb28 => "28 февраля",
        Key::SettingsMar1 => "1 марта",
        Key::SettingsLangRu => "Русский",
        Key::SettingsLangEn => "Английский (English)",
        Key::SettingsTimezonePrompt => {
            "Выберите часовой пояс кнопкой или ответьте на это сообщение его названием: \
             имя IANA, например Asia/Tbilisi, или смещение, например UTC+4 или UTC+5:30."
        }
        Key::SettingsTimePrompt => {
            "Выберите час или ответьте на это сообщение временем ЧЧ:ММ с шагом 5 минут, \
             например 09:30."
        }
        Key::SettingsTimezoneInvalid => {
            "Не знаю такого часового пояса. Пример: Europe/Moscow, Asia/Tbilisi или UTC+3."
        }
        Key::SettingsTimeInvalid => {
            "Неверное время. Нужен формат ЧЧ:ММ с шагом 5 минут, например 09:30."
        }
        Key::SettingsSaved => "Сохранено.",
        Key::SettingsEnabledNotice => {
            "Напоминания включены, время {time} ({timezone}). Изменить: Настройки"
        }
        Key::SettingsDisabledNotice => "Напоминания выключены. Включить снова: /settings",
        Key::TzMoscow => "Москва",
        Key::TzKyiv => "Киев",
        Key::TzMinsk => "Минск",
        Key::TzAlmaty => "Алматы",
        Key::TzTashkent => "Ташкент",
        Key::TzYekaterinburg => "Екатеринбург",
        Key::TzNovosibirsk => "Новосибирск",
        Key::TzVladivostok => "Владивосток",
        Key::TzBerlin => "Берлин",
        Key::TzLondon => "Лондон",
        Key::TzUtc => "Всемирное время (UTC)",
        // --- import and export of files ---
        Key::IoTitle => "📁 Импорт и экспорт",
        Key::IoDescription => {
            "Импорт: пришлите файл .json или .csv — до {rows} записей и {kib} КиБ; \
             перед сохранением я покажу, что будет добавлено. \
             Экспорт: файл JSON (его можно импортировать обратно) или CSV."
        }
        Key::IoImportButton => "📥 Импорт из файла",
        Key::IoTemplateButton => "📄 Шаблон",
        Key::IoExportJsonButton => "📤 Экспорт JSON",
        Key::IoExportCsvButton => "📤 Экспорт CSV",
        Key::ExportChoose => "В каком формате выгрузить список?",
        Key::ExportEmpty => "Список пуст, выгружать нечего.",
        Key::ImportPrompt => {
            "Пришлите файл .json или .csv (до {kib} КиБ) в ответ на это сообщение. \
             Шаблон: /file. Отмена: /cancel"
        }
        Key::ImportWaitingFile => "Жду файл .json или .csv. Отмена: /cancel",
        Key::ImportTemplateHint => {
            "Шаблон для импорта. Колонки: name — имя, date — дата ДД.ММ или ДД-ММ, \
             year — год (необязательно), username — username в Telegram (необязательно). \
             Кодировка UTF-8. Подходит и файл JSON, выгруженный ботом."
        }
        Key::ImportFileTooLarge => "Файл больше {kib} КиБ. Разбейте его на части.",
        Key::ImportBadFormat => {
            "Не удалось распознать файл. Нужен .json или .csv в кодировке UTF-8. Шаблон: /file"
        }
        Key::ImportNotUtf8 => "Файл не в кодировке UTF-8. Сохраните его в UTF-8 и пришлите снова.",
        Key::ImportJsonSyntax => "Ошибка в JSON: строка {line}, позиция {column}.",
        Key::ImportJsonUnknownField => "Ошибка в JSON: неизвестное поле {path}.",
        Key::ImportJsonMissingField => "Ошибка в JSON: нет обязательного поля {path}.",
        Key::ImportJsonInvalidValue => "Ошибка в JSON: недопустимое значение {path}.",
        Key::ImportCsvHeader => {
            "Первая строка CSV должна быть заголовком с колонками name и date, \
             например: name,date,year,username"
        }
        Key::ImportCsvUnknownColumn => {
            "Неизвестная колонка CSV «{column}». \
             Первая строка должна быть заголовком: name,date,year,username"
        }
        Key::ImportCsvDuplicateColumn => "Колонка CSV «{column}» указана дважды.",
        Key::ImportCsvSyntax => "Ошибка в CSV в строке {line}.",
        Key::ImportTooManyRows => "В файле больше {max} записей. Разбейте его на части.",
        Key::ImportPreview => {
            "Будет добавлено: {added}, из них вероятных дублей: {duplicates}. \
             Отклонено: {rejected}."
        }
        Key::ImportIgnoredFields => "Поля {fields} проигнорированы.",
        Key::ImportReasonsHeader => "Причины (первые {count}):",
        Key::ImportRejectLine => "строка {line}: {reason}",
        Key::ImportRejectRecord => "запись {number}: {reason}",
        Key::ImportReasonNameEmpty => "нет имени",
        Key::ImportReasonNameTooLong => "имя длиннее 64 символов",
        Key::ImportReasonNameChars => "недопустимые символы в имени",
        Key::ImportReasonDateEmpty => "нет даты",
        Key::ImportReasonDateInvalid => "некорректная дата {date}",
        Key::ImportReasonYearInvalid => "некорректный год {year}",
        Key::ImportReasonUsername => "некорректный username",
        Key::ImportReasonNote => "некорректная заметка",
        Key::ImportReasonColumns => "неверное число колонок",
        Key::ImportNothing => {
            "Импортировать нечего: в файле нет подходящих записей. \
             Исправьте файл и пришлите снова."
        }
        Key::ImportQuotaExceeded => {
            "Импорт не поместится: в чате записей {current}, в файле {incoming}, \
             лимит {limit}. Ничего не добавлено."
        }
        Key::ImportConfirmButton => "✅ Импортировать {count}",
        Key::ImportDone => "Импортировано записей: {count}.",
        Key::ImportRateLimited => "Слишком частый импорт. Повторите через {seconds} с.",
        Key::ForgetPrompt => {
            "Удалить все данные этого чата? Будут удалены записи ({count}), настройки, \
             журнал доставок, журнал изменений и незавершённые диалоги. Отменить это нельзя. \
             Удалённые данные остаются в резервных копиях до 14 дней при штатной работе \
             резервного копирования, а в архиве переноса со старой версии бота — до 30 дней \
             после переноса."
        }
        Key::ForgetButtonExportCsv => "📤 Скачать CSV",
        Key::ForgetButtonExportJson => "📤 Скачать JSON",
        Key::ForgetButtonConfirm => "🗑 Да, удалить всё",
        Key::ForgetDone => "Все данные этого чата удалены.",
        Key::ForgetNothing => "Для этого чата нет сохранённых данных.",
        // --- offsets, age, template, upcoming, search, onboarding ---
        Key::ReminderAgeOne => "{age} год",
        Key::ReminderAgeFew => "{age} года",
        Key::ReminderAgeMany => "{age} лет",
        Key::SettingsOffsetsLine => "Напоминать: {offsets}",
        Key::OffsetDay0 => "в день рождения",
        Key::OffsetDay1 => "за 1 день",
        Key::OffsetDay3 => "за 3 дня",
        Key::OffsetDay7 => "за 7 дней",
        Key::OffsetButton0 => "В день рождения",
        Key::OffsetButton1 => "За 1 день",
        Key::OffsetButton3 => "За 3 дня",
        Key::OffsetButton7 => "За 7 дней",
        Key::SettingsOffsetLast => {
            "Нужен хотя бы один вариант. Чтобы совсем выключить напоминания, \
             нажмите «Выключить напоминания»."
        }
        Key::SettingsTemplateStandard => "Текст поздравления: стандартный",
        Key::SettingsTemplateCustom => "Текст поздравления: свой",
        Key::SettingsButtonTemplate => "✏️ Текст поздравления",
        Key::TemplateTitle => "✏️ Текст поздравления",
        Key::TemplateCurrentStandard => "Сейчас используется стандартный текст.",
        Key::TemplateCurrentCustom => "Сейчас используется свой текст:",
        Key::TemplatePreviewHeader => "Так будет выглядеть напоминание:",
        Key::TemplateHelp => {
            "Чтобы изменить текст, пришлите новый (до 1000 символов) в ответ на это сообщение. \
             Подстановки: {names} — все именинники, {name} — имя, {username} — @username, \
             {age} — возраст (если известен год)."
        }
        Key::TemplateButtonReset => "↩️ Сбросить",
        Key::TemplateSaved => "Текст поздравления сохранён.",
        Key::TemplateResetDone => "Восстановлен стандартный текст.",
        Key::TemplateErrEmpty => "Текст пустой. Пришлите текст поздравления.",
        Key::TemplateErrTooLong => "Текст длиннее {max} символов. Сократите его и пришлите снова.",
        Key::TemplateErrForbiddenChar => {
            "В тексте есть служебные или невидимые символы. Уберите их и пришлите снова."
        }
        Key::TemplateErrUnknownPlaceholder => {
            "В тексте неизвестная подстановка в фигурных скобках. \
             Доступны: {names}, {name}, {username}, {age}."
        }
        Key::TemplateErrTooManyPlaceholders => "Слишком много подстановок: не больше {max}.",
        Key::TemplateErrRepeatedNames => "Подстановка {names} может встречаться только один раз.",
        Key::TemplateErrNamesInPerPerson => {
            "Подстановку {names} нельзя сочетать с {name}, {username} и {age}: \
             используйте либо список всех именинников, либо текст для каждого."
        }
        Key::TemplateSampleName => "Иван Иванов",
        Key::TemplateSampleSecondName => "Мария",
        Key::UpcomingTitle => "🎂 Ближайшие дни рождения",
        Key::UpcomingEmpty => "Записей с датами пока нет.",
        Key::UpcomingToday => "сегодня",
        Key::UpcomingTomorrow => "завтра",
        Key::UpcomingInDaysOne => "через {days} день",
        Key::UpcomingInDaysFew => "через {days} дня",
        Key::UpcomingInDaysMany => "через {days} дней",
        Key::UpcomingRefresh => "🔄 Обновить",
        Key::FindUsage => "Напишите, что искать: /find Иван или /find @ivan",
        Key::FindTitle => "🔍 Поиск «{query}»",
        Key::FindNothing => "Ничего не найдено.",
        Key::FindMore => "Показаны первые {count}. Уточните запрос, чтобы найти остальные.",
        Key::OnboardingText => {
            "Привет! Я напоминаю о днях рождения в этом чате.\n\
             Добавьте первую запись одной строкой: /add Имя, ДД.ММ — например, \
             /add Иван Иванов, 18.03. Можно загрузить список файлом или сначала выбрать \
             время в настройках.\n\
             Управлять ботом могут администраторы чата."
        }
        // --- other texts ---
        Key::ForgetPromptExportHint => "Перед удалением можно скачать экспорт.",
        Key::ImportTemplateSampleName1 => "Иван Иванов",
        Key::ImportTemplateSampleName2 => "Анна-Мария",
        Key::TzOther => "Другая…",
        Key::SettingsTimezoneOtherPrompt => {
            "Ответьте на это сообщение названием часового пояса: имя IANA, например \
             Asia/Tbilisi, или смещение, например UTC+4 или UTC+5:30."
        }
    }
}
