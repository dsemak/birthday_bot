//! Search: `/find <query>`.
//!
//! Needs `Export` like the list, because it discloses records. Results are
//! capped with a "refine the query" note: the query is personal data and
//! does not fit in callback data, so there is no page button. Nothing here
//! logs the query or names.

use teloxide::types::Message;
use unicode_segmentation::UnicodeSegmentation;

use super::card;
use super::list::{
    BUTTON_NAME_GRAPHEMES, BUTTON_NAME_MAX_UTF16, LINE_NAME_GRAPHEMES, LINE_NAME_MAX_UTF16,
};
use crate::auth::actor::chat_kind;
use crate::auth::ChatKind;
use crate::domain::is_always_invisible;
use crate::error::AppError;
use crate::handlers::Ctx;
use crate::i18n::{self, Key, Lang};
use crate::services::birthdays::{SearchPage, PAGE_SIZE};
use crate::storage::birthdays::{Birthday, BirthdayStatus};
use crate::storage::Storage;
use crate::telegram::{CallbackData, Html, InlineKeyboard, SendOptions};

/// Longest query echoed in the title, in graphemes.
const QUERY_ECHO_GRAPHEMES: usize = 32;

/// Marker of a `needs_review` record, the same in every language.
const NEEDS_REVIEW_MARK: &str = "⚠️ ";

/// `/find <query>` after the rights check.
///
/// # Errors
///
/// [`InputError::TooLong`](crate::domain::InputError::TooLong) for a too long
/// query; storage and Telegram failures.
pub async fn find_command<S: Storage>(
    ctx: &Ctx<S>,
    message: &Message,
    query: &str,
) -> Result<(), AppError> {
    let lang = ctx.lang().await;
    let query = query.trim();
    let text_and_keyboard = if query.is_empty() {
        (Html::text(&i18n::t(lang, Key::FindUsage, &[])), None)
    } else {
        let page = ctx
            .deps
            .birthdays
            .search(message.chat.id.0, query, 0)
            .await?;
        tracing::debug!(
            event = "search_shown",
            count = page.records.len(),
            has_next = page.has_next,
            "search results shown"
        );
        let (text, keyboard) = search_screen(lang, query, &page);
        (text, Some(keyboard))
    };
    let (text, keyboard) = text_and_keyboard;
    let mut options = SendOptions::new();
    if let Some(keyboard) = keyboard {
        options = options.keyboard(keyboard);
    }
    let options = match chat_kind(&message.chat) {
        ChatKind::Private => options,
        ChatKind::Group | ChatKind::Supergroup | ChatKind::Channel => options.reply_to(message.id),
    };
    ctx.deps
        .telegram
        .send_text(message.chat.id, &text, options)
        .await
        .map(|_| ())
        .map_err(|error| AppError::internal("flows.search.send", error))
}

/// Text and keyboard of the results.
fn search_screen(lang: Lang, query: &str, page: &SearchPage) -> (Html, InlineKeyboard) {
    let echo = echo_query(query);
    let mut text = Html::bold(&i18n::t(lang, Key::FindTitle, &[("query", &echo)]));
    let mut keyboard = InlineKeyboard::new();
    if page.records.is_empty() {
        text = text.line(Html::text(&i18n::t(lang, Key::FindNothing, &[])));
    }
    for (number, record) in (1u32..).zip(&page.records) {
        text = text.line(Html::text(&record_line(number, record)));
        let label = format!(
            "{number}. {}",
            card::short_name(&record.name, BUTTON_NAME_GRAPHEMES, BUTTON_NAME_MAX_UTF16)
        );
        keyboard = keyboard.button(
            label,
            CallbackData::Card {
                id: record.id,
                page: 0,
            },
        );
    }
    if page.has_next {
        text = text.line(Html::new()).line(Html::text(&i18n::t(
            lang,
            Key::FindMore,
            &[("count", &PAGE_SIZE.to_string())],
        )));
    }
    keyboard = keyboard.button(i18n::t(lang, Key::BackToMenu, &[]), CallbackData::Menu);
    (text, keyboard)
}

/// «N. Имя — DD.MM», ⚠️ for a record that needs review.
fn record_line(number: u32, record: &Birthday) -> String {
    let mark = match record.status {
        BirthdayStatus::NeedsReview => NEEDS_REVIEW_MARK,
        BirthdayStatus::Ok => "",
    };
    let name = card::short_name(&record.name, LINE_NAME_GRAPHEMES, LINE_NAME_MAX_UTF16);
    format!("{number}. {mark}{name} — {}", card::day_month_label(record))
}

/// The query as echoed in the title: kept on one line and cut to
/// [`QUERY_ECHO_GRAPHEMES`] graphemes with `…`.
fn echo_query(query: &str) -> String {
    let clean: String = query
        .chars()
        .map(|c| {
            let is_line_breaking_or_invisible =
                c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') || is_always_invisible(c);
            if is_line_breaking_or_invisible {
                ' '
            } else {
                c
            }
        })
        .collect();
    let clean = clean.trim();
    let mut out = String::new();
    for (count, grapheme) in clean.graphemes(true).enumerate() {
        if count >= QUERY_ECHO_GRAPHEMES {
            out.push('…');
            break;
        }
        out.push_str(grapheme);
    }
    out
}

#[cfg(test)]
mod tests {
    use teloxide::types::{ChatId, UserId};

    use super::*;
    use crate::domain::{BirthDate, BirthdaySource, DayMonth, PersonName, Username};
    use crate::handlers::testkit::*;
    use crate::logging::LogFormat;
    use crate::storage::birthdays::NewBirthday;
    use crate::storage::{BirthdayRepository, Storage, Transaction as _};
    use crate::telegram::callback::MAX_CALLBACK_DATA_LEN;
    use crate::telegram::{api::Markup, MemberStatus};

    const GROUP: i64 = -100_920;
    const ADMIN: u64 = 9_201;
    const MEMBER: u64 = 9_202;

    fn record(name: &str, day: u32, month: u32, username: Option<&str>) -> NewBirthday {
        NewBirthday::from_input(
            PersonName::from_stored(name.to_owned()),
            BirthDate::new(DayMonth::new(day, month).unwrap(), None, 2026).unwrap(),
            username.map(|u| Username::parse(u).unwrap()),
            None,
            BirthdaySource::Input,
            None,
            now(),
        )
    }

    async fn seed(h: &Harness, records: &[NewBirthday]) {
        h.ensure_chat(GROUP).await;
        let mut tx = h.deps.db.begin().await.unwrap();
        for new in records {
            tx.insert_birthday(GROUP, new, h.now()).await.unwrap();
        }
        tx.commit().await.unwrap();
    }

    fn roles(h: &Harness) {
        h.fake
            .set_member_status(ChatId(GROUP), UserId(ADMIN), MemberStatus::Administrator);
        h.fake
            .set_member_status(ChatId(GROUP), UserId(MEMBER), MemberStatus::Member);
    }

    fn keyboard_of(sent: &crate::telegram::fake::SentMessage) -> InlineKeyboard {
        match &sent.options.markup {
            Markup::Inline(keyboard) => keyboard.clone(),
            other => panic!("no keyboard: {other:?}"),
        }
    }

    #[tokio::test]
    async fn finds_by_name_substring_case_insensitive_and_by_username() {
        let h = Harness::new().await;
        roles(&h);
        seed(
            &h,
            &[
                record("Иван Иванов", 18, 3, Some("ivan_iv")),
                record("Мария Иванова", 2, 4, None),
                record("Пётр", 5, 5, Some("petr_ivanovich")),
                record("Анна", 6, 6, None),
            ],
        )
        .await;
        h.run(message(1, group(GROUP), user(ADMIN), "/find ИВАН"))
            .await;
        let sent = h.fake.sent_to(ChatId(GROUP));
        assert_eq!(sent.len(), 1);
        let text = &sent[0].text;
        assert!(text.contains("1. Иван Иванов — 18.03"), "{text}");
        assert!(text.contains("2. Мария Иванова — 02.04"), "{text}");
        assert!(!text.contains("Анна"), "{text}");
        // Username search, with or without `@`; usernames are not shown.
        h.run(message(2, group(GROUP), user(ADMIN), "/find @petr_IV"))
            .await;
        let sent = h.fake.sent_to(ChatId(GROUP));
        assert!(sent[1].text.contains("1. Пётр — 05.05"), "{}", sent[1].text);
        assert!(!sent[1].text.contains("petr_ivanovich"), "{}", sent[1].text);
        assert_eq!(
            sent[1].options.reply_to,
            Some(teloxide::types::MessageId(102))
        );
        let ids: Vec<i64> = keyboard_of(&sent[0])
            .buttons()
            .filter_map(|b| match b.data() {
                CallbackData::Card { id, page: 0 } => Some(*id),
                _ => None,
            })
            .collect();
        assert_eq!(ids.len(), 2);
        assert!(h.fake.edits().is_empty());
    }

    #[tokio::test]
    async fn wildcards_match_literally() {
        let h = Harness::new().await;
        roles(&h);
        seed(
            &h,
            &[record("Иван", 1, 1, None), record("Мария", 2, 2, None)],
        )
        .await;
        for (id, query) in [(1, "/find %"), (2, "/find _")] {
            h.run(message(id, group(GROUP), user(ADMIN), query)).await;
        }
        for sent in h.fake.sent_to(ChatId(GROUP)) {
            assert!(
                sent.text
                    .contains(&i18n::t(Lang::Ru, Key::FindNothing, &[])),
                "{}",
                sent.text
            );
        }
    }

    #[tokio::test]
    async fn more_than_a_page_asks_to_refine() {
        let h = Harness::new().await;
        roles(&h);
        let records: Vec<NewBirthday> = (0..15u32)
            .map(|i| record(&format!("Персона {i:02}"), i % 28 + 1, 1, None))
            .collect();
        seed(&h, &records).await;
        h.run(message(1, group(GROUP), user(ADMIN), "/find персона"))
            .await;
        let sent = h.fake.sent_to(ChatId(GROUP));
        let text = &sent[0].text;
        assert!(text.contains("10. Персона 09"), "{text}");
        assert!(!text.contains("Персона 10"), "{text}");
        assert!(text.contains(&i18n::t(Lang::Ru, Key::FindMore, &[("count", "10")])));
        for button in keyboard_of(&sent[0]).buttons() {
            assert!(button.data().encode().len() <= MAX_CALLBACK_DATA_LEN);
        }
    }

    #[tokio::test]
    async fn needs_review_records_are_found_and_marked() {
        let h = Harness::new().await;
        roles(&h);
        let mut review = record("Сломанная Дата", 1, 1, None);
        review.day_month = None;
        review.review_reason = Some("date_invalid");
        seed(&h, &[review]).await;
        h.run(message(1, group(GROUP), user(ADMIN), "/find сломанная"))
            .await;
        let text = &h.fake.sent_to(ChatId(GROUP))[0].text;
        assert!(text.contains("1. ⚠️ Сломанная Дата"), "{text}");
    }

    #[tokio::test]
    async fn empty_query_explains_syntax_and_member_is_refused() {
        let h = Harness::new().await;
        roles(&h);
        h.run(message(1, group(GROUP), user(ADMIN), "/find   "))
            .await;
        let sent = h.fake.sent_to(ChatId(GROUP));
        assert_eq!(sent[0].text, i18n::t(Lang::Ru, Key::FindUsage, &[]));
        h.run(message(2, group(GROUP), user(MEMBER), "/find Иван"))
            .await;
        let sent = h.fake.sent_to(ChatId(GROUP));
        assert_eq!(sent[1].text, i18n::t(Lang::Ru, Key::AccessDenied, &[]));
        assert!(h.chat_row(GROUP).await.is_none());
    }

    #[tokio::test]
    async fn query_is_not_logged_and_echo_is_one_escaped_line() {
        let h = Harness::new().await;
        roles(&h);
        let (capture, _guard) = capture_logs(LogFormat::Text);
        h.run(message(
            1,
            group(GROUP),
            user(ADMIN),
            "/find <b>Zyxwvut</b>",
        ))
        .await;
        let logs = capture.contents();
        assert!(!logs.contains("Zyxwvut"), "{logs}");
        let sent = &h.fake.sent_to(ChatId(GROUP))[0];
        assert!(sent.html.contains("&lt;b&gt;Zyxwvut"), "{}", sent.html);
        assert_eq!(echo_query("a\u{202E}b\nc"), "a b c");
        assert_eq!(echo_query(&"я".repeat(40)), format!("{}…", "я".repeat(32)));
    }
}
