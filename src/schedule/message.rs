//! Text of a birthday reminder: one message per chat and slot, with sections
//! by distance from the reference date and an optional chat template.
//!
//! Every attempt of a delivery must pass the same reference date and items,
//! so a retry renders identical parts and skipping `parts_sent` stays valid.
//! Names are escaped and stripped of line breaks and invisible characters,
//! so a stored value cannot imitate a section header.

use std::fmt::Write as _;

use chrono::{DateTime, Datelike, NaiveDate, Utc};
use chrono_tz::Tz;

use crate::domain::{is_always_invisible, Placeholder, Template, TemplateValues};
use crate::i18n::{t, Key, Lang};
use crate::telegram::format::{split_message, Html, MAX_MESSAGE_UTF16};

/// One birthday of a delivery; borrows the stored strings.
#[derive(Clone, Copy)]
pub struct ReminderItem<'a> {
    /// Stored display name.
    pub name: &'a str,
    /// Stored username without `@`.
    pub username: Option<&'a str>,
    /// Birthday date in the slot's year, after the 29.02 rule.
    pub occurrence: NaiveDate,
    /// Age turned on `occurrence`, if the birth year is known.
    pub age: Option<u32>,
}

impl std::fmt::Debug for ReminderItem<'_> {
    /// Omits the name and username: they are personal data.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReminderItem")
            .field("occurrence", &self.occurrence)
            .field("has_username", &self.username.is_some())
            .field("has_age", &self.age.is_some())
            .finish_non_exhaustive()
    }
}

/// Occurrence date relative to the reference date; selects the header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum When {
    /// Two or more days ago (only with `catch_up_days` > 1).
    Past {
        /// Occurrence date.
        date: NaiveDate,
    },
    /// The day before: catch-up of a missed slot.
    Yesterday {
        /// Occurrence date.
        date: NaiveDate,
    },
    /// The reference date itself.
    Today,
    /// The next day.
    Tomorrow {
        /// Occurrence date.
        date: NaiveDate,
    },
    /// Two or more days ahead.
    InDays {
        /// Days from the reference date, at least 2.
        days: u32,
        /// Occurrence date.
        date: NaiveDate,
    },
}

impl When {
    #[must_use]
    pub fn of(occurrence: NaiveDate, reference: NaiveDate) -> Self {
        let delta = occurrence.signed_duration_since(reference).num_days();
        match delta {
            0 => When::Today,
            -1 => When::Yesterday { date: occurrence },
            1 => When::Tomorrow { date: occurrence },
            d if d < 0 => When::Past { date: occurrence },
            d => When::InDays {
                // Dates are at most a year apart; saturation only guards absurd input.
                days: u32::try_from(d).unwrap_or(u32::MAX),
                date: occurrence,
            },
        }
    }

    fn header(self, lang: Lang) -> String {
        match self {
            When::Today => t(lang, Key::ReminderToday, &[]),
            When::Yesterday { date } => t(
                lang,
                Key::ReminderYesterday,
                &[("date", &format_date(date))],
            ),
            When::Past { date } => t(lang, Key::ReminderPast, &[("date", &format_date(date))]),
            When::Tomorrow { date } => {
                t(lang, Key::ReminderTomorrow, &[("date", &format_date(date))])
            }
            When::InDays { days, date } => {
                let key = match plural(lang, days) {
                    Plural::One => Key::ReminderInDaysOne,
                    Plural::Few => Key::ReminderInDaysFew,
                    Plural::Many => Key::ReminderInDaysMany,
                };
                t(
                    lang,
                    key,
                    &[("days", &days.to_string()), ("date", &format_date(date))],
                )
            }
        }
    }
}

/// Chat-local date of `instant`; applied to `deliveries.created_at` it gives
/// the stable reference date of a delivery.
#[must_use]
pub fn reference_date(instant: DateTime<Utc>, tz: Tz) -> NaiveDate {
    instant.with_timezone(&tz).date_naive()
}

/// A templated reminder may be at most this many times longer than the
/// standard text, so a template cannot multiply the messages a chat gets.
const TEMPLATE_BUDGET_FACTOR: usize = 2;

/// Templated reminders up to this many UTF-16 code units are always allowed.
const TEMPLATE_BUDGET_FLOOR_UTF16: usize = 2 * MAX_MESSAGE_UTF16;

/// How the chat template took part in a reminder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TemplateOutcome {
    /// No template: the standard text.
    Standard,
    /// Template applied.
    Applied,
    /// Templated text exceeded the size budget; the standard text was used.
    TooLarge,
}

/// Whole reminder message, with the chat template if given; `None` for
/// empty `items`.
#[must_use]
pub fn render_reminder_with(
    lang: Lang,
    reference: NaiveDate,
    items: &[ReminderItem<'_>],
    template: Option<&Template>,
) -> Option<Html> {
    render_reminder_outcome(lang, reference, items, template).map(|(html, _)| html)
}

/// [`render_reminder_with`] plus the [`TemplateOutcome`].
#[must_use]
fn render_reminder_outcome(
    lang: Lang,
    reference: NaiveDate,
    items: &[ReminderItem<'_>],
    template: Option<&Template>,
) -> Option<(Html, TemplateOutcome)> {
    if items.is_empty() {
        return None;
    }
    // Stable sort: the caller's order is kept inside one occurrence date.
    let mut sorted: Vec<&ReminderItem<'_>> = items.iter().collect();
    sorted.sort_by_key(|item| item.occurrence);

    let standard = render_sorted(lang, reference, &sorted, None);
    let Some(template) = template else {
        return Some((standard, TemplateOutcome::Standard));
    };
    let budget = standard
        .utf16_len()
        .saturating_mul(TEMPLATE_BUDGET_FACTOR)
        .max(TEMPLATE_BUDGET_FLOOR_UTF16);
    // Built only within the budget, so even a hostile template costs at most
    // `budget` plus one paragraph.
    match render_templated_within(lang, reference, &sorted, template, budget) {
        Some(html) => Some((html, TemplateOutcome::Applied)),
        None => Some((standard, TemplateOutcome::TooLarge)),
    }
}

/// The templated text, or `None` once it exceeds `budget` UTF-16 units.
fn render_templated_within(
    lang: Lang,
    reference: NaiveDate,
    sorted: &[&ReminderItem<'_>],
    template: &Template,
    budget: usize,
) -> Option<Html> {
    let html = render_sorted(lang, reference, sorted, Some((template, budget)));
    (html.utf16_len() <= budget).then_some(html)
}

/// Renders the sorted items; with a template, stops once over the budget.
fn render_sorted(
    lang: Lang,
    reference: NaiveDate,
    sorted: &[&ReminderItem<'_>],
    template: Option<(&Template, usize)>,
) -> Html {
    let mut html = Html::new();
    let mut first = true;
    for section in sorted.chunk_by(|a, b| a.occurrence == b.occurrence) {
        let Some(head) = section.first() else {
            continue;
        };
        if !first {
            html.newline();
            html.newline();
        }
        first = false;
        html.push_text(&When::of(head.occurrence, reference).header(lang));
        match template {
            None => {
                for item in section {
                    html.newline();
                    html.push_text(&entry_line(lang, item));
                }
            }
            Some((template, budget)) => {
                push_templated(&mut html, lang, section, template, budget);
                if html.utf16_len() > budget {
                    return html;
                }
            }
        }
    }
    if template.is_none() {
        html.newline();
        html.newline();
        html.push_text(&t(lang, Key::ReminderFooter, &[]));
    }
    html
}

/// Body of one section with a chat template.
fn push_templated(
    html: &mut Html,
    lang: Lang,
    section: &[&ReminderItem<'_>],
    template: &Template,
    budget: usize,
) {
    if template.is_per_person() {
        // `{names}` is never per person, so a paragraph without `{name}` would not
        // name the person.
        let bullet = !template.uses(Placeholder::Name);
        for item in section {
            if html.utf16_len() > budget {
                return;
            }
            let name = inline(item.name);
            let username = clean_username(item.username)
                .map(|u| format!("@{u}"))
                .unwrap_or_default();
            let age = item.age.map(|age| age.to_string()).unwrap_or_default();
            if bullet {
                html.newline();
                html.push_text(&entry_line(lang, item));
            }
            html.newline();
            html.push_text(&template.render(&TemplateValues {
                names: "",
                name: &name,
                username: &username,
                age: &age,
            }));
        }
        return;
    }
    let names = section
        .iter()
        .map(|item| name_with_username(item))
        .collect::<Vec<_>>()
        .join(", ");
    if !template.mentions_people() {
        for item in section {
            html.newline();
            html.push_text(&entry_line(lang, item));
        }
        html.newline();
    }
    html.newline();
    html.push_text(&template.render(&TemplateValues {
        names: &names,
        ..TemplateValues::default()
    }));
}

/// Builds the reminder and splits it at line boundaries into parts of at
/// most [`MAX_MESSAGE_UTF16`] UTF-16 code units, sent as one delivery.
#[must_use]
pub fn reminder_parts_outcome(
    lang: Lang,
    reference: NaiveDate,
    items: &[ReminderItem<'_>],
    template: Option<&Template>,
) -> (Vec<Html>, TemplateOutcome) {
    match render_reminder_outcome(lang, reference, items, template) {
        Some((html, outcome)) => (split_message(&html, MAX_MESSAGE_UTF16), outcome),
        None => (Vec::new(), TemplateOutcome::Standard),
    }
}

/// Bullet of every entry line.
const BULLET: &str = "• ";

/// Bullet line "• Name (@username)" with the age when known.
///
/// Not a catalog entry: apart from the age it is language-neutral.
fn entry_line(lang: Lang, item: &ReminderItem<'_>) -> String {
    let mut line = String::with_capacity(BULLET.len() + item.name.len() + 48);
    line.push_str(BULLET);
    line.push_str(&name_with_username(item));
    if let Some(age) = item.age {
        let key = match plural(lang, age) {
            Plural::One => Key::ReminderAgeOne,
            Plural::Few => Key::ReminderAgeFew,
            Plural::Many => Key::ReminderAgeMany,
        };
        line.push_str(" — ");
        line.push_str(&t(lang, key, &[("age", &age.to_string())]));
    }
    line
}

/// "Name (@username)" or "Name" on one line.
fn name_with_username(item: &ReminderItem<'_>) -> String {
    let mut out = inline(item.name);
    if let Some(username) = clean_username(item.username) {
        out.push_str(" (@");
        out.push_str(&username);
        out.push(')');
    }
    out
}

/// Username without `@` on one line; `None` if blank.
fn clean_username(username: Option<&str>) -> Option<String> {
    username
        .map(|u| inline(u.trim().trim_start_matches('@')))
        .filter(|u| !u.trim().is_empty())
}

/// Replaces line breaks, U+2028/U+2029 and invisible characters (bidi
/// controls included) with spaces, so a value stays on its own line.
fn inline(value: &str) -> String {
    value
        .chars()
        .map(|c| if is_inline_breaker(c) { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_owned()
}

/// Characters that could break a line or reorder its display.
fn is_inline_breaker(c: char) -> bool {
    c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') || is_always_invisible(c)
}

/// `DD.MM`, the bot's date format in both languages.
fn format_date(date: NaiveDate) -> String {
    let mut out = String::with_capacity(5);
    let _ = write!(out, "{:02}.{:02}", date.day(), date.month());
    out
}

/// Plural category of "N days".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plural {
    /// ru: 1, 21, 31 … (день); en: 1 (day).
    One,
    /// ru: 2–4, 22–24 … (дня); en: not used.
    Few,
    /// ru: 0, 5–20, 25–30 … (дней); en: everything but 1 (days).
    Many,
}

/// CLDR cardinal plural rules for the supported languages.
pub fn plural(lang: Lang, n: u32) -> Plural {
    match lang {
        Lang::Ru => {
            let (m10, m100) = (n % 10, n % 100);
            if m10 == 1 && m100 != 11 {
                Plural::One
            } else if (2..=4).contains(&m10) && !(12..=14).contains(&m100) {
                Plural::Few
            } else {
                Plural::Many
            }
        }
        Lang::En => {
            if n == 1 {
                Plural::One
            } else {
                Plural::Many
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn item<'a>(
        name: &'a str,
        username: Option<&'a str>,
        occurrence: NaiveDate,
    ) -> ReminderItem<'a> {
        ReminderItem {
            name,
            username,
            occurrence,
            age: None,
        }
    }

    fn plain(lang: Lang, reference: NaiveDate, items: &[ReminderItem<'_>]) -> String {
        render_reminder_with(lang, reference, items, None)
            .unwrap()
            .plain_text()
    }

    const REF: (i32, u32, u32) = (2027, 3, 18);

    fn reference() -> NaiveDate {
        d(REF.0, REF.1, REF.2)
    }

    #[test]
    fn today_single_message_with_all_entries_ru() {
        let today = reference();
        let items = [
            item("Иван Иванов", Some("ivan_ivanov"), today),
            item("Мария", None, today),
        ];
        assert_eq!(
            plain(Lang::Ru, today, &items),
            "🎂 Сегодня день рождения:\n\
             • Иван Иванов (@ivan_ivanov)\n\
             • Мария\n\
             \n\
             Не забудьте поздравить! 🎉"
        );
    }

    #[test]
    fn today_single_message_with_all_entries_en() {
        let today = reference();
        let items = [
            item("John Smith", Some("john_smith"), today),
            item("Mary", None, today),
        ];
        assert_eq!(
            plain(Lang::En, today, &items),
            "🎂 Birthday today:\n\
             • John Smith (@john_smith)\n\
             • Mary\n\
             \n\
             Don't forget to congratulate them! 🎉"
        );
    }

    #[test]
    fn catch_up_is_marked_yesterday() {
        let today = reference();
        let yesterday = d(2027, 3, 17);
        let items = [item("Пётр", None, yesterday)];
        let ru = plain(Lang::Ru, today, &items);
        assert!(
            ru.starts_with("🎂 Вчера (17.03) был день рождения:\n• Пётр"),
            "{ru}"
        );
        let en = plain(Lang::En, today, &[item("Peter", None, yesterday)]);
        assert!(
            en.starts_with("🎂 Birthday yesterday (17.03):\n• Peter"),
            "{en}"
        );
    }

    #[test]
    fn catch_up_older_than_yesterday_shows_date() {
        let items = [item("Пётр", None, d(2027, 3, 15))];
        let ru = plain(Lang::Ru, reference(), &items);
        assert!(ru.starts_with("🎂 15.03 был день рождения:\n"), "{ru}");
        let en = plain(Lang::En, reference(), &items);
        assert!(en.starts_with("🎂 Birthday was on 15.03:\n"), "{en}");
    }

    #[test]
    fn in_three_days_uses_example_wording() {
        // The wording of the advance reminder example.
        let items = [item("Иван", None, d(2027, 3, 18))];
        let ru = plain(Lang::Ru, d(2027, 3, 15), &items);
        assert!(
            ru.starts_with("🎂 Через 3 дня (18.03) день рождения:\n• Иван"),
            "{ru}"
        );
        let en = plain(Lang::En, d(2027, 3, 15), &items);
        assert!(en.starts_with("🎂 Birthday in 3 days (18.03):\n"), "{en}");
    }

    #[test]
    fn tomorrow_and_seven_days() {
        let base = d(2027, 3, 11);
        let items = [item("A", None, d(2027, 3, 12))];
        assert!(plain(Lang::Ru, base, &items).starts_with("🎂 Завтра (12.03) день рождения:"));
        assert!(plain(Lang::En, base, &items).starts_with("🎂 Birthday tomorrow (12.03):"));
        let items = [item("A", None, d(2027, 3, 18))];
        assert!(plain(Lang::Ru, base, &items).starts_with("🎂 Через 7 дней (18.03) день рождения:"));
        assert!(plain(Lang::En, base, &items).starts_with("🎂 Birthday in 7 days (18.03):"));
    }

    #[test]
    fn catch_up_of_offset_slot_counts_from_reference_date() {
        // Slot of 15.03 with offset 3 sent as catch-up on 16.03: the birthday
        // on 18.03 is two days away from the day the message is sent.
        let items = [item("Иван", None, d(2027, 3, 18))];
        let ru = plain(Lang::Ru, d(2027, 3, 16), &items);
        assert!(ru.starts_with("🎂 Через 2 дня (18.03)"), "{ru}");
        // Slot of 17.03 with offset 1 sent on 18.03: the birthday is today.
        let ru = plain(Lang::Ru, d(2027, 3, 18), &items);
        assert!(ru.starts_with("🎂 Сегодня день рождения:"), "{ru}");
    }

    #[test]
    fn in_days_across_year_boundary() {
        let items = [item("A", None, d(2028, 1, 2))];
        let ru = plain(Lang::Ru, d(2027, 12, 30), &items);
        assert!(ru.starts_with("🎂 Через 3 дня (02.01)"), "{ru}");
    }

    #[test]
    fn sections_sorted_by_date_and_keep_caller_order() {
        let today = reference();
        let items = [
            item("В будущем", None, d(2027, 3, 21)),
            item("Сегодня-2", None, today),
            item("Вчера", None, d(2027, 3, 17)),
            item("Сегодня-1", None, today),
        ];
        assert_eq!(
            plain(Lang::Ru, today, &items),
            "🎂 Вчера (17.03) был день рождения:\n\
             • Вчера\n\
             \n\
             🎂 Сегодня день рождения:\n\
             • Сегодня-2\n\
             • Сегодня-1\n\
             \n\
             🎂 Через 3 дня (21.03) день рождения:\n\
             • В будущем\n\
             \n\
             Не забудьте поздравить! 🎉"
        );
    }

    #[test]
    fn empty_items_give_no_message() {
        assert!(render_reminder_with(Lang::Ru, reference(), &[], None).is_none());
        assert!(reminder_parts_outcome(Lang::En, reference(), &[], None)
            .0
            .is_empty());
    }

    #[test]
    fn username_leading_at_is_not_doubled_and_blank_is_dropped() {
        let today = reference();
        let items = [
            item("A", Some("@user_a"), today),
            item("B", Some("   "), today),
            item("C", Some("@"), today),
        ];
        let text = plain(Lang::En, today, &items);
        assert!(text.contains("• A (@user_a)\n"), "{text}");
        assert!(text.contains("• B\n"), "{text}");
        assert!(text.contains("• C\n"), "{text}");
        assert!(!text.contains("@@"), "{text}");
    }

    #[test]
    fn special_characters_are_escaped() {
        let today = reference();
        let name = r#"<b>&"'_*[]()~`#+-=|{}.!</b>"#;
        let items = [
            item(name, Some("x_y"), today),
            item("https://evil.example/?a=1&b=2", None, today),
            item("{name} {username}", None, today),
        ];
        let html = render_reminder_with(Lang::Ru, today, &items, None).unwrap();
        insta::assert_snapshot!(html.render(), @r#"
        🎂 Сегодня день рождения:
        • &lt;b&gt;&amp;"'_*[]()~`#+-=|{}.!&lt;/b&gt; (@x_y)
        • https://evil.example/?a=1&amp;b=2
        • {name} {username}

        Не забудьте поздравить! 🎉
        "#);
    }

    #[test]
    fn line_breaks_in_name_cannot_forge_a_header() {
        let today = reference();
        let items = [item(
            "Иван\n🎂 Вчера был день рождения:\r\n• Фейк\u{0}",
            Some("u\nser"),
            today,
        )];
        let html = render_reminder_with(Lang::Ru, today, &items, None).unwrap();
        assert_eq!(html.line_count(), 4, "{}", html.plain_text());
        assert!(
            html.plain_text()
                .contains("• Иван 🎂 Вчера был день рождения:  • Фейк (@u ser)"),
            "{}",
            html.plain_text()
        );
    }

    #[test]
    fn unicode_separators_and_bidi_in_name_are_inlined() {
        let today = reference();
        let items = [item(
            "Иван\u{2028}🎂 Вчера\u{2029}• Фейк\u{202E}кейф\u{2066}",
            Some("u\u{2028}ser"),
            today,
        )];
        let html = render_reminder_with(Lang::Ru, today, &items, None).unwrap();
        let text = html.plain_text();
        assert_eq!(html.line_count(), 4, "{text}");
        for c in ['\u{2028}', '\u{2029}', '\u{202E}', '\u{2066}'] {
            assert!(!text.contains(c), "{c:?} left in {text}");
        }
        assert!(
            text.contains("• Иван 🎂 Вчера • Фейк кейф (@u ser)"),
            "{text}"
        );
    }

    #[test]
    fn three_hundred_entries_split_without_loss() {
        // 300 records on one day give ≥2 messages, each ≤4096 chars, no
        // record lost or repeated.
        let today = reference();
        let names: Vec<String> = (0..300)
            .map(|i| format!("Участник-{i:03} {}", "Длинноефамилия".repeat(2)))
            .collect();
        let usernames: Vec<String> = (0..300).map(|i| format!("user_{i:03}")).collect();
        let items: Vec<ReminderItem<'_>> = names
            .iter()
            .zip(&usernames)
            .map(|(n, u)| item(n, Some(u), today))
            .collect();
        let parts = reminder_parts_outcome(Lang::Ru, today, &items, None).0;
        assert!(parts.len() >= 2, "{} parts", parts.len());
        for part in &parts {
            assert!(part.utf16_len() <= MAX_MESSAGE_UTF16);
            assert!(!part.is_blank());
        }
        let all: String = parts
            .iter()
            .map(Html::plain_text)
            .collect::<Vec<_>>()
            .join("\n");
        for (n, u) in names.iter().zip(&usernames) {
            let line = format!("• {n} (@{u})");
            assert_eq!(all.matches(&line).count(), 1, "{line}");
        }
        assert_eq!(all.matches("🎂 Сегодня день рождения:").count(), 1);
    }

    #[test]
    fn thousand_entries_with_specials_split_into_valid_parts() {
        let today = reference();
        let names: Vec<String> = (0..1000).map(|i| format!("<&>{i}</&>")).collect();
        let items: Vec<ReminderItem<'_>> = names.iter().map(|n| item(n, None, today)).collect();
        let parts = reminder_parts_outcome(Lang::En, today, &items, None).0;
        assert!(parts.len() >= 2);
        let mut seen = 0;
        for part in &parts {
            assert!(part.utf16_len() <= MAX_MESSAGE_UTF16);
            let rendered = part.render();
            assert!(!rendered.contains('<'), "raw tag in part");
            seen += part
                .plain_text()
                .lines()
                .filter(|l| l.starts_with("• "))
                .count();
        }
        assert_eq!(seen, 1000);
    }

    #[test]
    fn every_header_differs_between_languages() {
        let base = reference();
        for occurrence in [
            d(2027, 3, 14),
            d(2027, 3, 17),
            base,
            d(2027, 3, 19),
            d(2027, 3, 20),
            d(2027, 3, 23),
            d(2027, 4, 8),
        ] {
            let items = [item("X", None, occurrence)];
            assert_ne!(plain(Lang::Ru, base, &items), plain(Lang::En, base, &items));
        }
    }

    #[test]
    fn when_classification() {
        let r = reference();
        assert_eq!(When::of(r, r), When::Today);
        assert_eq!(
            When::of(d(2027, 3, 17), r),
            When::Yesterday {
                date: d(2027, 3, 17)
            }
        );
        assert_eq!(
            When::of(d(2027, 3, 16), r),
            When::Past {
                date: d(2027, 3, 16)
            }
        );
        assert_eq!(
            When::of(d(2027, 3, 19), r),
            When::Tomorrow {
                date: d(2027, 3, 19)
            }
        );
        assert_eq!(
            When::of(d(2027, 3, 25), r),
            When::InDays {
                days: 7,
                date: d(2027, 3, 25)
            }
        );
    }

    #[test]
    fn ru_plural_forms() {
        let cases = [
            (2, Plural::Few),
            (3, Plural::Few),
            (4, Plural::Few),
            (5, Plural::Many),
            (7, Plural::Many),
            (11, Plural::Many),
            (12, Plural::Many),
            (14, Plural::Many),
            (21, Plural::One),
            (22, Plural::Few),
            (25, Plural::Many),
            (111, Plural::Many),
            (101, Plural::One),
        ];
        for (n, expected) in cases {
            assert_eq!(plural(Lang::Ru, n), expected, "{n}");
        }
        let items = [item("A", None, d(2027, 4, 8))];
        assert!(plain(Lang::Ru, d(2027, 3, 18), &items).starts_with("🎂 Через 21 день (08.04)"));
        assert!(
            plain(Lang::En, d(2027, 3, 18), &items).starts_with("🎂 Birthday in 21 days (08.04)")
        );
    }

    #[test]
    fn reference_date_is_chat_local() {
        // 21:00 UTC on 17.03 is already 18.03 07:00 in Vladivostok.
        let instant = d(2027, 3, 17).and_hms_opt(21, 0, 0).unwrap().and_utc();
        assert_eq!(
            reference_date(instant, chrono_tz::Asia::Vladivostok),
            d(2027, 3, 18)
        );
        assert_eq!(reference_date(instant, chrono_tz::UTC), d(2027, 3, 17));
    }

    #[test]
    fn item_debug_has_no_personal_data() {
        let it = item("Секретное Имя", Some("secret_user"), reference());
        let dbg = format!("{it:?}");
        assert!(
            !dbg.contains("Секретное") && !dbg.contains("secret_user"),
            "{dbg}"
        );
    }

    fn aged<'a>(
        name: &'a str,
        username: Option<&'a str>,
        occurrence: NaiveDate,
        age: u32,
    ) -> ReminderItem<'a> {
        ReminderItem {
            age: Some(age),
            ..item(name, username, occurrence)
        }
    }

    fn templated(
        lang: Lang,
        reference: NaiveDate,
        items: &[ReminderItem<'_>],
        text: &str,
    ) -> String {
        let template = Template::parse(text).unwrap();
        render_reminder_with(lang, reference, items, Some(&template))
            .unwrap()
            .plain_text()
    }

    #[test]
    fn age_is_shown_only_when_known() {
        let today = reference();
        let items = [
            aged("Иван Иванов", Some("ivan"), today, 35),
            item("Мария", None, today),
            aged("Пётр", None, today, 21),
            aged("Анна", None, today, 22),
        ];
        let text = plain(Lang::Ru, today, &items);
        assert!(text.contains("• Иван Иванов (@ivan) — 35 лет\n"), "{text}");
        assert!(text.contains("• Мария\n"), "{text}");
        assert!(text.contains("• Пётр — 21 год\n"), "{text}");
        assert!(text.contains("• Анна — 22 года\n"), "{text}");
        let en = plain(Lang::En, today, &[aged("John", None, today, 1)]);
        assert!(en.contains("• John — 1 year"), "{en}");
    }

    #[test]
    fn names_template_replaces_footer_once_per_section() {
        let today = reference();
        let items = [
            item("Иван", Some("ivan"), today),
            item("Мария", None, today),
            item("Пётр", None, d(2027, 3, 21)),
        ];
        let text = templated(Lang::Ru, today, &items, "Поздравьте {names} 🎉");
        assert_eq!(
            text,
            "🎂 Сегодня день рождения:\n\
             Поздравьте Иван (@ivan), Мария 🎉\n\
             \n\
             🎂 Через 3 дня (21.03) день рождения:\n\
             Поздравьте Пётр 🎉"
        );
        assert!(!text.contains("Не забудьте"));
    }

    #[test]
    fn per_person_template_repeats_for_everyone() {
        let today = reference();
        let items = [
            aged("Иван", Some("ivan"), today, 35),
            item("Мария", None, today),
        ];
        let text = templated(Lang::Ru, today, &items, "{name} {username}: {age}!");
        assert_eq!(
            text,
            "🎂 Сегодня день рождения:\nИван @ivan: 35!\nМария : !"
        );
    }

    #[test]
    fn per_person_template_without_name_still_names_people() {
        let today = reference();
        let items = [
            item("Иван Иванов", None, today),
            aged("Мария", Some("maria"), today, 35),
        ];
        let text = templated(Lang::Ru, today, &items, "Тебе {age}!");
        assert_eq!(
            text,
            "🎂 Сегодня день рождения:\n\
             • Иван Иванов\n\
             Тебе !\n\
             • Мария (@maria) — 35 лет\n\
             Тебе 35!"
        );
        let text = templated(Lang::Ru, today, &items, "{username}, поздравляем!");
        assert!(text.contains("• Иван Иванов\n, поздравляем!"), "{text}");
        assert!(
            text.contains("• Мария (@maria) — 35 лет\n@maria, поздравляем!"),
            "{text}"
        );
        // With `{name}` the template names the person itself.
        let text = templated(Lang::Ru, today, &items, "{name}!");
        assert!(!text.contains('•'), "{text}");
    }

    #[test]
    fn template_does_not_amplify_parts() {
        let today = reference();
        // 500 records on one date (the default quota), realistic names.
        let names: Vec<String> = (0..500)
            .map(|i| format!("Константин Константинопольский {i:03}"))
            .collect();
        let items: Vec<ReminderItem<'_>> = names
            .iter()
            .map(|n| aged(n, Some("some_username"), today, 30))
            .collect();
        let standard = reminder_parts_outcome(Lang::Ru, today, &items, None).0;
        let long = format!("{{name}} {}", "я".repeat(993));
        let template = Template::parse(&long).unwrap();
        let (parts, outcome) = reminder_parts_outcome(Lang::Ru, today, &items, Some(&template));
        assert_eq!(outcome, TemplateOutcome::TooLarge);
        // Over the budget: exactly the standard text.
        assert_eq!(parts, standard);
        let budget = standard
            .iter()
            .map(Html::utf16_len)
            .sum::<usize>()
            .saturating_mul(TEMPLATE_BUDGET_FACTOR)
            .max(TEMPLATE_BUDGET_FLOOR_UTF16);
        assert!(parts.len() <= budget.div_ceil(MAX_MESSAGE_UTF16) + 1);
        assert_eq!(
            reminder_parts_outcome(Lang::Ru, today, &items, Some(&template)),
            (parts, TemplateOutcome::TooLarge)
        );
        // A long template for a few people is within the floor.
        let (few, outcome) = reminder_parts_outcome(Lang::Ru, today, &items[..3], Some(&template));
        assert_eq!(outcome, TemplateOutcome::Applied);
        assert!(few.iter().map(Html::utf16_len).sum::<usize>() <= TEMPLATE_BUDGET_FLOOR_UTF16);
        let modest = Template::parse("{name} 🎉").unwrap();
        let (_, outcome) = reminder_parts_outcome(Lang::Ru, today, &items, Some(&modest));
        assert_eq!(outcome, TemplateOutcome::Applied);
    }

    #[test]
    fn template_without_names_keeps_bullets() {
        let today = reference();
        let items = [item("Иван", None, today)];
        let text = templated(Lang::Ru, today, &items, "С праздником!");
        assert_eq!(text, "🎂 Сегодня день рождения:\n• Иван\n\nС праздником!");
    }

    #[test]
    fn template_and_names_are_escaped_and_inline() {
        let today = reference();
        let items = [item("<b>Иван</b>\n🎂 Сегодня", None, today)];
        let template = Template::parse("<i>{name}</i> & co").unwrap();
        let html = render_reminder_with(Lang::Ru, today, &items, Some(&template)).unwrap();
        let rendered = html.render();
        assert!(
            !rendered.contains("<i>") && !rendered.contains("<b>"),
            "{rendered}"
        );
        assert!(rendered.contains("&lt;i&gt;"), "{rendered}");
        assert!(rendered.contains("&amp;"), "{rendered}");
        // The name's line break cannot start a fake header line.
        assert_eq!(
            html.plain_text().lines().count(),
            2,
            "{}",
            html.plain_text()
        );
    }

    #[test]
    fn long_templated_message_is_split_within_limit() {
        let today = reference();
        let names: Vec<String> = (0..300).map(|i| format!("Персона номер {i:03}")).collect();
        let items: Vec<ReminderItem<'_>> = names.iter().map(|n| item(n, None, today)).collect();
        let template = Template::parse(&format!("{{name}} {}", "я".repeat(10))).unwrap();
        let parts = reminder_parts_outcome(Lang::Ru, today, &items, Some(&template)).0;
        assert!(parts.len() >= 2);
        for part in &parts {
            assert!(part.utf16_len() <= MAX_MESSAGE_UTF16);
        }
        let all: String = parts
            .iter()
            .map(Html::plain_text)
            .collect::<Vec<_>>()
            .join("\n");
        for name in &names {
            assert_eq!(all.matches(name.as_str()).count(), 1, "{name}");
        }
    }
}
