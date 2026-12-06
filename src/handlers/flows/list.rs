//! The list of records and the v1 alias `/remove`.
//!
//! Line numbers are only for the eye: buttons carry stable record ids, so a
//! list shifted by another admin's edit still opens the tapped record.
//! `needs_review` records sit in a block on top, not in the pages. Names are
//! cut so a page always fits one message, because it is edited in place.
//! Nothing here logs names, dates or record ids.

use teloxide::types::{ChatId, Message};

use super::card;
use super::help;
use crate::auth::actor::chat_kind;
use crate::auth::ChatKind;
use crate::error::{AppError, UserError};
use crate::handlers::callbacks::{show_screen, Checked, Press};
use crate::handlers::{Ctx, Deps};
use crate::i18n::{self, Key, Lang};
use crate::services::birthdays::{ListPage, PAGE_SIZE};
use crate::storage::birthdays::{Birthday, BirthdayStatus};
use crate::storage::Storage;
use crate::telegram::{CallbackData, Html, InlineButton, InlineKeyboard, SendOptions};

/// Longest name in a list line, in graphemes (longer ones end with `…`).
pub const LINE_NAME_GRAPHEMES: usize = 64;

/// Longest name in a list line, in UTF-16 units: bounds a page even for
/// names of very complex graphemes.
pub const LINE_NAME_MAX_UTF16: usize = 256;

/// Longest name on a record button, in graphemes.
pub const BUTTON_NAME_GRAPHEMES: usize = 32;

/// Longest name on a record button, in UTF-16 units.
pub const BUTTON_NAME_MAX_UTF16: usize = 64;

/// A list page and the record the «Исправить» button opens, if any.
struct ListView {
    /// The page.
    pub page: ListPage,
    /// Id of the first `needs_review` record, if any.
    pub fix_target: Option<i64>,
}

/// Handles `v1:list:<page>`: the page in place of the pressed message.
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
    match data {
        CallbackData::List { page } => show_list(ctx, press, page).await,
        _ => Err(AppError::User(UserError::StaleButton)),
    }
}

/// Shows page `page` (zero-based, clamped) in place of the pressed message.
///
/// # Errors
///
/// Storage and Telegram failures.
pub async fn show_list<S: Storage>(
    ctx: &Ctx<S>,
    press: &Press<'_>,
    page: u16,
) -> Result<(), AppError> {
    let view = load_view(&ctx.deps, press.chat, u32::from(page)).await?;
    let lang = ctx.lang().await;
    let (text, keyboard) = list_screen(lang, &view);
    show_screen(ctx, press, &text, keyboard).await
}

/// `/list`: the first page as a new message.
///
/// # Errors
///
/// Storage and Telegram failures.
pub async fn list_command<S: Storage>(ctx: &Ctx<S>, message: &Message) -> Result<(), AppError> {
    let view = load_view(&ctx.deps, message.chat.id, 0).await?;
    let lang = ctx.lang().await;
    let (text, keyboard) = list_screen(lang, &view);
    let options = SendOptions::new().keyboard(keyboard);
    let options = match chat_kind(&message.chat) {
        ChatKind::Private => options,
        ChatKind::Group | ChatKind::Supergroup | ChatKind::Channel => options.reply_to(message.id),
    };
    ctx.deps
        .telegram
        .send_text(message.chat.id, &text, options)
        .await
        .map(|_| ())
        .map_err(|error| AppError::internal("flows.list.send", error))?;
    tracing::debug!(event = "list_shown", page = 0, "list shown");
    Ok(())
}

/// The v1 alias `/remove`: the list, a "tap a record" hint and the one-time
/// alias hint.
///
/// # Errors
///
/// Storage and Telegram failures.
pub async fn remove_alias<S: Storage>(ctx: &Ctx<S>, message: &Message) -> Result<(), AppError> {
    list_command(ctx, message).await?;
    help::remove_hint(ctx).await?;
    help::alias_hint_once(ctx, message.chat.id).await
}

/// Reads page `page` of `chat` and the target of «Исправить».
///
/// # Errors
///
/// Storage failures.
async fn load_view<S: Storage>(
    deps: &Deps<S>,
    chat: ChatId,
    page: u32,
) -> Result<ListView, AppError> {
    let service = &deps.birthdays;
    let list_page = service
        .list_page(chat.0, page, deps.clock.now_utc())
        .await?;
    let fix_target = if list_page.needs_review > 0 {
        service
            .list_needs_review(chat.0, 0)
            .await?
            .records
            .first()
            .map(|record| record.id)
    } else {
        None
    };
    Ok(ListView {
        page: list_page,
        fix_target,
    })
}

/// Zero-based page that currently contains `record`; 0 for a `needs_review`
/// or missing record. Reads at most every page of the chat.
///
/// # Errors
///
/// Storage failures.
pub async fn find_record_page<S: Storage>(
    deps: &Deps<S>,
    chat: ChatId,
    record: &Birthday,
) -> Result<u16, AppError> {
    if record.status != BirthdayStatus::Ok {
        return Ok(0);
    }
    let now = deps.clock.now_utc();
    let mut page = 0u32;
    loop {
        let found = deps.birthdays.list_page(chat.0, page, now).await?;
        if found.records.iter().any(|other| other.id == record.id) {
            return Ok(page_index(found.page));
        }
        let has_no_further_page = found.page != page || page.saturating_add(1) >= found.page_count;
        if has_no_further_page {
            return Ok(0);
        }
        page += 1;
    }
}

/// A service page index as the `<page>` of a callback.
fn page_index(page: u32) -> u16 {
    u16::try_from(page).unwrap_or(u16::MAX)
}

/// Text and keyboard of a list page.
fn list_screen(lang: Lang, view: &ListView) -> (Html, InlineKeyboard) {
    let page = &view.page;
    let shown = page.page.saturating_add(1).to_string();
    let pages = page.page_count.to_string();
    let mut text = Html::bold(&i18n::t(
        lang,
        Key::ListTitle,
        &[("page", &shown), ("pages", &pages)],
    ));
    if page.needs_review > 0 {
        let count = page.needs_review.to_string();
        text = text.line(Html::text(&i18n::t(
            lang,
            Key::ListNeedsReview,
            &[("count", &count)],
        )));
    }
    let mut keyboard = InlineKeyboard::new();
    if let Some(id) = view.fix_target {
        keyboard = keyboard.button(
            i18n::t(lang, Key::ListFix, &[]),
            CallbackData::Card {
                id,
                page: page_index(page.page),
            },
        );
    }
    if page.records.is_empty() {
        text = text
            .line(Html::new())
            .line(Html::text(&i18n::t(lang, Key::ListEmpty, &[])));
        keyboard = keyboard.button(i18n::t(lang, Key::MenuAdd, &[]), CallbackData::Add);
    } else {
        text = text.line(Html::new());
        let first = u64::from(page.page) * u64::from(PAGE_SIZE) + 1;
        for (offset, record) in (0u64..).zip(&page.records) {
            let number = (first + offset).to_string();
            text = text.line(record_line(&number, record));
            let label = format!(
                "{number}. {}",
                card::short_name(&record.name, BUTTON_NAME_GRAPHEMES, BUTTON_NAME_MAX_UTF16)
            );
            keyboard = keyboard.button(
                label,
                CallbackData::Card {
                    id: record.id,
                    page: page_index(page.page),
                },
            );
        }
    }
    let mut nav = Vec::new();
    if page.page > 0 {
        nav.push(InlineButton::new(
            i18n::t(lang, Key::ListPrev, &[]),
            CallbackData::List {
                page: page_index(page.page - 1),
            },
        ));
    }
    if page.page.saturating_add(1) < page.page_count {
        nav.push(InlineButton::new(
            i18n::t(lang, Key::ListNext, &[]),
            CallbackData::List {
                page: page_index(page.page.saturating_add(1)),
            },
        ));
    }
    keyboard = keyboard
        .row(nav)
        .button(i18n::t(lang, Key::BackToMenu, &[]), CallbackData::Menu);
    (text, keyboard)
}

/// `N. Name — DD.MM`, the name cut for the list.
fn record_line(number: &str, record: &Birthday) -> Html {
    let name = card::short_name(&record.name, LINE_NAME_GRAPHEMES, LINE_NAME_MAX_UTF16);
    Html::text(&format!(
        "{number}. {name} — {}",
        card::day_month_label(record)
    ))
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use teloxide::types::{ChatId, MessageId, UserId};

    use super::*;
    use crate::domain::{BirthDate, BirthdaySource, DayMonth, PersonName};
    use crate::handlers::testkit::*;
    use crate::storage::birthdays::NewBirthday;
    use crate::storage::{BirthdayRepository, Storage, Transaction as _};
    use crate::telegram::callback::MAX_CALLBACK_DATA_LEN;
    use crate::telegram::{api::Markup, MemberStatus};

    const GROUP: i64 = -100_700;
    const ADMIN: u64 = 3_001;
    const MEMBER: u64 = 3_002;
    const OWNER: u64 = 3_003;

    fn owner_chat() -> i64 {
        i64::try_from(OWNER).unwrap()
    }

    fn roles(h: &Harness) {
        h.fake
            .set_member_status(ChatId(GROUP), UserId(ADMIN), MemberStatus::Administrator);
        h.fake
            .set_member_status(ChatId(GROUP), UserId(MEMBER), MemberStatus::Member);
    }

    fn record(name: &str, day: u32, month: u32) -> NewBirthday {
        NewBirthday::from_input(
            PersonName::from_stored(name.to_owned()),
            BirthDate::new(DayMonth::new(day, month).unwrap(), None, 2026).unwrap(),
            None,
            None,
            BirthdaySource::Input,
            None,
            now(),
        )
    }

    fn review(name: &str) -> NewBirthday {
        let mut new = record(name, 1, 1);
        new.day_month = None;
        new.review_reason = Some("date_invalid");
        new
    }

    async fn seed(h: &Harness, chat: i64, records: &[NewBirthday]) -> Vec<i64> {
        if h.chat_row(chat).await.is_none() {
            h.ensure_chat(chat).await;
        }
        let mut tx = h.deps.db.begin().await.unwrap();
        let mut ids = Vec::new();
        for new in records {
            ids.push(tx.insert_birthday(chat, new, h.now()).await.unwrap());
        }
        tx.commit().await.unwrap();
        ids
    }

    fn card_ids(keyboard: &InlineKeyboard) -> Vec<i64> {
        keyboard
            .buttons()
            .filter_map(|button| match button.data() {
                CallbackData::Card { id, .. } => Some(*id),
                _ => None,
            })
            .collect()
    }

    fn data(keyboard: &InlineKeyboard) -> Vec<String> {
        keyboard
            .buttons()
            .map(|button| button.data().encode())
            .collect()
    }

    #[tokio::test]
    async fn five_hundred_records_page_through_completely_within_4096() {
        let h = Harness::new().await;
        let records: Vec<NewBirthday> = (0..500u32)
            .map(|i| record(&format!("Персона {i:03}"), i % 28 + 1, i % 12 + 1))
            .collect();
        let ids = seed(&h, GROUP, &records).await;
        let first = load_for(&h, GROUP, 0).await;
        assert_eq!(first.page.page_count, 50);
        let mut seen = HashSet::new();
        for page in 0..first.page.page_count {
            let view = load_for(&h, GROUP, page).await;
            let (text, keyboard) = list_screen(Lang::Ru, &view);
            assert!(text.utf16_len() <= 4096, "page {page}");
            assert!(text
                .plain_text()
                .starts_with(&format!("📋 Дни рождения (стр. {}/50)", page + 1)));
            for id in card_ids(&keyboard) {
                assert!(seen.insert(id), "a record on two pages");
            }
            for encoded in data(&keyboard) {
                assert!(encoded.len() <= MAX_CALLBACK_DATA_LEN);
            }
        }
        assert_eq!(seen, ids.into_iter().collect::<HashSet<_>>());
    }

    #[tokio::test]
    async fn page_with_longest_legacy_names_fits_4096() {
        let h = Harness::new().await;
        // Ten legacy names of 300 family emoji (each 11 UTF-16 units).
        let long = "👨‍👩‍👧‍👦".repeat(300);
        let records: Vec<NewBirthday> = (0..10).map(|_| record(&long, 1, 2)).collect();
        seed(&h, GROUP, &records).await;
        let mut review_record = review(&long);
        review_record.review_reason = Some("name_too_long");
        seed(&h, GROUP, &[review_record]).await;
        let view = load_for(&h, GROUP, 0).await;
        let (text, keyboard) = list_screen(Lang::Ru, &view);
        assert!(text.utf16_len() <= 4096, "{}", text.utf16_len());
        for button in keyboard.buttons() {
            assert!(button.label().encode_utf16().count() <= BUTTON_NAME_MAX_UTF16 + 8);
        }
        assert!(text.plain_text().contains('…'));
    }

    async fn load_for(h: &Harness, chat: i64, page: u32) -> ListView {
        let list = h
            .deps
            .birthdays
            .list_page(chat, page, h.now())
            .await
            .unwrap();
        let fix_target = h
            .deps
            .birthdays
            .list_needs_review(chat, 0)
            .await
            .unwrap()
            .records
            .first()
            .map(|r| r.id);
        ListView {
            page: list,
            fix_target,
        }
    }

    // --- Sorting ------------------------------------------------------------------

    #[tokio::test]
    async fn order_is_nearest_first_and_stable() {
        let h = Harness::new().await;
        // The fake clock is 2026-01-01 12:00 UTC, Moscow: 1 January.
        let ids = seed(
            &h,
            GROUP,
            &[
                record("Борис", 14, 3),
                record("Вера", 31, 12),
                record("Анна", 2, 1),
                record("Глеб", 1, 1),
                record("Алла", 2, 1),
            ],
        )
        .await;
        let first = list_screen(Lang::Ru, &load_for(&h, GROUP, 0).await);
        let second = list_screen(Lang::Ru, &load_for(&h, GROUP, 0).await);
        assert_eq!(first, second, "same data, same screen");
        assert_eq!(
            card_ids(&first.1),
            vec![ids[3], ids[4], ids[2], ids[0], ids[1]]
        );
        let text = first.0.plain_text();
        assert!(text.contains("1. Глеб — 01.01"), "{text}");
        assert!(text.contains("2. Алла — 02.01"), "{text}");
        assert!(text.contains("5. Вера — 31.12"), "{text}");
    }

    // --- Numbering from 1, ids in buttons -------------------------------------------

    #[tokio::test]
    async fn numbering_starts_at_one_and_buttons_carry_ids() {
        let h = Harness::new().await;
        let records: Vec<NewBirthday> = (0..12u32)
            .map(|i| record(&format!("Имя{i:02}"), i + 1, 5))
            .collect();
        let ids = seed(&h, GROUP, &records).await;
        let (text, keyboard) = list_screen(Lang::Ru, &load_for(&h, GROUP, 1).await);
        let text = text.plain_text();
        assert!(text.contains("11. Имя10 — 11.05"), "{text}");
        assert!(text.contains("12. Имя11 — 12.05"), "{text}");
        assert!(!text.contains("\n1. "), "{text}");
        let buttons: Vec<_> = keyboard.buttons().collect();
        assert_eq!(buttons[0].label(), "11. Имя10");
        assert_eq!(
            buttons[0].data(),
            &CallbackData::Card {
                id: ids[10],
                page: 1
            }
        );
        // The number is never part of the callback data.
        assert_eq!(buttons[0].data().encode(), format!("v1:card:{}:1", ids[10]));
    }

    #[tokio::test]
    async fn navigation_buttons_only_where_a_page_exists() {
        let h = Harness::new().await;
        let records: Vec<NewBirthday> = (0..25u32)
            .map(|i| record(&format!("Имя{i:02}"), i + 1, 6))
            .collect();
        seed(&h, GROUP, &records).await;
        let nav = |keyboard: &InlineKeyboard| -> Vec<String> {
            data(keyboard)
                .into_iter()
                .filter(|d| d.starts_with("v1:list:"))
                .collect()
        };
        let (_, first) = list_screen(Lang::Ru, &load_for(&h, GROUP, 0).await);
        assert_eq!(nav(&first), vec!["v1:list:1"]);
        let (_, middle) = list_screen(Lang::Ru, &load_for(&h, GROUP, 1).await);
        assert_eq!(nav(&middle), vec!["v1:list:0", "v1:list:2"]);
        let (text, last) = list_screen(Lang::Ru, &load_for(&h, GROUP, 2).await);
        assert_eq!(nav(&last), vec!["v1:list:1"]);
        assert!(text.plain_text().starts_with("📋 Дни рождения (стр. 3/3)"));
        assert_eq!(data(&last).last().map(String::as_str), Some("v1:menu"));
    }

    // --- needs_review block -----------------------------------------------------------

    #[tokio::test]
    async fn needs_review_block_on_top_with_fix_button() {
        let h = Harness::new().await;
        let ok = seed(&h, GROUP, &[record("Анна", 3, 3)]).await;
        let bad = seed(&h, GROUP, &[review("Битая"), review("Ещё")]).await;
        let (text, keyboard) = list_screen(Lang::Ru, &load_for(&h, GROUP, 0).await);
        let lines: Vec<String> = text.plain_text().lines().map(str::to_owned).collect();
        assert_eq!(
            lines[1],
            i18n::t(Lang::Ru, Key::ListNeedsReview, &[("count", "2")])
        );
        assert!(!text.plain_text().contains("Битая"));
        let buttons: Vec<_> = keyboard.buttons().collect();
        assert_eq!(buttons[0].label(), i18n::t(Lang::Ru, Key::ListFix, &[]));
        assert_eq!(
            buttons[0].data(),
            &CallbackData::Card {
                id: bad[0],
                page: 0
            }
        );
        assert_eq!(card_ids(&keyboard), vec![bad[0], ok[0]]);
    }

    #[tokio::test]
    async fn only_needs_review_records_shows_block_and_empty_list() {
        let h = Harness::new().await;
        let bad = seed(&h, GROUP, &[review("Битая")]).await;
        let (text, keyboard) = list_screen(Lang::Ru, &load_for(&h, GROUP, 0).await);
        let text = text.plain_text();
        assert!(text.contains(&i18n::t(Lang::Ru, Key::ListEmpty, &[])));
        assert!(text.contains(&i18n::t(Lang::Ru, Key::ListNeedsReview, &[("count", "1")])));
        assert_eq!(card_ids(&keyboard), vec![bad[0]]);
    }

    #[test]
    fn empty_list_offers_add_and_menu() {
        let view = ListView {
            page: ListPage {
                records: Vec::new(),
                page: 0,
                page_count: 1,
                total: 0,
                needs_review: 0,
            },
            fix_target: None,
        };
        let (text, keyboard) = list_screen(Lang::En, &view);
        assert_eq!(
            text.plain_text(),
            format!(
                "{}\n\n{}",
                i18n::t(Lang::En, Key::ListTitle, &[("page", "1"), ("pages", "1")]),
                i18n::t(Lang::En, Key::ListEmpty, &[])
            )
        );
        assert_eq!(data(&keyboard), vec!["v1:add", "v1:menu"]);
    }

    #[test]
    fn names_in_list_are_escaped() {
        let view = ListView {
            page: ListPage {
                records: vec![Birthday {
                    id: 7,
                    chat_id: GROUP,
                    name: PersonName::from_stored("<b>Ann</b> & Co".to_owned()),
                    name_key: "x".to_owned(),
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
                }],
                page: 0,
                page_count: 1,
                total: 1,
                needs_review: 0,
            },
            fix_target: None,
        };
        let (text, _) = list_screen(Lang::Ru, &view);
        assert!(text
            .render()
            .contains("1. &lt;b&gt;Ann&lt;/b&gt; &amp; Co — 01.02"));
    }

    // --- Through the handler tree -------------------------------------------------

    #[tokio::test]
    async fn list_command_in_group_replies_with_first_page() {
        let h = Harness::new().await;
        roles(&h);
        let ids = seed(&h, GROUP, &[record("Анна", 3, 3)]).await;
        h.run(message(1, group(GROUP), user(ADMIN), "/list")).await;
        let sent = h.fake.sent_to(ChatId(GROUP));
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].options.reply_to, Some(MessageId(101)));
        let Markup::Inline(keyboard) = &sent[0].options.markup else {
            panic!("no keyboard");
        };
        assert_eq!(card_ids(keyboard), ids);
        assert!(sent[0].text.contains("1. Анна — 03.03"));
    }

    #[tokio::test]
    async fn member_gets_no_list() {
        let h = Harness::new().await;
        roles(&h);
        seed(&h, GROUP, &[record("Анна", 3, 3)]).await;
        h.run(message(1, group(GROUP), user(MEMBER), "/list")).await;
        let sent = h.fake.sent_to(ChatId(GROUP));
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].text, i18n::t(Lang::Ru, Key::AccessDenied, &[]));
        h.run(callback(2, group(GROUP), MEMBER, "v1:list:0")).await;
        assert!(h.fake.edits().is_empty());
    }

    #[tokio::test]
    async fn list_button_edits_the_same_message_and_clamps_the_page() {
        let h = Harness::new().await;
        roles(&h);
        let records: Vec<NewBirthday> = (0..11u32)
            .map(|i| record(&format!("Имя{i:02}"), i + 1, 7))
            .collect();
        seed(&h, GROUP, &records).await;
        h.run(callback(1, group(GROUP), ADMIN, "v1:list:99")).await;
        let edits = h.fake.edits();
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].message_id, MessageId(5));
        assert!(edits[0].text.starts_with("📋 Дни рождения (стр. 2/2)"));
        assert!(h.fake.sent().is_empty());
    }

    #[tokio::test]
    async fn list_in_chat_without_row_writes_nothing() {
        let h = Harness::new().await;
        h.run(message(1, private(OWNER), user(OWNER), "/list"))
            .await;
        let sent = h.fake.sent_to(ChatId(owner_chat()));
        assert_eq!(sent.len(), 1);
        assert!(sent[0]
            .text
            .contains(&i18n::t(Lang::Ru, Key::ListEmpty, &[])));
        assert!(h.chat_row(owner_chat()).await.is_none());
    }

    // --- /remove ------------------------------------------------------------------

    #[tokio::test]
    async fn remove_alias_shows_list_with_hint_and_one_time_alias_hint() {
        let h = Harness::new().await;
        seed(&h, owner_chat(), &[record("Анна", 3, 3)]).await;
        h.run(message(1, private(OWNER), user(OWNER), "/remove"))
            .await;
        let texts: Vec<String> = h
            .fake
            .sent_to(ChatId(owner_chat()))
            .into_iter()
            .map(|m| m.text)
            .collect();
        assert_eq!(texts.len(), 3, "{texts:?}");
        assert!(texts[0].contains("1. Анна — 03.03"));
        assert_eq!(texts[1], i18n::t(Lang::Ru, Key::AliasRemoveHint, &[]));
        assert_eq!(texts[2], i18n::t(Lang::Ru, Key::AliasHint, &[]));
        h.fake.clear_records();
        h.run(message(2, private(OWNER), user(OWNER), "/remove"))
            .await;
        assert_eq!(h.fake.sent_to(ChatId(owner_chat())).len(), 2);
    }

    #[tokio::test]
    async fn remove_alias_needs_admin_in_group() {
        let h = Harness::new().await;
        roles(&h);
        h.run(message(1, group(GROUP), user(MEMBER), "/remove"))
            .await;
        let sent = h.fake.sent_to(ChatId(GROUP));
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].text, i18n::t(Lang::Ru, Key::AccessDenied, &[]));
    }

    // --- find_record_page -----------------------------------------------------------

    #[tokio::test]
    async fn find_record_page_finds_the_page_of_a_record() {
        let h = Harness::new().await;
        let records: Vec<NewBirthday> = (0..23u32)
            .map(|i| record(&format!("Имя{i:02}"), i + 1, 8))
            .collect();
        let ids = seed(&h, GROUP, &records).await;
        let bad = seed(&h, GROUP, &[review("Битая")]).await;
        let get = |id| {
            let db = h.deps.db.clone();
            async move {
                let mut conn = db.session().await.unwrap();
                conn.get_birthday(GROUP, id).await.unwrap().unwrap()
            }
        };
        let chat = ChatId(GROUP);
        assert_eq!(
            find_record_page(&h.deps, chat, &get(ids[22]).await)
                .await
                .unwrap(),
            2
        );
        assert_eq!(
            find_record_page(&h.deps, chat, &get(ids[10]).await)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            find_record_page(&h.deps, chat, &get(ids[0]).await)
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            find_record_page(&h.deps, chat, &get(bad[0]).await)
                .await
                .unwrap(),
            0
        );
    }
}
