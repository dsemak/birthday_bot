//! Upcoming birthdays: `/upcoming` and the button `v1:up`.
//!
//! Group members may read this screen, so it shows neither usernames nor
//! ages, and the menu button only to managers. `needs_review` records are
//! never listed. Nothing here logs names or dates.

use chrono::{DateTime, Datelike, NaiveDate, Utc};
use teloxide::types::{ChatId, Message};

use super::card;
use super::list::{LINE_NAME_GRAPHEMES, LINE_NAME_MAX_UTF16};
use crate::auth::actor::{actor_from_message, chat_kind};
use crate::auth::{Actor, ChatKind};
use crate::domain::Feb29Policy;
use crate::error::{AppError, UserError};
use crate::handlers::callbacks::{manage_status, show_screen, Checked, ManageStatus, Press};
use crate::handlers::{Ctx, Deps};
use crate::i18n::{self, Key, Lang};
use crate::schedule::message::{plural, Plural};
use crate::schedule::occurrence_date;
use crate::storage::birthdays::{Birthday, BirthdayStatus};
use crate::storage::{BirthdayRepository, ChatRepository, Storage, Transaction};
use crate::telegram::{CallbackData, Html, InlineKeyboard, SendOptions};

/// Number of birthdays shown.
const UPCOMING_COUNT: usize = 5;

/// One upcoming birthday.
struct UpcomingEntry {
    /// The record.
    pub record: Birthday,
    /// Next date it is observed on, today included.
    pub date: NaiveDate,
    /// Days from today to `date`.
    pub days: u32,
}

impl std::fmt::Debug for UpcomingEntry {
    // No names or dates: they are personal data and must not reach logs.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpcomingEntry")
            .field("id", &self.record.id)
            .field("days", &self.days)
            .finish_non_exhaustive()
    }
}

/// Handles `v1:up`: the screen in place of the pressed message.
///
/// # Errors
///
/// Storage and Telegram failures; [`UserError::StaleButton`] for a button of
/// another flow.
pub async fn on_callback<S: Storage>(
    ctx: &Ctx<S>,
    press: &Press<'_>,
    data: CallbackData,
    _checked: Checked,
) -> Result<(), AppError> {
    if data != CallbackData::Upcoming {
        return Err(AppError::User(UserError::StaleButton));
    }
    let entries = load_entries(&ctx.deps, press.chat).await?;
    let lang = ctx.lang().await;
    let has_menu_button = is_manager(ctx, press.chat, press.kind, &press.actor).await;
    let (text, keyboard) = upcoming_screen(lang, &entries, has_menu_button);
    show_screen(ctx, press, &text, keyboard).await?;
    tracing::debug!(
        event = "upcoming_shown",
        count = entries.len(),
        "upcoming birthdays shown"
    );
    Ok(())
}

/// `/upcoming`: the screen as a new message.
///
/// # Errors
///
/// Storage and Telegram failures.
pub async fn upcoming_command<S: Storage>(ctx: &Ctx<S>, message: &Message) -> Result<(), AppError> {
    let entries = load_entries(&ctx.deps, message.chat.id).await?;
    let lang = ctx.lang().await;
    let kind = chat_kind(&message.chat);
    let has_menu_button =
        is_manager(ctx, message.chat.id, kind, &actor_from_message(message)).await;
    let (text, keyboard) = upcoming_screen(lang, &entries, has_menu_button);
    let options = SendOptions::new().keyboard(keyboard);
    let options = match kind {
        ChatKind::Private => options,
        ChatKind::Group | ChatKind::Supergroup | ChatKind::Channel => options.reply_to(message.id),
    };
    ctx.deps
        .telegram
        .send_text(message.chat.id, &text, options)
        .await
        .map(|_| ())
        .map_err(|error| AppError::internal("flows.upcoming.send", error))?;
    tracing::debug!(
        event = "upcoming_shown",
        count = entries.len(),
        "upcoming birthdays shown"
    );
    Ok(())
}

/// Whether `actor` manages `chat`, from the role cache filled by this
/// update's authorization.
async fn is_manager<S: Storage>(ctx: &Ctx<S>, chat: ChatId, kind: ChatKind, actor: &Actor) -> bool {
    manage_status(ctx, chat, kind, actor).await == ManageStatus::Manager
}

/// The [`UPCOMING_COUNT`] nearest `ok` birthdays of `chat`, in one snapshot.
///
/// # Errors
///
/// Storage failures.
async fn load_entries<S: Storage>(
    deps: &Deps<S>,
    chat: ChatId,
) -> Result<Vec<UpcomingEntry>, AppError> {
    let mut tx = deps.db.begin_read().await.map_err(AppError::from_storage)?;
    let (timezone, policy) = match tx.get_chat(chat.0).await.map_err(AppError::from_storage)? {
        Some(row) => (row.timezone, row.feb29_policy),
        None => (deps.chat_defaults.timezone, Feb29Policy::Feb28),
    };
    let today = local_today(deps.clock.now_utc(), timezone);
    let limit = u32::try_from(UPCOMING_COUNT).unwrap_or(u32::MAX);
    let mut records = tx
        .list_birthdays_page(chat.0, today, 0, limit)
        .await
        .map_err(AppError::from_storage)?;
    // 29.02 sorts by its own day in SQL, but in a non-leap year it is
    // observed on 28.02 or 01.03: take those records too and sort here.
    for record in tx
        .list_feb29_birthdays(chat.0)
        .await
        .map_err(AppError::from_storage)?
    {
        if !records.iter().any(|other| other.id == record.id) {
            records.push(record);
        }
    }
    Transaction::commit(tx)
        .await
        .map_err(AppError::from_storage)?;
    Ok(select_upcoming(records, today, policy))
}

fn local_today(now: DateTime<Utc>, timezone: chrono_tz::Tz) -> NaiveDate {
    now.with_timezone(&timezone).date_naive()
}

/// Orders `records` by the next observed date (then name key and id) and
/// keeps the first [`UPCOMING_COUNT`].
fn select_upcoming(
    records: Vec<Birthday>,
    today: NaiveDate,
    policy: Feb29Policy,
) -> Vec<UpcomingEntry> {
    let mut entries: Vec<UpcomingEntry> = records
        .into_iter()
        .filter(|record| record.status == BirthdayStatus::Ok)
        .filter_map(|record| {
            let date = next_occurrence(&record, today, policy)?;
            let days = u32::try_from(date.signed_duration_since(today).num_days()).ok()?;
            Some(UpcomingEntry { record, date, days })
        })
        .collect();
    entries.sort_by(|a, b| {
        (a.days, &a.record.name_key, a.record.id).cmp(&(b.days, &b.record.name_key, b.record.id))
    });
    entries.truncate(UPCOMING_COUNT);
    entries
}

/// First date on or after `today` the record is observed on, with the
/// chat's 29.02 rule applied.
fn next_occurrence(record: &Birthday, today: NaiveDate, policy: Feb29Policy) -> Option<NaiveDate> {
    let (day, month) = (record.day?, record.month?);
    let this_year = occurrence_date(day, month, today.year(), policy)?;
    if this_year >= today {
        Some(this_year)
    } else {
        occurrence_date(day, month, today.year().checked_add(1)?, policy)
    }
}

/// Text and keyboard of the screen.
fn upcoming_screen(
    lang: Lang,
    entries: &[UpcomingEntry],
    has_menu_button: bool,
) -> (Html, InlineKeyboard) {
    let mut text = Html::bold(&i18n::t(lang, Key::UpcomingTitle, &[]));
    if entries.is_empty() {
        text = text.line(Html::text(&i18n::t(lang, Key::UpcomingEmpty, &[])));
    }
    for entry in entries {
        text = text.line(Html::text(&entry_line(lang, entry)));
    }
    let mut keyboard = InlineKeyboard::new().button(
        i18n::t(lang, Key::UpcomingRefresh, &[]),
        CallbackData::Upcoming,
    );
    if has_menu_button {
        keyboard = keyboard.button(i18n::t(lang, Key::BackToMenu, &[]), CallbackData::Menu);
    }
    (text, keyboard)
}

/// «Имя — DD.MM, через 3 дня».
fn entry_line(lang: Lang, entry: &UpcomingEntry) -> String {
    let name = card::short_name(&entry.record.name, LINE_NAME_GRAPHEMES, LINE_NAME_MAX_UTF16);
    format!(
        "{name} — {:02}.{:02}, {}",
        entry.date.day(),
        entry.date.month(),
        format_days_until(lang, entry.days)
    )
}

/// «сегодня», «завтра», «через N дней».
fn format_days_until(lang: Lang, days: u32) -> String {
    match days {
        0 => i18n::t(lang, Key::UpcomingToday, &[]),
        1 => i18n::t(lang, Key::UpcomingTomorrow, &[]),
        n => {
            let key = match plural(lang, n) {
                Plural::One => Key::UpcomingInDaysOne,
                Plural::Few => Key::UpcomingInDaysFew,
                Plural::Many => Key::UpcomingInDaysMany,
            };
            i18n::t(lang, key, &[("days", &n.to_string())])
        }
    }
}

#[cfg(test)]
mod tests {
    use teloxide::types::UserId;

    use super::*;
    use crate::domain::{BirthDate, BirthdaySource, DayMonth, PersonName};
    use crate::handlers::testkit::*;
    use crate::storage::birthdays::NewBirthday;
    use crate::telegram::{api::Markup, MemberStatus};

    const GROUP: i64 = -100_910;
    const ADMIN: u64 = 9_101;
    const MEMBER: u64 = 9_102;
    const OWNER: u64 = 9_103;

    fn record(name: &str, day: u32, month: u32) -> NewBirthday {
        NewBirthday::from_input(
            PersonName::from_stored(name.to_owned()),
            BirthDate::new(DayMonth::new(day, month).unwrap(), Some(1990), 2026).unwrap(),
            None,
            None,
            BirthdaySource::Input,
            None,
            now(),
        )
    }

    async fn seed(h: &Harness, chat: i64, records: &[NewBirthday]) {
        if h.chat_row(chat).await.is_none() {
            h.ensure_chat(chat).await;
        }
        let mut tx = h.deps.db.begin().await.unwrap();
        for new in records {
            tx.insert_birthday(chat, new, h.now()).await.unwrap();
        }
        tx.commit().await.unwrap();
    }

    fn roles(h: &Harness) {
        h.fake
            .set_member_status(ChatId(GROUP), UserId(ADMIN), MemberStatus::Administrator);
        h.fake
            .set_member_status(ChatId(GROUP), UserId(MEMBER), MemberStatus::Member);
    }

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    // The harness clock is 2026-01-01 12:00 UTC (15:00 in Moscow).

    #[tokio::test]
    async fn five_nearest_ok_records_without_needs_review() {
        let h = Harness::new().await;
        let mut review = record("Проверить Запись", 1, 1);
        review.day_month = None;
        review.review_reason = Some("date_invalid");
        seed(
            &h,
            GROUP,
            &[
                record("Декабрь", 31, 12),
                record("Сегодня", 1, 1),
                record("Завтра", 2, 1),
                record("Март", 3, 3),
                record("Февраль", 10, 2),
                record("Январь", 20, 1),
                review,
            ],
        )
        .await;
        let entries = load_entries(&h.deps, ChatId(GROUP)).await.unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.record.name.as_str()).collect();
        assert_eq!(names, ["Сегодня", "Завтра", "Январь", "Февраль", "Март"]);
        let (text, _) = upcoming_screen(Lang::Ru, &entries, false);
        let text = text.plain_text();
        assert!(text.contains("Сегодня — 01.01, сегодня"), "{text}");
        assert!(text.contains("Завтра — 02.01, завтра"), "{text}");
        assert!(text.contains("Январь — 20.01, через 19 дней"), "{text}");
        assert!(!text.contains("Проверить"), "{text}");
        assert!(!text.contains("Декабрь"), "{text}");
        assert!(!text.contains("1990") && !text.contains("36"), "{text}");
    }

    #[test]
    fn feb29_counts_on_the_observed_day() {
        let mk = |id: i64, name: &str, day: u8, month: u8| Birthday {
            id,
            chat_id: GROUP,
            name: PersonName::from_stored(name.to_owned()),
            name_key: name.to_lowercase(),
            day: Some(day),
            month: Some(month),
            year: None,
            source: BirthdaySource::Input,
            username: None,
            notes: None,
            status: BirthdayStatus::Ok,
            review_reason: None,
            warnings: Vec::new(),
            date_set_at: 0,
            created_by: None,
            created_at: 0,
            updated_at: 0,
        };
        let records = vec![mk(1, "b", 29, 2), mk(2, "a", 2, 3)];
        // 2027 is not a leap year: with `mar1` 29.02 is observed today.
        let entries = select_upcoming(records.clone(), d(2027, 3, 1), Feb29Policy::Mar1);
        assert_eq!(entries[0].record.id, 1);
        assert_eq!(entries[0].days, 0);
        assert_eq!(entries[0].date, d(2027, 3, 1));
        // With `feb28` it was yesterday: next year, the leap day itself.
        let entries = select_upcoming(records, d(2027, 3, 1), Feb29Policy::Feb28);
        assert_eq!(entries[0].record.id, 2);
        assert_eq!(entries[1].date, d(2028, 2, 29));
    }

    #[test]
    fn ru_and_en_day_forms() {
        assert_eq!(format_days_until(Lang::Ru, 0), "сегодня");
        assert_eq!(format_days_until(Lang::Ru, 1), "завтра");
        assert_eq!(format_days_until(Lang::Ru, 3), "через 3 дня");
        assert_eq!(format_days_until(Lang::Ru, 21), "через 21 день");
        assert_eq!(format_days_until(Lang::Ru, 11), "через 11 дней");
        assert_eq!(format_days_until(Lang::En, 3), "in 3 days");
    }

    #[tokio::test]
    async fn member_gets_answer_with_refresh_button_only() {
        let h = Harness::new().await;
        roles(&h);
        seed(&h, GROUP, &[record("Иван Иванов", 2, 1)]).await;
        h.run(message(1, group(GROUP), user(MEMBER), "/upcoming"))
            .await;
        let sent = h.fake.sent_to(ChatId(GROUP));
        assert_eq!(sent.len(), 1);
        assert!(
            sent[0].text.contains("Иван Иванов — 02.01, завтра"),
            "{}",
            sent[0].text
        );
        assert_eq!(
            sent[0].options.reply_to,
            Some(teloxide::types::MessageId(101))
        );
        let Markup::Inline(keyboard) = &sent[0].options.markup else {
            panic!("no keyboard");
        };
        let data: Vec<CallbackData> = keyboard.buttons().map(|b| b.data().clone()).collect();
        assert_eq!(data, vec![CallbackData::Upcoming]);
        h.fake.clear_records();
        h.run(callback(2, group(GROUP), MEMBER, "v1:up")).await;
        assert!(h.fake.sent_to(ChatId(GROUP)).is_empty());
        let answers = h.fake.callback_answers();
        assert_eq!(answers.len(), 1);
        assert!(!answers[0].alert, "{answers:?}");
        assert_eq!(h.fake.edits().len(), 1);
        // Reading wrote nothing.
        assert_eq!(h.count("change_log").await, 0);
    }

    #[tokio::test]
    async fn member_other_buttons_are_refused() {
        let h = Harness::new().await;
        roles(&h);
        h.run(callback(1, group(GROUP), MEMBER, "v1:list:0")).await;
        let answers = h.fake.callback_answers();
        assert!(answers[0].alert);
        assert_eq!(
            answers[0].text.as_deref(),
            Some(i18n::t(Lang::Ru, Key::AccessDenied, &[]).as_str())
        );
    }

    #[tokio::test]
    async fn admin_gets_menu_button_and_empty_chat_creates_no_row() {
        let h = Harness::new().await;
        roles(&h);
        h.run(message(1, group(GROUP), user(ADMIN), "/upcoming"))
            .await;
        let sent = h.fake.sent_to(ChatId(GROUP));
        assert!(sent[0]
            .text
            .contains(&i18n::t(Lang::Ru, Key::UpcomingEmpty, &[])));
        let Markup::Inline(keyboard) = &sent[0].options.markup else {
            panic!("no keyboard");
        };
        assert!(keyboard.buttons().any(|b| b.data() == &CallbackData::Menu));
        assert!(h.chat_row(GROUP).await.is_none());
    }

    #[tokio::test]
    async fn menu_button_upcoming_in_private_chat() {
        let h = Harness::new().await;
        let chat = i64::try_from(OWNER).unwrap();
        seed(&h, chat, &[record("Мария", 5, 1)]).await;
        h.run(callback(1, private(OWNER), OWNER, "v1:up")).await;
        let edits = h.fake.edits();
        assert_eq!(edits.len(), 1);
        assert!(
            edits[0].text.contains("Мария — 05.01, через 4 дня"),
            "{}",
            edits[0].text
        );
        let answers = h.fake.callback_answers();
        assert_ne!(
            answers[0].text.as_deref(),
            Some(i18n::t(Lang::Ru, Key::ButtonExpired, &[]).as_str())
        );
    }

    #[test]
    fn entry_debug_has_no_personal_data() {
        let entry = UpcomingEntry {
            record: Birthday {
                id: 1,
                chat_id: 1,
                name: PersonName::from_stored("Qwzxv".to_owned()),
                name_key: "qwzxv".to_owned(),
                day: Some(1),
                month: Some(2),
                year: None,
                source: BirthdaySource::Input,
                username: None,
                notes: None,
                status: BirthdayStatus::Ok,
                review_reason: None,
                warnings: Vec::new(),
                date_set_at: 0,
                created_by: None,
                created_at: 0,
                updated_at: 0,
            },
            date: d(2026, 2, 1),
            days: 3,
        };
        let debug = format!("{entry:?}");
        assert!(
            !debug.contains("Qwzxv") && !debug.contains("2026"),
            "{debug}"
        );
    }
}
